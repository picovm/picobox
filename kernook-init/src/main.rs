//! Our init, /kernook-init (docs/running.md, "init"): pid 1, which the
//! kernel boots with no arguments. Its fds: 0 CONTROL, the host's messages
//! in and its own out (lib.rs), close-on-exec, which no other process can
//! open (the kernel's /proc refuses it); 1 and 2 the stdout and stderr
//! channels. The first message, an EXEC, is the entrypoint: in the
//! foreground (`nook run`), init becomes its program, the rest of CONTROL
//! its stdin; in the background (`nook run -d`), init starts it as its
//! child, its stdio /dev/null, and serves until CONTROL ends (a stop):
//! each EXEC's command runs, one at a time, its variables added to the
//! entrypoint's, its fds 1 and 2 init's, its stdin a pipe of its own fed
//! by STDIN messages (so a job a command left reads none of the next
//! one's), a SIGNAL sent to it, and how it ended said on CONTROL.
//! Orphans are reaped.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm, naked_asm};
use core::mem::MaybeUninit;
use kernook_init::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

const CONTROL: usize = 0;

/// The most of a command's strings (each with its NUL and its pointer):
/// Linux's ARG_MAX, the kernel's execve room.
const ROOM: usize = 2 << 20;
const MOST_STRINGS: usize = ROOM / 9;

/// How a command's process is made: vfork's, which copies nothing and
/// runs until its exec, or fork's (measured both).
const SPAWN: u32 = CLONE_VM | CLONE_VFORK | SIGCHLD;

/// What init keeps, in its .bss (zeroed by the loader, beside its code:
/// an mmap of it took two page tables more, each walked and freed at a
/// foreground entrypoint's exec): the entrypoint's EXEC (its variables
/// every command's), a later EXEC, a chunk of stdin on the way to a pipe,
/// the pointer arrays an exec takes, and a stack for a child until its
/// exec. The fields' order is fixed (`repr(C)`): a foreground
/// entrypoint's arguments and variables (`argv`, the one array) and its
/// strings (`entry`) start in the leaf table of init's code, so its exec
/// frees no other.
#[repr(C)]
struct Memory {
    argv: [usize; MOST_STRINGS + 2],
    entry: [u8; FLAGS + COUNTS + ROOM],
    exec: [u8; FLAGS + COUNTS + ROOM],
    chunk: [u8; 1 << 16],
    base_env: [usize; MOST_STRINGS + 1],
    envp: [usize; 2 * MOST_STRINGS + 1],
    stack: [u8; 1 << 16],
}

/// What a child starts from: its program's arguments and environment
/// (NULL-ended arrays of C strings), its directory (empty: init's), and
/// its stdio.
struct Spawn {
    argv: *const usize,
    envp: *const usize,
    cwd: *const u8,
    stdio: Stdio,
}

/// A child's stdio, by fds of init's (close-on-exec, dup'd into place).
enum Stdio {
    /// The entrypoint's: all three /dev/null, this fd.
    Null(usize),
    /// A command's: its stdin this fd (a pipe's read end, or /dev/null);
    /// fds 1 and 2 init's.
    Stdin(usize),
}

/// The command running: its pid, its stdin's pipe while it is open, and
/// the STDIN message on its way to that pipe.
struct Child {
    pid: isize,
    stdin: Option<usize>,
    feeding: Feeding,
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

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    naked_asm!("and rsp, -16", "call {}", sym main);
}

