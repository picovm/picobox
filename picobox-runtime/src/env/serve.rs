//! The server of a live environment's API socket: its requests, each a
//! command for init (EXEC followed by raw stdin) or a pause the VM
//! stops for, a copy then made in a forked child (`branch.rs`); its
//! replies, the command's output and end.

use super::registry::remove_own;
use crate::counts::{self, TimedCounter};
use crate::live::{HostIo, Input, Live, epoll_of};
use crate::record::Recorder;
use crate::write_parts;
use picobox_abi::Channel;
use picobox_abi::control::{
    CANCEL, EMPTY_STDIN, GET, HEAD, MOST_STDIN, PUT, STDERR, STDIN, STDOUT, head,
};
use picobox_client::protocol::{self, is_readable, message, read_frame, reply, request};
use picobox_vmm::{RunOutcome, Vm};
use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::UdpSocket;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process;
use std::time::Duration;

/// A registered API socket, shared by the live and frozen serving paths.
pub struct Endpoint {
    pub(super) listener: UnixListener,
    /// The API socket's path, removed when the environment is gone;
    /// a forked child gives up the inherited path before dropping it.
    pub(super) path: Option<PathBuf>,
    /// The owner's pidfd, inherited by each copy and readable on owner exit.
    pub(super) owner: Option<OwnedFd>,
    /// Its image, as its record names it (`write_record`), which its copies'
    /// name too.
    pub(super) image: String,
}

impl Endpoint {
    pub(super) fn name(&self) -> &str {
        super::name_of(self.path.as_ref().unwrap())
    }

    pub fn new(
        listener: UnixListener,
        path: PathBuf,
        owner: Option<OwnedFd>,
        image: String,
    ) -> Self {
        Self { listener, path: Some(path), owner, image }
    }

    pub fn live(self, console: bool) -> io::Result<Server> {
        let owner_fd = self.owner.as_ref().map(AsRawFd::as_raw_fd);
        // Each copy needs its own waits because fork shares epoll instances.
        let fd = self.listener.as_raw_fd();
        let wait = match owner_fd {
            Some(owner) => epoll(&[fd, owner])?,
            None => epoll(&[fd])?,
        };
        let command_wait = epoll(owner_fd.as_slice())?;
        let console = console
            .then(|| File::create(self.path.as_ref().unwrap().with_extension("console")))
            .transpose()?;
        Ok(Server {
            endpoint: self,
            wait,
            command_wait,
            input: Vec::new(),
            remaining: 0,
            command: CommandState::Idle,
            pending: None,
            console,
            index: 0,
            held: None,
        })
    }
}

/// The host side of a live environment: commands from clients become the
/// VM's stdin, and its output goes back to the client that asked.
pub struct Server {
    pub(super) endpoint: Endpoint,
    /// One frame at a time. Receive its header and payload, then pass the
    /// complete message to init in pieces as it reads CONTROL.
    input: Vec<u8>,
    remaining: usize,
    /// The command running, if one is, and its client.
    command: CommandState,
    pending: Option<PendingRequest>,
    /// The kernel's console, with `--console`: `<name>.console` beside the API socket.
    pub(super) console: Option<File>,
    /// The responses the VM has been given, its journal's (`--at`'s)
    /// index: a copy's goes on from its original's, as its journal does.
    pub(super) index: u64,
    /// What its idle wait polls (`stdin_fd`): an epoll of the listener and
    /// the owner's pidfd.
    wait: OwnedFd,
    /// What a command's wait polls: one epoll, kept across commands,
    /// holding the owner's pidfd and the current client (`watch`).
    command_wait: OwnedFd,
    /// The socket holding its address on the host, for it alone
    /// (`reserve_address`); none at no address (`--no-publish`, or a copy
    /// that found none free). Whether it has an address is
    /// `Net::listen_at`'s to say: a test's VM has one with nothing holding it.
    pub(super) held: Option<UdpSocket>,
}

impl Server {
    /// Whether the owner has ended.
    fn is_orphaned(&self) -> bool {
        self.endpoint.owner.as_ref().is_some_and(|owner| is_readable(owner.as_raw_fd(), 0))
    }

