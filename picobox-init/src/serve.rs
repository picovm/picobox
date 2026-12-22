//! `pbox create`'s pid 1: the commands, their stdin, terminals and
//! signals, and the orphans' reaping.

use crate::spawn::*;
use crate::sys::*;
use crate::{MOST_STRINGS, Memory};
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::TIOCGPTN;
use picobox_abi::control::*;

/// The command running: its pid, its stdin's pipe while it is open (a
/// TERMINAL's: its terminal's master, a dup of it), what of the STDIN
/// message on its way there (read whole into `chunk`) is still to write,
/// and a TERMINAL's master, what it shows read to fd 1,
/// until its end.
struct Child {
    pid: isize,
    stdin: Option<usize>,
    feeding: Range<usize>,
    master: Option<usize>,
}

/// `pbox create`'s pid 1: each
/// EXEC's command, its end said on CONTROL, STDIN messages fed to it;
/// orphans reaped; at CONTROL's end (a stop), the VM's end at once.
pub fn serve(memory: &mut Memory) -> ! {
    // SIGCHLD ends ppoll's wait (with a handler: ignored, it wouldn't);
    // SIGPIPE a write to a pipe whose command has gone. Both blocked but
    // in ppoll; a child unblocks them before its exec.
    let blocked: u64 = 1 << (SIGCHLD - 1) | 1 << (SIGPIPE - 1);
    syscall!(__NR_rt_sigprocmask, SIG_BLOCK, &raw const blocked, 0, 8);
    let action =
        [nothing as *const () as usize, SA_RESTORER as usize, restorer as *const () as usize, 0];
    syscall!(__NR_rt_sigaction, SIGCHLD, action.as_ptr(), 0, 8);
    syscall!(__NR_fcntl, CONTROL, F_SETFL, O_NONBLOCK);
    let null = syscall!(__NR_open, c"/dev/null".as_ptr(), O_RDWR | O_CLOEXEC) as usize;
    let mut running: Option<Child> = None;
    loop {
        reap(&mut running);
        // CONTROL read before any wait, so that its RECV's none yet is the
        // last response before the idle wait.
        if !take_message(memory, &mut running, null) {
            wait(&mut running, &memory.chunk);
        }
    }
}

/// Every child that has ended reaped, and the command's end said if it is
/// among them.
fn reap(running: &mut Option<Child>) {
    let mut status = 0u32;
    loop {
        let pid = syscall!(__NR_wait4, !0, &raw mut status, WNOHANG);
        if pid <= 0 {
            return;
        }
        if let Some(mut command) = running.take_if(|command| command.pid == pid) {
            // Its stdin's pipe closed; what its terminal still shows
            // sent first.
            end_input(&mut command);
            end_terminal(&mut command);
            let code = match status & 0x7f {
                0 => (status >> 8) & 0xff,
                sig => 128 + sig,
            };
            exited(code);
        }
    }
}

/// CONTROL's next message done: false if none is there yet; CONTROL's
/// end ends init. Read
/// while a STDIN message is fed too, so a SIGNAL never waits behind stdin
/// a command doesn't take (the host sends the next STDIN only once this
/// one is taken).
fn take_message(memory: &mut Memory, running: &mut Option<Child>, null: usize) -> bool {
    let mut head = [0u8; HEAD];
    let got = syscall!(__NR_read, CONTROL, head.as_mut_ptr(), HEAD);
    if got == 0 {
        exit(0)
    }
    if got < 0 {
        return false;
    }
    read_exact(&mut head[got as usize..]);
    let len = payload_len(&head);
    match (head[0], running) {
        (EXEC, running @ None) => *running = start(memory, len, null),
        (STDIN, Some(command)) if len == 0 => {
            end_input(command);
            taken();
        }
        (STDIN, Some(command)) if command.feeding.is_empty() => {
            read_exact(&mut memory.chunk[..len]);
            command.feeding = 0..len;
            feed(command, &memory.chunk);
        }
        (SIGNAL, Some(command)) if len == 4 => {
            let mut signal = [0u8; 4];
            read_exact(&mut signal);
            signal_group(command.pid, u32::from_le_bytes(signal) as usize);
        }
        _ => drop_bytes(len),
    }
    true
}

/// Wait for CONTROL, room in the command's pipe for what is fed, what its
/// terminal shows, or a child's end (EINTR); then feed and show.
fn wait(running: &mut Option<Child>, chunk: &[u8]) {
    let command = running.as_ref();
    let fed = command.filter(|command| !command.feeding.is_empty());
    let pipe = fed.and_then(|command| command.stdin);
    let master = command.and_then(|command| command.master);
    let mut fds = [
        pollfd(CONTROL as i32, POLLIN),
        pollfd(pipe.map_or(-1, |fd| fd as i32), POLLOUT),
        pollfd(master.map_or(-1, |fd| fd as i32), POLLIN),
    ];
    let unmasked: u64 = 0;
    syscall!(__NR_ppoll, fds.as_mut_ptr(), 3, 0, &raw const unmasked, 8);
    let Some(command) = running else { return };
    if fds[1].revents != 0 {
        feed(command, chunk);
    }
    if fds[2].revents != 0 {
        show(command);
    }
}

