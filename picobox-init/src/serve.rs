//! `pbox run -d`'s pid 1: the commands, their stdin, terminals and
//! signals, and the orphans' reaping.

use crate::Memory;
use crate::spawn::*;
use crate::sys::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::TIOCGPTN;
use picobox_init::*;

/// The command running: its pid, its stdin's pipe while it is open (a
/// TERMINAL's: its terminal's master, a dup of it), the STDIN message on
/// its way there, and a TERMINAL's master, what it shows read to fd 1,
/// until its end.
struct Child {
    pid: isize,
    stdin: Option<usize>,
    feeding: Feeding,
    master: Option<usize>,
}

/// A STDIN message on its way to a pipe: its bytes still on CONTROL, and
/// the part of `chunk` read and not yet written.
#[derive(Clone, Copy, Default)]
struct Feeding {
    left: usize,
    at: usize,
    end: usize,
}

impl Feeding {
    fn going(&self) -> bool {
        self.left > 0 || self.at < self.end
    }
}

/// `pbox run -d`'s pid 1: the entrypoint in the background, then each
/// EXEC's command, its end said on CONTROL, STDIN messages fed to it;
/// orphans reaped; at CONTROL's end (a stop), the VM's end at once.
/// `home_set`: whether the environment's own variables set HOME.
pub fn serve(memory: &mut Memory, home_set: bool) -> ! {
    // SIGCHLD ends ppoll's wait (with a handler: ignored, it wouldn't);
    // SIGPIPE a write to a pipe whose command has gone. Both blocked but
    // in ppoll; a child unblocks them before its exec.
    let blocked: u64 = 1 << (SIGCHLD - 1) | 1 << (SIGPIPE - 1);
    syscall(__NR_rt_sigprocmask, [SIG_BLOCK as usize, &raw const blocked as usize, 0, 8, 0, 0]);
    let action =
        [nothing as *const () as usize, SA_RESTORER as usize, restorer as *const () as usize, 0];
    syscall(__NR_rt_sigaction, [SIGCHLD as usize, action.as_ptr() as usize, 0, 8, 0, 0]);
    syscall(__NR_fcntl, [CONTROL, F_SETFL as usize, O_NONBLOCK as usize, 0, 0, 0]);
    let flags = (O_RDWR | O_CLOEXEC) as usize;
    let null = syscall(__NR_open, [c"/dev/null".as_ptr() as usize, flags, 0, 0, 0, 0]) as usize;
    let (argv, base_env) = (memory.argv.as_ptr(), memory.base_env.as_ptr());
    let cwd = c"".as_ptr().cast();
    let user = &memory.entry_user;
    let entry = Spawn { argv, envp: base_env, cwd, stdio: Stdio::Null(null), user };
    spawn(&entry, &mut memory.stack);
    let base_envc = memory.base_env.iter().position(|&p| p == 0).unwrap();
    let mut running: Option<Child> = None;
    loop {
        let mut status = 0u32;
        loop {
            let options = WNOHANG as usize;
            let pid = syscall(__NR_wait4, [!0, &raw mut status as usize, options, 0, 0, 0]);
            if pid <= 0 {
                break;
            }
            if let Some(mut command) = running.take_if(|command| command.pid == pid) {
                // Its stdin's pipe closed and the rest of a STDIN message
                // for it dropped, so CONTROL's next byte is the next
                // message's; what its terminal still shows sent first.
                end_input(&mut command);
                drop_bytes(command.feeding.left, &mut memory.chunk);
                end_terminal(&mut command);
                let code = match status & 0x7f {
                    0 => (status >> 8) & 0xff,
                    sig => 128 + sig,
                };
                exited(code);
            }
        }
        // CONTROL read before any wait, so that its RECV's none yet is the
        // last response before the idle wait; read while a STDIN message is
        // fed too, so a SIGNAL never waits behind stdin a command doesn't
        // take (the host sends the next STDIN only once this one is taken).
        let feeding = running.as_ref().is_some_and(|command| command.feeding.going());
        let mut head = [0u8; HEAD];
        let got = syscall(__NR_read, [CONTROL, head.as_mut_ptr() as usize, HEAD, 0, 0, 0]);
        if got == 0 {
            exit(0)
        }
        if got > 0 {
            read_exact(&mut head[got as usize..]);
            let len = u32::from_le_bytes(head[1..].try_into().unwrap()) as usize;
            match (head[0], &mut running) {
                (EXEC, None) => running = start(memory, len, base_envc, home_set, null),
                (STDIN, Some(command)) if len == 0 => {
                    end_input(command);
                    taken();
                }
                (STDIN, Some(command)) if !feeding => {
                    command.feeding = Feeding { left: len, ..Feeding::default() };
                    feed(command, &mut memory.chunk);
                }
                (SIGNAL, Some(command)) if len == 4 => {
                    let mut signal = [0u8; 4];
                    read_exact(&mut signal);
                    signal_group(command.pid, u32::from_le_bytes(signal) as usize);
                }
                _ => drop_bytes(len, &mut memory.chunk),
            }
            continue;
        }
        // Nothing yet (EAGAIN): wait for it, room in the pipe, what a
        // terminal shows, or a child's end (EINTR).
        let pipe = running.as_ref().filter(|_| feeding).and_then(|command| command.stdin);
        let master = running.as_ref().and_then(|command| command.master);
        let mut fds = [
            pollfd(CONTROL as i32, POLLIN),
            pollfd(pipe.map_or(-1, |fd| fd as i32), POLLOUT),
            pollfd(master.map_or(-1, |fd| fd as i32), POLLIN),
        ];
        let unmasked: u64 = 0;
        syscall(__NR_ppoll, [fds.as_mut_ptr() as usize, 3, 0, &raw const unmasked as usize, 8, 0]);
        let Some(command) = &mut running else { continue };
        if fds[1].revents != 0 {
            feed(command, &mut memory.chunk);
        }
        if fds[2].revents != 0 {
            show(command);
        }
    }
}