extern "C" fn main() -> ! {
    static mut MEMORY: MaybeUninit<Memory> = MaybeUninit::zeroed();
    // SAFETY: zeroed integers alone (a Memory), and main's only reference
    // to it.
    let memory = unsafe { &mut *(&raw mut MEMORY).cast::<Memory>() };
    let mut head = [0u8; HEAD];
    read_exact(&mut head);
    let len = u32::from_le_bytes(head[1..].try_into().unwrap()) as usize;
    read_exact(&mut memory.entry[..len]);
    let (&flags, payload) = memory.entry[..len].split_first().unwrap();
    let background = flags & BACKGROUND != 0;
    // A foreground entrypoint's variables after its arguments, in `argv`.
    let (argv, envp) = match background {
        true => (&mut memory.argv[..], &mut memory.base_env[..]),
        false => {
            let (argc, _, _) = command(payload);
            memory.argv.split_at_mut(argc + 1)
        }
    };
    let (cwd, _) = parse(payload, argv, envp);
    let envp = envp.as_ptr();
    // The environment's directory, made if missing, as Docker's WORKDIR
    // (most images' is there: one chdir).
    let dir = cstr(cwd);
    let mut cd = syscall(__NR_chdir, [cwd as usize, 0, 0, 0, 0, 0]);
    if cd == -(ENOENT as isize) {
        let mut parent = [0u8; 4096];
        for i in (1..dir.len().min(parent.len())).filter(|&i| dir[i] == b'/') {
            parent[..i].copy_from_slice(&dir[..i]);
            parent[i] = 0;
            syscall(__NR_mkdir, [parent.as_ptr() as usize, 0o755, 0, 0, 0, 0]);
        }
        syscall(__NR_mkdir, [cwd as usize, 0o755, 0, 0, 0, 0]);
        cd = syscall(__NR_chdir, [cwd as usize, 0, 0, 0, 0, 0]);
    }
    if cd < 0 {
        say_no_directory(dir, -cd as u32);
        exit(125) // as Docker's run refusing a bad workdir
    }
    if background {
        serve(memory)
    }
    // In the foreground: its program in init's place, the rest of CONTROL
    // its stdin.
    syscall(__NR_fcntl, [CONTROL, F_SETFD as usize, 0, 0, 0, 0]);
    exit(exec_down_path(memory.argv.as_ptr(), envp))
}