/// `signal` to the process group `pid` leads, and to `pid` itself if it
/// has left that group (once, so a handler runs once).
fn signal_group(pid: isize, signal: usize) {
    syscall!(__NR_kill, -pid, signal);
    if syscall!(__NR_getpgid, pid) != pid {
        syscall!(__NR_kill, pid, signal);
    }
}

/// An EXEC's command started, its message `len` long: None if it can't be
/// (too many strings or a bad message: 126, as E2BIG's; its user not
/// found: 1, as docker exec's, its error on stderr).
fn start(memory: &mut Memory, len: usize, null: usize) -> Option<Child> {
    if len > memory.exec.len() {
        drop_bytes(len);
        return exited(126);
    }
    read_exact(&mut memory.exec[..len]);
    let Some(command) = Command::read(&memory.exec[..len]) else {
        return exited(126);
    };
    let flags = command.flags;
    let argc = command.argc;
    let terminal = flags & TERMINAL != 0;
    let envc = command.envc;
    // More strings than an exec takes (E2BIG): `envp` has room for that
    // many of its own, as many of the environment's, and the defaults.
    if command.argc > MOST_STRINGS || envc > MOST_STRINGS {
        return exited(126);
    }
    let Some((cwd, user)) = parse(command, &mut memory.argv, &mut memory.envp) else {
        return exited(126);
    };
    if flags & (GET | PUT) != 0 {
        return transfer(flags, &memory.argv[..argc], &memory.entry_user);
    }
    // Its user, if it names one, else the entrypoint's.
    let user = if user.is_empty() {
        &memory.entry_user
    } else {
        let Ok(found) = crate::user::find(user, &mut memory.chunk) else {
            return exited(1);
        };
        memory.user = found;
        &memory.user
    };
    let defaults = defaults(user, &memory.hostname, terminal);
    variables(&mut memory.envp, envc, &memory.base_env, &defaults);
    // Its stdio a terminal, typed on through a dup of its master; or its
    // stdin a pipe init feeds (or /dev/null if none can be made). `theirs`,
    // the child's end, is closed once it has its own.
    let (stdio, theirs, stdin, master) = match terminal {
        true => {
            let Some([master, pts]) = open_terminal() else {
                return exited(126);
            };
            let typed = syscall!(__NR_fcntl, master, F_DUPFD_CLOEXEC);
            (Stdio::Terminal(pts), Some(pts), usize::try_from(typed).ok(), Some(master))
        }
        false => match stdin_pipe() {
            Some([read, write]) => (Stdio::Stdin(read), Some(read), Some(write), None),
            None => (Stdio::Stdin(null), None, None, None),
        },
    };
    let (argv, envp) = (memory.argv.as_ptr(), memory.envp.as_ptr());
    let pid = spawn(&Spawn { argv, envp, cwd, stdio, user }, &mut memory.stack);
    if let Some(fd) = theirs {
        close(fd);
    }
    Child::new(pid, stdin, master)
}

impl Child {
    fn new(pid: isize, stdin: Option<usize>, master: Option<usize>) -> Option<Self> {
        let mut command = Child { pid, stdin, feeding: 0..0, master };
        if command.pid < 0 {
            end_input(&mut command);
            end_terminal(&mut command);
            return exited(126);
        }
        Some(command)
    }
}

/// File children never exec. Both reply on a dup of CONTROL.
/// PUT takes its stdin pipe in place of fd 0 and closes the writer
/// so it sees EOF on a short transfer.
#[optimize(size)]
fn transfer(flags: u8, args: &[usize], user: &crate::user::User) -> Option<Child> {
    let pipe = if flags & GET == 0 {
        if args.is_empty() {
            return exited(126);
        }
        let Some(ends) = stdin_pipe() else { return exited(126) };
        Some(ends)
    } else {
        None
    };
    let pid = syscall!(__NR_fork);
    if pid == 0 {
        syscall!(__NR_setsid);
        syscall!(__NR_dup2, CONTROL, crate::dump::REPLY);
        crate::dump::check(b"/", syscall!(__NR_chdir, c"/".as_ptr()));
        let Some(&path) = args.first() else {
            user.take();
            crate::dump::get(None)
        };
        let path = cstr(path as *const u8);
        let format = if flags & Format::Copy as u8 != 0 { Format::Copy } else { Format::Content };
        let Some([read, write]) = pipe else { crate::dump::get(Some((path, format))) };
        close(write);
        syscall!(__NR_dup2, read, CONTROL);
        close(read);
        match format {
            Format::Content => {
                user.take();
                crate::put::write(path)
            }
            Format::Copy => {
                let name = args.get(1).map(|&p| cstr(p as *const u8));
                crate::put::put(path, name)
            }
        }
    }
    let stdin = pipe.map(|[read, write]| {
        close(read);
        write
    });
    Child::new(pid, stdin, None)
}