/// `signal` to the process group `pid` leads, and to `pid` itself if it
/// has left that group (once, so a handler runs once).
fn signal_group(pid: isize, signal: usize) {
    syscall(__NR_kill, [-pid as usize, signal, 0, 0, 0, 0]);
    if syscall(__NR_getpgid, [pid as usize, 0, 0, 0, 0, 0]) != pid {
        syscall(__NR_kill, [pid as usize, signal, 0, 0, 0, 0]);
    }
}

/// An EXEC's command started, its message `len` long: None if it can't be
/// (its strings past an exec's room, or more of them than its pointer
/// arrays hold: E2BIG's 126; a message shorter than its counts, or whose
/// counts don't hold: 126 too; no process, or no terminal for a
/// TERMINAL's; its user not found: 1, as docker exec's, its error on
/// stderr).
fn start(
    memory: &mut Memory,
    len: usize,
    base_envc: usize,
    home_set: bool,
    null: usize,
) -> Option<Child> {
    if len > memory.exec.len() {
        drop_bytes(len, &mut memory.chunk);
        exited(126);
        return None;
    }
    read_exact(&mut memory.exec[..len]);
    if len < FLAGS + COUNTS {
        exited(126);
        return None;
    }
    let terminal = memory.exec[0] & TERMINAL != 0;
    let payload = &memory.exec[FLAGS..len];
    let (argc, envc, strings) = command(payload);
    // More pointers than its arrays hold, the environment's variables, its
    // user's HOME and a terminal's TERM too.
    let most_envc = envc + base_envc + 1 + usize::from(terminal);
    let too_many = argc >= memory.argv.len() || most_envc >= memory.envp.len();
    // Counts of more strings than it holds (each NUL-ended, the directory
    // and the user first).
    let nuls = strings.iter().filter(|&&b| b == 0).count();
    if too_many || nuls < 2 + argc + envc {
        exited(126);
        return None;
    }
    let (cwd, user, envc) = parse(payload, &mut memory.argv, &mut memory.envp);
    let mut n = envc;
    // Its user's, if it names one, else the entrypoint's; and that user's
    // HOME, unless its variables or the environment's set one.
    let user = if user.is_empty() {
        &memory.entry_user
    } else {
        let Ok(found) = crate::user::find(user, &mut memory.chunk) else {
            exited(1);
            return None;
        };
        memory.user = found;
        let ours = &memory.envp[..envc];
        let has_home = ours.iter().any(|&p| cstr(p as *const u8).starts_with(b"HOME="));
        if !home_set && !has_home {
            memory.envp[n] = memory.user.home.as_ptr() as usize;
            n += 1;
        }
        &memory.user
    };
    // Its variables, then the environment's it doesn't set.
    let own = n;
    for i in 0..base_envc {
        let var = cstr(memory.base_env[i] as *const u8);
        let name = &var[..var.iter().position(|&b| b == b'=').map_or(var.len(), |i| i + 1)];
        let ours = &memory.envp[..own];
        if !ours.iter().any(|&p| cstr(p as *const u8).starts_with(name)) {
            memory.envp[n] = memory.base_env[i];
            n += 1;
        }
    }
    // A terminal's TERM, as tmux needs: docker's `xterm` (ncurses-base's, so
    // in an image's terminfo where a client's may not be), unless its
    // variables set one.
    let has_term = memory.envp[..n].iter().any(|&p| cstr(p as *const u8).starts_with(b"TERM="));
    if terminal && !has_term {
        memory.envp[n] = c"TERM=xterm".as_ptr() as usize;
        n += 1;
    }
    memory.envp[n] = 0;
    // Its stdio a terminal, typed on through a dup of its master; or its
    // stdin a pipe init feeds (or /dev/null if none can be made). `theirs`,
    // the child's end, is closed once it has its own.
    let (stdio, theirs, stdin, master) = match terminal {
        true => {
            let Some([master, pts]) = open_terminal() else {
                exited(126);
                return None;
            };
            let typed = syscall(__NR_fcntl, [master, F_DUPFD_CLOEXEC as usize, 0, 0, 0, 0]);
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
    let mut command = Child { pid, stdin, feeding: Feeding::default(), master };
    if command.pid < 0 {
        end_input(&mut command);
        end_terminal(&mut command);
        exited(126);
        return None;
    }
    Some(command)
}

/// A pipe for a command's stdin, its ends: the read end blocking, as a
/// shell's pipe is; the write end, init's, non-blocking.
fn stdin_pipe() -> Option<[usize; 2]> {
    let mut ends = [0u32; 2];
    let flags = (O_CLOEXEC | O_NONBLOCK) as usize;
    if syscall(__NR_pipe2, [ends.as_mut_ptr() as usize, flags, 0, 0, 0, 0]) < 0 {
        return None;
    }
    let [read, write] = ends.map(|fd| fd as usize);
    syscall(__NR_fcntl, [read, F_SETFL as usize, 0, 0, 0, 0]);
    Some([read, write])
}

/// A pseudo-terminal, its ends: the master, non-blocking, and the terminal
/// end, /dev/pts/N; none if either can't be opened. Its size is the
/// kernel's for a new one, 24x80 (pty.rs), never changed: no workload
/// resizes it.
fn open_terminal() -> Option<[usize; 2]> {
    let flags = (O_RDWR | O_NOCTTY | O_CLOEXEC) as usize;
    let ptmx = c"/dev/ptmx".as_ptr() as usize;
    let master = syscall(__NR_open, [ptmx, flags | O_NONBLOCK as usize, 0, 0, 0, 0]);
    let master = usize::try_from(master).ok()?;
    let mut n = 0u32;
    if syscall(__NR_ioctl, [master, TIOCGPTN as usize, &raw mut n as usize, 0, 0, 0]) < 0 {
        close(master);
        return None;
    }
    // "/dev/pts/", N's digits (a u32's ten at most), the NUL.
    let mut path = [0u8; 20];
    let prefix = b"/dev/pts/";
    path[..prefix.len()].copy_from_slice(prefix);
    let digits = n.checked_ilog10().unwrap_or(0) as usize + 1;
    let mut rest = n;
    for at in (prefix.len()..prefix.len() + digits).rev() {
        path[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
    }
    let pts = syscall(__NR_open, [path.as_ptr() as usize, flags, 0, 0, 0, 0]);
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
    let n = syscall(__NR_read, [master, chunk.as_mut_ptr() as usize, chunk.len(), 0, 0, 0]);
    if n > 0 {
        write_all(1, &chunk[..n as usize]);
    } else if n != -(EAGAIN as isize) {
        close(master);
        command.master = None;
    }
    n > 0
}

/// Write what the pipe takes of the STDIN message being fed, read from
/// CONTROL a chunk at a time; if none can go (its reader gone, or no pipe),
/// the pipe closed and the message's rest read and dropped.
fn feed(child: &mut Child, chunk: &mut [u8]) {
    let feeding = &mut child.feeding;
    let written = match child.stdin {
        Some(pipe) => {
            if feeding.at == feeding.end {
                let n = feeding.left.min(chunk.len());
                read_exact(&mut chunk[..n]);
                *feeding = Feeding { left: feeding.left - n, at: 0, end: n };
            }
            let rest = &chunk[feeding.at..feeding.end];
            syscall(__NR_write, [pipe, rest.as_ptr() as usize, rest.len(), 0, 0, 0])
        }
        None => -(EPIPE as isize),
    };
    if written > 0 {
        feeding.at += written as usize;
    }
    if written < 0 && written != -(EAGAIN as isize) {
        let left = core::mem::take(feeding).left;
        end_input(child);
        drop_bytes(left, chunk);
    }
    if !child.feeding.going() {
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
    write_all(CONTROL, &head(STDIN, 0));
}

/// The child's input ended: its pipe closed.
fn end_input(child: &mut Child) {
    if let Some(pipe) = child.stdin.take() {
        close(pipe);
    }
}

/// `len` bytes of CONTROL read and dropped, through `chunk`.
fn drop_bytes(mut len: usize, chunk: &mut [u8]) {
    while len > 0 {
        let n = len.min(chunk.len());
        read_exact(&mut chunk[..n]);
        len -= n;
    }
}

/// The command's end, `code`, on CONTROL.
fn exited(code: u32) {
    let mut message = [0u8; HEAD + 4];
    message[..HEAD].copy_from_slice(&head(EXITED, 4));
    message[HEAD..].copy_from_slice(&code.to_le_bytes());
    write_all(CONTROL, &message);
}

/// SIGCHLD's handler: nothing, but there, so the signal ends ppoll's wait.
extern "C" fn nothing() {}