    /// A chunk of the command's output to its client; a client gone (timed
    /// out) has it cancelled.
    fn send(&mut self, kind: u8, bytes: &[u8]) {
        let CommandState::Running { client, transfer, .. } = &mut self.command else { return };
        // A failed PUT no longer reads. Release a blocked uploader before
        // writing a diagnostic that may itself fill the socket.
        if *transfer && kind == reply::STDERR {
            let _ = client.shutdown(std::net::Shutdown::Read);
        }
        if write_parts(client, [&head(kind, bytes.len()), bytes]).is_err() {
            self.cancel(false);
        }
    }

    /// Drop the client. With `now`, queue CANCEL. Otherwise let init
    /// finish reading the current frame before queuing it.
    fn cancel(&mut self, now: bool) {
        let (CommandState::Running { .. } | CommandState::ClientGone) = self.command else {
            return;
        };
        self.command = if now { CommandState::Cancelling } else { CommandState::ClientGone };
        if now {
            self.input = message(CANCEL, &[]);
            self.remaining = self.input.len();
        }
    }

    /// The command's end (init's EXITED message, its i32 code), after its
    /// output: its client's answer ends. What the guest hasn't read of
    /// CONTROL is dropped.
    fn exited(&mut self, exited: &[u8]) {
        // Keep small buffers across commands. Release a large EXEC after use.
        self.remaining = 0;
        if self.input.capacity() > HEAD + MOST_STDIN {
            self.input = Vec::new();
            // glibc keeps freed large blocks in its heap until trimmed;
            // musl's malloc (the release's) unmaps them as they are freed.
            #[cfg(target_env = "gnu")]
            {
                // SAFETY: glibc's trim of its own free memory; nothing of ours is freed.
                unsafe { libc::malloc_trim(0) };
            }
        }
        let command = std::mem::replace(&mut self.command, CommandState::Idle);
        let code = exited.get(HEAD..).unwrap_or_default(); // the guest's bytes
        if let CommandState::Running { mut client, counter, .. } = command {
            let counts = counter.map(|counter| counts::read(&counter));
            let reply = protocol::exited(code, self.index, counts);
            let header = head(reply::EXITED, reply.len());
            let _ = write_parts(&mut client, [&header, &reply]);
        }
    }

    /// Handle a request while idle. None means a new EXEC frame is
    /// buffered for init. Otherwise return the result of the guest read.
    fn handle_request(&mut self) -> io::Result<Option<Input>> {
        loop {
            if !is_readable(self.wait.as_raw_fd(), 0) {
                return Ok(Some(Input::NoneYet));
            }
            if self.is_orphaned() {
                return Ok(Some(Input::Read(0))); // end of input, as a stop's
            }
            let Ok(next) = accept_request(&self.endpoint.listener, std::mem::take(&mut self.input))
            else {
                // Out of fds (EMFILE, the guest's sockets at the hard
                // limit): the client waits, and the guest runs on.
                return Ok(Some(Input::NoneYet));
            };
            let Some((client, request)) = next else { continue };
            match request {
                ClientRequest::Exec(mut frame) => {
                    let payload = &mut frame[HEAD..];
                    // Init ignores the flag; it goes so that a counted EXEC's
                    // journal is byte for byte an uncounted one's.
                    let counted = protocol::take_counted_flag(payload);
                    // This thread is the vCPU's: the guest's counts
                    // from here until its EXITED.
                    let open = || counts::timed_counter().ok();
                    let counter = counted.then(open);
                    let flags = payload.first().copied().unwrap_or_default();
                    let transfer = flags & (GET | PUT) != 0;
                    let reading = flags & EMPTY_STDIN == 0;
                    self.command = CommandState::Running { client, transfer, reading, counter };
                    // Its watch failed (no memory for it): the client let
                    // go, as one cut short, and the guest runs on.
                    if self.watch(libc::EPOLL_CTL_ADD).is_err() {
                        self.command = CommandState::Idle;
                        continue;
                    }
                    self.input = frame;
                    self.remaining = self.input.len();
                    return Ok(None);
                }
                ClientRequest::Stop => {
                    self.pending = Some(PendingRequest::Stop(client));
                    return Ok(Some(Input::Read(0))); // end of input: the server exits, and the VM
                }
                ClientRequest::State(op) => {
                    self.pending = Some(PendingRequest::Pause(op, client));
                    return Ok(Some(Input::Pause));
                }
            }
        }
    }