/// `nook run -d`'s pid 1: the entrypoint in the background, then each
/// EXEC's command, its end said on CONTROL, STDIN messages fed to it;
/// orphans reaped; at CONTROL's end (a stop), the VM's end at once.
fn serve(memory: &mut Memory) -> ! {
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
    let entry = Spawn { argv, envp: base_env, cwd, stdio: Stdio::Null(null) };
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
                // message's.
                end_input(&mut command);
                drop_bytes(command.feeding.left, &mut memory.chunk);
                let code = match status & 0x7f {
                    0 => (status >> 8) & 0xff,
                    sig => 128 + sig,
                };
                exited(code);
            }
        }
        // CONTROL read before any wait, so that its READ's none yet is the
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
                (EXEC, None) => running = start(memory, len, base_envc, null),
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
        // Nothing yet (EAGAIN): wait for it, room in the pipe, or a child's
        // end (EINTR).
        let pipe = running.as_ref().filter(|_| feeding).and_then(|command| command.stdin);
        let mut fds =
            [pollfd(CONTROL as i32, POLLIN), pollfd(pipe.map_or(-1, |fd| fd as i32), POLLOUT)];
        let unmasked: u64 = 0;
        syscall(__NR_ppoll, [fds.as_mut_ptr() as usize, 2, 0, &raw const unmasked as usize, 8, 0]);
        if fds[1].revents != 0
            && let Some(command) = &mut running
        {
            feed(command, &mut memory.chunk);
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
/// counts don't hold: 126 too; no process).
fn start(memory: &mut Memory, len: usize, base_envc: usize, null: usize) -> Option<Child> {
    if !(FLAGS + COUNTS..=memory.exec.len()).contains(&len) {
        drop_bytes(len, &mut memory.chunk);
        exited(126);
        return None;
    }
    read_exact(&mut memory.exec[..len]);
    let payload = &memory.exec[FLAGS..len];
    let (argc, envc, strings) = command(payload);
    // More pointers than its arrays hold, the environment's variables too.
    let too_many = argc >= memory.argv.len() || envc + base_envc >= memory.envp.len();
    // Counts of more strings than it holds (each NUL-ended, the directory
    // first).
    let nuls = strings.iter().filter(|&&b| b == 0).count();
    if too_many || nuls < 1 + argc + envc {
        exited(126);
        return None;
    }
    let (cwd, envc) = parse(payload, &mut memory.argv, &mut memory.envp);
    // Its variables, then the environment's it doesn't set.
    let mut n = envc;
    for i in 0..base_envc {
        let var = cstr(memory.base_env[i] as *const u8);
        let name = &var[..var.iter().position(|&b| b == b'=').map_or(var.len(), |i| i + 1)];
        let ours = &memory.envp[..envc];
        if !ours.iter().any(|&p| cstr(p as *const u8).starts_with(name)) {
            memory.envp[n] = memory.base_env[i];
            n += 1;
        }
    }
    memory.envp[n] = 0;
    // Its stdin a pipe init feeds (or /dev/null if none can be made).
    let mut ends = [0u32; 2];
    let flags = (O_CLOEXEC | O_NONBLOCK) as usize;
    let piped = syscall(__NR_pipe2, [ends.as_mut_ptr() as usize, flags, 0, 0, 0, 0]) == 0;
    let [read, write] = ends.map(|fd| fd as usize);
    if piped {
        // Its read end blocking, as a shell's pipe is.
        syscall(__NR_fcntl, [read, F_SETFL as usize, 0, 0, 0, 0]);
    }
    let stdio = Stdio::Stdin(if piped { read } else { null });
    let (argv, envp) = (memory.argv.as_ptr(), memory.envp.as_ptr());
    let mut command = Child {
        pid: spawn(&Spawn { argv, envp, cwd, stdio }, &mut memory.stack),
        stdin: None,
        feeding: Feeding::default(),
    };
    if piped {
        close(read);
        command.stdin = Some(write);
    }
    if command.pid < 0 {
        end_input(&mut command);
        exited(126);
        return None;
    }
    Some(command)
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

/// A child of `spawn` (made as SPAWN says), on `stack`: its pid.
fn spawn(spawn: &Spawn, stack: &mut [u8]) -> isize {
    let top = stack.as_mut_ptr_range().end as usize & !15;
    let (f, arg) = (child as *const () as usize, spawn as *const Spawn as usize);
    // SAFETY: `child` runs on `stack`, which nothing else uses meanwhile:
    // a vfork's parent waits for its exec, a fork's has its own copy.
    unsafe { clone(SPAWN as usize, top, f, arg) }
}

/// The child: its own process group (a SIGNAL's), its stdio and
/// directory, its signals unblocked, its program exec'd; or its end with
/// the code Docker's gives (2: the directory missing, as a shell's `cd`;
/// else exec's).
extern "C" fn child(spawn: &Spawn) -> ! {
    syscall(__NR_setpgid, [0, 0, 0, 0, 0, 0]);
    let (stdin, fds) = match spawn.stdio {
        Stdio::Null(null) => (null, 0..3),
        Stdio::Stdin(stdin) => (stdin, 0..1),
    };
    for fd in fds {
        syscall(__NR_dup2, [stdin, fd, 0, 0, 0, 0]);
    }
    let cwd = cstr(spawn.cwd);
    if !cwd.is_empty() && syscall(__NR_chdir, [spawn.cwd as usize, 0, 0, 0, 0, 0]) < 0 {
        exit(2)
    }
    let none: u64 = 0;
    syscall(__NR_rt_sigprocmask, [SIG_SETMASK as usize, &raw const none as usize, 0, 8, 0, 0]);
    exit(exec_down_path(spawn.argv, spawn.envp))
}

/// Exec argv[0] as execvp finds it, or the code Docker's gives if none
/// runs: 127 none found (or no command), 126 one found that can't run
/// (one that is no program too: no /bin/sh retry, as runc's).
fn exec_down_path(argv: *const usize, envp: *const usize) -> u64 {
    // SAFETY: argv and envp are NULL-ended arrays of C strings (`parse`),
    // each read up to its NULL alone.
    let argv0 = unsafe { *argv };
    if argv0 == 0 {
        return 127;
    }
    let cmd = cstr(argv0 as *const u8);
    // SAFETY: as argv's, above.
    let pointers = (0..).map(|i| unsafe { *envp.add(i) });
    let vars = pointers.take_while(|&p| p != 0).map(|p| cstr(p as *const u8));
    let path = vars.filter_map(|var| var.strip_prefix(b"PATH=")).next().unwrap_or(b"");
    let dirs = if cmd.contains(&b'/') { &b""[..] } else { path };
    let mut failed = ENOENT;
    let mut file = [0u8; 4096];
    for dir in dirs.split(|&b| b == b':') {
        // An empty entry (or a command with a slash) is the command itself.
        let slash: &[u8] = if dir.is_empty() { b"" } else { b"/" };
        let len = dir.len() + slash.len() + cmd.len();
        if len >= file.len() {
            continue;
        }
        let parts = [dir, slash, cmd, b"\0"];
        let mut at = 0;
        for part in parts {
            file[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        // A name that isn't there is skipped by a walk alone: execve would
        // copy the arguments and environment first.
        let there = syscall(__NR_access, [file.as_ptr() as usize, F_OK as usize, 0, 0, 0, 0]);
        let args = [file.as_ptr() as usize, argv as usize, envp as usize, 0, 0, 0];
        let e = if there < 0 { -there as u32 } else { -syscall(__NR_execve, args) as u32 };
        if e != ENOENT && e != ENOTDIR {
            failed = e;
        }
    }
    if failed == ENOENT { 127 } else { 126 }
}

/// A command's payload (lib.rs's `command`) as an exec takes it: its
/// directory, `argv`'s and `envp`'s pointers (each array NULL-ended)
/// into `payload`; the directory and the variables' count.
fn parse(payload: &[u8], argv: &mut [usize], envp: &mut [usize]) -> (*const u8, usize) {
    let (argc, envc, strings) = command(payload);
    let base = strings.as_ptr() as usize;
    let ends = strings.iter().enumerate().filter(|(_, b)| **b == 0);
    let mut starts = core::iter::once(base).chain(ends.map(|(i, _)| base + i + 1));
    let cwd = starts.next().unwrap() as *const u8;
    for (slots, count) in [(argv, argc), (envp, envc)] {
        for slot in &mut slots[..count] {
            *slot = starts.next().unwrap();
        }
        slots[count] = 0;
    }
    (cwd, envc)
}

/// The C string at `s`, without its NUL.
fn cstr<'a>(s: *const u8) -> &'a [u8] {
    // SAFETY: every string here is NUL-ended (a payload's).
    unsafe { core::ffi::CStr::from_ptr(s.cast()).to_bytes() }
}

/// Fill `buf` from CONTROL, waiting as it must (a non-blocking CONTROL's
/// EAGAIN); CONTROL's end ends init, between messages only (the host sends
/// them whole).
fn read_exact(buf: &mut [u8]) {
    let mut got = 0;
    while got < buf.len() {
        let rest = &mut buf[got..];
        match syscall(__NR_read, [CONTROL, rest.as_mut_ptr() as usize, rest.len(), 0, 0, 0]) {
            0 => exit(0),
            n if n > 0 => got += n as usize,
            _ => {
                let mut fds = [pollfd(CONTROL as i32, POLLIN)];
                syscall(__NR_ppoll, [fds.as_mut_ptr() as usize, 1, 0, 0, 0, 0]);
            }
        }
    }
}

fn write_all(fd: usize, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let n = syscall(__NR_write, [fd, bytes.as_ptr() as usize, bytes.len(), 0, 0, 0]);
        if n <= 0 {
            return;
        }
        bytes = &bytes[n as usize..];
    }
}

/// "working directory <cwd>: <why>" on stderr.
fn say_no_directory(cwd: &[u8], e: u32) {
    let why: &[u8] = match e {
        ENOTDIR => b"not a directory",
        ENOENT => b"no such file or directory",
        _ => b"not one",
    };
    for part in [&b"working directory "[..], cwd, b": ", why, b"\n"] {
        write_all(2, part);
    }
}

fn pollfd(fd: i32, events: u32) -> pollfd {
    pollfd { fd, events: events as i16, revents: 0 }
}

fn close(fd: usize) {
    syscall(__NR_close, [fd, 0, 0, 0, 0, 0]);
}

fn exit(code: u64) -> ! {
    syscall(__NR_exit_group, [code as usize, 0, 0, 0, 0, 0]);
    unreachable!()
}

fn syscall(nr: u32, [a, b, c, d, e, f]: [usize; 6]) -> isize {
    let ret: isize;
    // SAFETY: a Linux syscall; those here read and write only what their
    // arguments point at.
    unsafe {
        asm!("syscall", inlateout("rax") nr as isize => ret, in("rdi") a, in("rsi") b,
            in("rdx") c, in("r10") d, in("r8") e, in("r9") f, lateout("rcx") _, lateout("r11") _,
            options(nostack));
    }
    ret
}

/// SIGCHLD's handler: nothing, but there, so the signal ends ppoll's wait.
extern "C" fn nothing() {}

global_asm!(
    r#"
    // clone(flags, stack, f, arg): the child calls f(arg) on `stack`, and
    // never returns; the parent gets its pid.
    .global clone
clone:
    mov     [rsi - 8], rdx
    mov     [rsi - 16], rcx
    sub     rsi, 16
    xor     edx, edx
    xor     r10d, r10d
    xor     r8d, r8d
    mov     eax, 56
    syscall
    test    rax, rax
    jnz     1f
    pop     rdi
    pop     rax
    call    rax
    ud2
1:
    ret

    // Where SIGCHLD's handler returns: rt_sigreturn.
    .global restorer
restorer:
    mov     eax, 15
    syscall
"#
);

unsafe extern "C" {
    fn clone(flags: usize, stack: usize, f: usize, arg: usize) -> isize;
    fn restorer();
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(126)
}