/// A pipe for a command's stdin, its ends: the read end blocking, as a
/// shell's pipe is; the write end, init's, non-blocking.
fn stdin_pipe() -> Option<[usize; 2]> {
    let mut ends = [0u32; 2];
    if syscall!(__NR_pipe2, ends.as_mut_ptr(), O_CLOEXEC | O_NONBLOCK) < 0 {
        return None;
    }
    let [read, write] = ends.map(|fd| fd as usize);
    syscall!(__NR_fcntl, read, F_SETFL, 0);
    Some([read, write])
}

/// A pseudo-terminal, its ends: the master, non-blocking, and the terminal
/// end, /dev/pts/N; none if either can't be opened. Its size stays the
/// kernel's default, 24x80.
fn open_terminal() -> Option<[usize; 2]> {
    let flags = O_RDWR | O_NOCTTY | O_CLOEXEC;
    let master = syscall!(__NR_open, c"/dev/ptmx".as_ptr(), flags | O_NONBLOCK);
    let master = usize::try_from(master).ok()?;
    let mut n = 0u32;
    if syscall!(__NR_ioctl, master, TIOCGPTN, &raw mut n) < 0 {
        close(master);
        return None;
    }
    // "/dev/pts/", N's digits, the NUL (the rest zeros).
    let prefix = b"/dev/pts/";
    let mut digits = [0; 20];
    let digits = decimal(n.into(), &mut digits);
    let mut path = [0u8; 32];
    path[..prefix.len()].copy_from_slice(prefix);
    path[prefix.len()..][..digits.len()].copy_from_slice(digits);
    let pts = syscall!(__NR_open, path.as_ptr(), flags);
    let Ok(pts) = usize::try_from(pts) else {
        close(master);
        return None;
    };
    Some([master, pts])
}

/// A chunk of what the command's terminal shows, written to fd 1 (its
/// stdout); whether there was any. Its master closed once it can't be
/// read (EIO: no terminal end open), or with none, nothing.
fn show(command: &mut Child) -> bool {
    let Some(master) = command.master else { return false };
    let mut chunk = [0u8; 4096];
    let n = syscall!(__NR_read, master, chunk.as_mut_ptr(), chunk.len());
    if n > 0 {
        let _ = write_all(1, &chunk[..n as usize]);
    } else if n != -(EAGAIN as isize) {
        close(master);
        command.master = None;
    }
    n > 0
}

/// Write what the pipe takes of the STDIN message being fed, in `chunk`;
/// if none can go (its reader gone, or no pipe), the pipe closed and the
/// message's rest dropped.
fn feed(child: &mut Child, chunk: &[u8]) {
    let written = match child.stdin {
        Some(pipe) => {
            let rest = &chunk[child.feeding.clone()];
            syscall!(__NR_write, pipe, rest.as_ptr(), rest.len())
        }
        None => -(EPIPE as isize),
    };
    if written > 0 {
        child.feeding.start += written as usize;
    }
    if written < 0 && written != -(EAGAIN as isize) {
        child.feeding = 0..0;
        end_input(child);
    }
    if child.feeding.is_empty() {
        taken();
    }
}

/// What the command's terminal still shows sent, all of it, and its
/// master closed: read until it is empty (EAGAIN: a job may hold it
/// still) or ended (EIO: no terminal end open). A job left writing there
/// can't refill it meanwhile: these reads don't wait, so nothing else runs.
fn end_terminal(command: &mut Child) {
    while show(command) {}
    if let Some(master) = command.master.take() {
        close(master);
    }
}

/// A STDIN message taken, said on CONTROL (an empty STDIN of init's): the
/// host's next may come.
fn taken() {
    let _ = write_all(CONTROL, &head(STDIN, 0));
}

/// The child's input ended: its pipe closed.
fn end_input(child: &mut Child) {
    if let Some(pipe) = child.stdin.take() {
        close(pipe);
    }
}

/// `len` bytes of CONTROL read and dropped, through a buffer of its own
/// (not `chunk`, which may hold a STDIN message on its way).
fn drop_bytes(mut len: usize) {
    let mut dropped = [0u8; 4096];
    while len > 0 {
        let n = len.min(dropped.len());
        read_exact(&mut dropped[..n]);
        len -= n;
    }
}

/// The command's end, `code`, on CONTROL; no command running, so that a
/// start refused returns it.
fn exited(code: u32) -> Option<Child> {
    let mut message = [0u8; HEAD + 4];
    message[..HEAD].copy_from_slice(&head(EXITED, 4));
    message[HEAD..].copy_from_slice(&code.to_le_bytes());
    let _ = write_all(CONTROL, &message);
    None
}

/// SIGCHLD's handler: nothing, but there, so the signal ends ppoll's wait.
extern "C" fn nothing() {}