    /// Frame the raw stream for init. While the pipe is full, and after
    /// EOF, only a disconnected client or a dead owner wakes CONTROL.
    fn take_from_client(&mut self, buf: &mut [u8]) -> io::Result<Option<Input>> {
        let CommandState::Running { client, reading, .. } = &mut self.command else {
            unreachable!()
        };
        if !*reading {
            if !is_readable(self.command_wait.as_raw_fd(), 0) {
                return Ok(Some(Input::NoneYet));
            }
            self.cancel(true);
            return Ok(None);
        }
        if !is_readable(client.as_raw_fd(), 0) {
            return Ok(Some(Input::NoneYet));
        }
        // The kernel requests MAX_RECV. A shorter buffer must still fit
        // a header and at least one byte to distinguish a read from EOF.
        if buf.len() <= HEAD {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let (header, data) = buf.split_at_mut(HEAD);
        let most = data.len().min(MOST_STDIN);
        let Ok(n) = client.read(&mut data[..most]) else {
            self.cancel(true);
            return Ok(None);
        };
        header.copy_from_slice(&head(STDIN, n));
        *reading = false;
        self.watch(libc::EPOLL_CTL_MOD)?;
        Ok(Some(Input::Read(HEAD + n)))
    }

    fn watch(&self, op: i32) -> io::Result<()> {
        let CommandState::Running { client, reading, .. } = &self.command else { return Ok(()) };
        let events = if *reading { libc::EPOLLIN as u32 } else { 0 };
        let mut event = libc::epoll_event { events, u64: 0 };
        let (epoll, fd) = (self.command_wait.as_raw_fd(), client.as_raw_fd());
        // SAFETY: the kernel reads `event`.
        if unsafe { libc::epoll_ctl(epoll, op, fd, &mut event) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// A client's request, read whole.
pub(super) enum ClientRequest {
    /// The complete frame for init.
    Exec(Vec<u8>),
    State(StateOp),
    /// A stop, the client told `TAKEN`.
    Stop,
}

/// A request answered in a forked child with a frozen VM.
pub(super) enum StateOp {
    /// Copies of the environment or snapshot, so many (the payload's u32).
    Branch(u32),
    Snapshot,
    /// Write a checkpoint (a recorded environment's) to a new file beside
    /// its journal, named by the payload (`Source::save`).
    Checkpoint(Vec<u8>),
}

impl ClientRequest {
    fn decode(frame: Vec<u8>) -> Option<Self> {
        let payload = &frame[HEAD..];
        Some(match frame[0] {
            request::EXEC => ClientRequest::Exec(frame),
            request::BRANCH => {
                ClientRequest::State(StateOp::Branch(u32::from_le_bytes(payload.try_into().ok()?)))
            }
            request::SNAPSHOT => ClientRequest::State(StateOp::Snapshot),
            request::CHECKPOINT => ClientRequest::State(StateOp::Checkpoint(payload.to_vec())),
            request::STOP => ClientRequest::Stop,
            _ => return None,
        })
    }
}

/// A request awaiting a VM pause or exit.
enum PendingRequest {
    /// A stop: the client told `STOPPED` once the journal is whole.
    Stop(UnixStream),
    Pause(StateOp, UnixStream),
}

/// How long a server waits on each read of a client's request: the VM waits
/// with it, so a client stopped between its connect and its message (a
/// harness paused, a process killed by SIGSTOP) is let go after it.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// Accept one client. Return None for a truncated, late or unknown request.
pub(super) fn accept_request(
    listener: &UnixListener,
    mut frame: Vec<u8>,
) -> io::Result<Option<(UnixStream, ClientRequest)>> {
    let (mut client, _) = listener.accept()?;
    client.set_read_timeout(Some(REQUEST_READ_TIMEOUT))?;
    if read_frame(&mut client, &mut frame).is_err() {
        return Ok(None);
    }
    let Some(request) = ClientRequest::decode(frame) else { return Ok(None) };
    if let ClientRequest::Stop = request {
        let _ = client.write_all(&message(reply::TAKEN, &[]));
    }
    Ok(Some((client, request)))
}

/// The command a live environment runs, if any, as its server sees it.
/// Its client is watched for input until EOF or a queued STDIN has to
/// wait for init, and always for hangup, which kills the command.
enum CommandState {
    Idle,
    /// Read stdin until EOF, pausing until init acknowledges each chunk.
    /// `counter`: with `pbox exec --stat`, the guest's counters, if this
    /// host has them, read at its end.
    Running {
        client: UnixStream,
        transfer: bool,
        reading: bool,
        counter: Option<Option<TimedCounter>>,
    },
    /// The client disconnected. Wait before queuing CANCEL so that a
    /// guest read cannot split it and leave part behind at exit.
    ClientGone,
    /// CANCEL queued. Only the owner can wake the wait for EXITED.
    Cancelling,
}

impl HostIo for Server {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        match (channel, &mut self.console) {
            (Channel::STDOUT | Channel::STDERR, _)
                if matches!(self.command, CommandState::Running { transfer: true, .. }) => {}
            (Channel::STDOUT, _) => self.send(reply::STDOUT, bytes),
            (Channel::STDERR, _) => self.send(reply::STDERR, bytes),
            (Channel::CONTROL, _) => match bytes.split_first_chunk::<HEAD>() {
                Some(([STDIN, ..], _)) => {
                    if let CommandState::Running { reading, .. } = &mut self.command {
                        *reading = true;
                        self.watch(libc::EPOLL_CTL_MOD)?;
                    }
                }
                // Use the actual length, never a guest-supplied size on the client socket.
                Some(([kind @ (STDOUT | STDERR), ..], data)) => self.send(*kind, data),
                _ => self.exited(bytes),
            },
            (_, Some(console)) => console.write_all(bytes)?,
            (_, None) => {}
        }
        Ok(())
    }

    /// CONTROL carries the next request, then stdin or cancellation.
    /// With nothing ready the guest runs on and waits (`stdin_fd`).
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Input> {
        if self.remaining == 0 {
            let next = match &self.command {
                CommandState::Idle => self.handle_request()?,
                _ if self.is_orphaned() => Some(Input::Read(0)),
                CommandState::Running { .. } => self.take_from_client(buf)?,
                CommandState::Cancelling => Some(Input::NoneYet),
                CommandState::ClientGone => {
                    self.cancel(true);
                    None
                }
            };
            if let Some(input) = next {
                return Ok(input);
            }
        }
        let given = self.input.len() - self.remaining;
        let rest = &self.input[given..];
        let n = buf.len().min(rest.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.remaining -= n;
        Ok(Input::Read(n))
    }

    /// What the idle wait polls: the listener's epoll (and the owner's),
    /// or while a command runs, its client's (`command_wait`); none (ready at once) for a
    /// SIGKILL to give.
    fn stdin_fd(&self) -> Option<RawFd> {
        match &self.command {
            CommandState::Idle => Some(self.wait.as_raw_fd()),
            CommandState::Running { .. } | CommandState::Cancelling => {
                Some(self.command_wait.as_raw_fd())
            }
            CommandState::ClientGone => None,
        }
    }

    fn responded(&mut self) {
        self.index += 1;
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            remove_own(path);
        }
    }
}

/// Everything outside a live environment's VM that it answers to: its
/// journal's writer, the host's sockets, and its server's clients.
pub(super) type Outside = Recorder<Live<Server>, File>;

/// Run the VM between requests to fork branches, snapshots or checkpoint
/// writers. A branch journals from the point where the VM paused. Returns
/// the VM after answering the stop, for the caller to tear down: a
/// server's process exits first (`exit_before_teardown`), so whoever
/// waits for it (`pbox build`'s steps) waits no longer than for the answer.
pub fn serve(mut vm: Vm, mut outside: Outside) -> Result<Vm, Box<dyn Error>> {
    // Copies and snapshots, our children, end with no one to wait for them.
    // SAFETY: SIG_IGN, no handler to run.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    loop {
        if let RunOutcome::Exited(_) = crate::run(&mut vm, &mut outside)? {
            break;
        }
        let pending = outside.host.source.pending.take();
        let Some(PendingRequest::Pause(op, client)) = pending else {
            unreachable!("a VM stops only for a pause")
        };
        // A request that fails fails alone: its client, dropped
        // unanswered, hears so, and the environment goes on.
        let Ok(state) = vm.prepare_fork() else { continue };
        let Ok((sent, named)) = io::pipe() else { continue };
        // One pause for all the copies: each sets itself up in its own
        // process while the next is forked.
        if op.fork_copies() {
            drop(sent);
            let (snapshot, server) = outside.freeze(vm.into_state(state));
            exit(op.run(snapshot, server, client, Some(named)))
        }
        // The parent's client dropped: the children's respond, or none did.
        drop((client, named));
        // Branches and snapshots close their pipe once named, so on one
        // core they run first. A checkpoint writer closes it before I/O.
        let _ = (&sent).read(&mut [0]);
    }
    let mut env = outside.finish()?;
    let pending = env.source.pending.take();
    drop(env); // its socket removed: the name is free once the stop returns
    if let Some(PendingRequest::Stop(mut stopper)) = pending {
        let _ = stopper.write_all(&message(reply::STOPPED, &[]));
    } // the stop's connection ended: it returns
    Ok(vm)
}

/// Exit once a server or a forked child is done: never returning into
/// the caller's code.
pub(super) fn exit(done: Result<(), Box<dyn Error>>) -> ! {
    process::exit(if done.is_err() { 1 } else { 0 })
}

/// `epoll_of`, its -errno an `io::Error`.
fn epoll(fds: &[i32]) -> io::Result<OwnedFd> {
    epoll_of(fds, libc::EPOLLIN as u32).map_err(|e| io::Error::from_raw_os_error(-e as i32))
}

/// Destroying a VM takes ~10 ms (KVM waits for RCU grace periods), so a
/// child sharing our memory (CLONE_VM, cheaper than a fork's page-table
/// copy) holds the VM until every thread of ours, KVM's huge-page recovery
/// thread among them, has exited, then exits.
/// Our stdio is closed first: a harness reads output until it closes.
pub(super) fn exit_before_teardown(vm: Vm) {
    // SAFETY: stdio, flushed, which nothing writes again: the process
    // exits next.
    (0..3).for_each(|fd| _ = unsafe { libc::close(fd) });
    // Its number alone, open until we exit.
    let Ok(pidfd) = super::pidfd(process::id()).map(IntoRawFd::into_raw_fd) else {
        return;
    };
    extern "C" fn teardown(pidfd: *mut libc::c_void) -> libc::c_int {
        let fd = pidfd as libc::c_int; // a number, not a pointer
        let mut ended = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let priority: libc::c_int = 0; // the kernel's sched_param, whole
        let every = [u64::MAX; 16]; // a cpu_set_t: 1024 cores
        // SAFETY: bare system calls on this child's locals and stack. CLONE_VM
        // shares the parent's thread pointer too, so a libc wrapper would
        // read and write errno and cancellation state in the parent's
        // thread while it exits.
        unsafe {
            // Idle, so it never runs before whoever waits for our exit.
            let policy = libc::SCHED_IDLE as usize;
            bare_syscall(libc::SYS_sched_setscheduler, 0, policy, &raw const priority as usize);
            // Any core may run it, not only our caller's.
            let cores = every.as_ptr() as usize;
            bare_syscall(libc::SYS_sched_setaffinity, 0, size_of_val(&every), cores);
            // poll never restarts after a signal; on any other error the
            // teardown just comes early.
            let forever = -1isize as usize;
            let interrupted = -libc::EINTR as isize;
            let fds = &raw mut ended as usize;
            while bare_syscall(libc::SYS_poll, fds, 1, forever) == interrupted {}
        }
        0 // clone's trampoline passes it to the exit system call
    }
    let stack = Box::leak(vec![0u128; 1024].into_boxed_slice()); // 16 KiB
    let top = stack.as_mut_ptr_range().end.cast();
    let flags = libc::CLONE_VM | libc::SIGCHLD;
    let arg = pidfd as *mut libc::c_void; // the pidfd's number
    // SAFETY: `stack` is leaked, so lives as long as the child; `teardown`
    // touches nothing else of the memory CLONE_VM shares.
    if unsafe { libc::clone(teardown, top, flags, arg) } < 0 {
        return;
    }
    std::mem::forget(vm); // the child's exit frees it
}

/// A system call's result, or its negated errno: no libc wrapper, so no
/// errno written.
unsafe fn bare_syscall(number: libc::c_long, a: usize, b: usize, c: usize) -> isize {
    let result;
    // SAFETY: the caller's, for the call; the instruction itself clobbers
    // rcx and r11 alone and touches no stack.
    unsafe {
        std::arch::asm!("syscall", inlateout("rax") number as isize => result,
            in("rdi") a, in("rsi") b, in("rdx") c,
            lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use picobox_abi::control::EXITED;
    use std::fs;

    /// An exec requested with one fd left, the accept's, runs: its watch takes
    /// no fd (`command_wait`). In a process of its own, its fd limit 64.
    #[test]
    fn an_exec_with_one_fd_left_ends_no_environment() {
        let test = "env::serve::tests::an_exec_with_one_fd_left_ends_no_environment";
        if !crate::tests::run_alone(test) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("pbox-one-fd-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("env.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut server =
            Endpoint::new(listener, path.clone(), None, String::new()).live(false).unwrap();
        let mut client = UnixStream::connect(&path).unwrap();
        let exec = crate::Exec { argv: vec!["true".into()], ..Default::default() };
        client.write_all(&exec.message(0)).unwrap();
        let few = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
        // SAFETY: the kernel reads `few`.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &few) }, 0);
        let mut taken = Vec::new();
        while let Ok(fd) = File::open("/dev/null") {
            taken.push(fd);
        }
        taken.pop(); // one fd left
        assert!(matches!(server.handle_request(), Ok(None)), "the exec not given to the guest");
        drop(taken);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A client that connects and sends no request (stopped between the two)
    /// holds the server, and the VM waiting on it, at most `REQUEST_READ_TIMEOUT`:
    /// then it is let go, and the guest runs on.
    #[test]
    fn a_client_that_never_asks_is_let_go() {
        let dir = std::env::temp_dir().join(format!("pbox-never-asks-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("env.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut server =
            Endpoint::new(listener, path.clone(), None, String::new()).live(false).unwrap();
        let stalled = UnixStream::connect(&path).unwrap();
        let (done, asked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let none_yet = matches!(server.handle_request(), Ok(Some(Input::NoneYet)));
            done.send(none_yet).unwrap();
        });
        let within = REQUEST_READ_TIMEOUT + Duration::from_secs(5);
        assert_eq!(asked.recv_timeout(within), Ok(true), "the server held by a silent client");
        drop(stalled);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A command whose output finds its client gone: SIGKILL is the
    /// guest's as soon as it has read what it was given before, with no
    /// wait in a POLL between (`stdin_fd` none), given once; then the
    /// guest waits for the command's end. In a process of its own: one
    /// another test forks meanwhile would hold the client open.
    #[test]
    fn a_failed_send_kills_at_the_next_read() {
        let test = "env::serve::tests::a_failed_send_kills_at_the_next_read";
        if !crate::tests::run_alone(test) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("pbox-failed-send-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("env.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut server =
            Endpoint::new(listener, path.clone(), None, String::new()).live(false).unwrap();
        let exec = crate::Exec { argv: vec!["yes".into()], ..Default::default() }.message(0);
        let kill = message(CANCEL, &[]);
        // The client goes with all of its EXEC read, or part of it.
        for read_before in [exec.len(), HEAD] {
            let mut client = UnixStream::connect(&path).unwrap();
            client.write_all(&exec).unwrap();
            let mut given = vec![0; read_before];
            let first = server.stdin(&mut given).unwrap();
            assert!(matches!(first, Input::Read(n) if n == read_before));
            drop(client);
            server.output(Channel::STDOUT, b"y").unwrap();
            while given.len() < exec.len() + kill.len() {
                assert_eq!(server.stdin_fd(), None, "a wait before the SIGKILL");
                let mut buf = [0; 64];
                let Input::Read(n) = server.stdin(&mut buf).unwrap() else { panic!("none yet") };
                given.extend(&buf[..n]);
            }
            assert_eq!(given, [&exec[..], &kill].concat());
            server.output(Channel::STDOUT, b"y").unwrap(); // dropped, with no second SIGKILL
            assert!(matches!(server.stdin(&mut [0; 64]), Ok(Input::NoneYet)));
            let waits_on = server.stdin_fd().expect("the command's end awaited");
            assert!(!is_readable(waits_on, 0));
            let exited = [&[EXITED; HEAD][..], &137i32.to_le_bytes()].concat();
            server.output(Channel::CONTROL, &exited).unwrap();
        }
        drop(server);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_abandoned_exec_releases_its_frame() {
        let path = std::env::temp_dir().join(format!("pbox-abandoned-{}.sock", process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let mut server =
            Endpoint::new(listener, path.clone(), None, String::new()).live(false).unwrap();
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&head(request::EXEC, 2 * MOST_STDIN)).unwrap();
        drop(client);
        assert!(matches!(server.handle_request(), Ok(Some(Input::NoneYet))));
        assert!(server.input.capacity() <= HEAD + MOST_STDIN);

        let mut client = UnixStream::connect(path).unwrap();
        let exec = crate::Exec::default().message(0);
        client.write_all(&exec).unwrap();
        let mut buf = [0; 64];
        let Input::Read(n) = server.stdin(&mut buf).unwrap() else { panic!("no exec") };
        assert_eq!(&buf[..n], exec);
    }
}
