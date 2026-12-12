//! Our init, /.kernook/init (docs/running.md, "init"): pid 1, which the
//! kernel boots with no arguments. Its fds: 0 CONTROL, the host's frames
//! (lib.rs), 1 and 2 the stdout and stderr channels, 3 EVENTS, its own
//! answers; 0 and 3 close-on-exec, and no other process can open them
//! (the kernel's /proc refuses them). The first frame says what to do:
//! RUN, become its program (`nook run`); SERVE, start it in the background
//! and run each EXEC's command after, one at a time, sending how it ended
//! on EVENTS, until CONTROL ends (a stop). Commands write to fds 1 and 2,
//! init's; each reads its stdin from a pipe of its own, which init fills
//! from its EXEC, so a job a command left reads none of the next one's.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm, naked_asm};
use kernook_init::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

const CONTROL: usize = 0;
const EVENTS: usize = 3;

/// The most of a command's strings (each with its NUL and its pointer):
/// Linux's ARG_MAX, the kernel's execve room.
const ROOM: usize = 2 << 20;
const MOST_STRINGS: usize = ROOM / 9;

/// How a command's process is made: vfork's, which copies nothing and
/// runs until its exec, or fork's (measured both).
const SPAWN: u32 = CLONE_VM | CLONE_VFORK | SIGCHLD;

/// What init keeps, mapped at its start: the boot's frame (its
/// environment every command's), an EXEC's counts and strings, a chunk of
/// its stdin on the way to the pipe, the pointer arrays an exec takes, and
/// a stack for a child until its exec.
struct Memory {
    boot: [u8; ROOM],
    frame: [u8; COUNTS + ROOM],
    chunk: [u8; 1 << 16],
    base_env: [usize; MOST_STRINGS + 1],
    argv: [usize; MOST_STRINGS + 1],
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

/// The command running: its pid; its stdin's pipe (if still open), the
/// bytes of its stdin still on CONTROL, and the part of `chunk` read and
/// not yet written to the pipe.
#[derive(Clone, Copy)]
struct Running {
    pid: isize,
    pipe: Option<usize>,
    left: usize,
    at: usize,
    end: usize,
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    naked_asm!("and rsp, -16", "call {}", sym main);
}

extern "C" fn main() -> ! {
    let size = size_of::<Memory>();
    let prot = (PROT_READ | PROT_WRITE) as usize;
    let flags = (MAP_PRIVATE | MAP_ANONYMOUS) as usize;
    let at = syscall(__NR_mmap, [0, size, prot, flags, !0, 0]);
    // SAFETY: a fresh mapping of a Memory's size, zeroed: integers alone.
    let memory = unsafe { &mut *(at as *mut Memory) };
    let mut head = [0u8; HEAD];
    read_exact(&mut head);
    let len = u32::from_le_bytes(head[1..].try_into().unwrap()) as usize;
    read_exact(&mut memory.boot[..len]);
    let boot = parse(&memory.boot[..len], &mut memory.argv, &mut memory.base_env);
    // The environment's directory, made if missing, as Docker's WORKDIR.
    let cwd = cstr(boot.0);
    let mut parent = [0u8; 4096];
    for i in (1..cwd.len().min(parent.len())).filter(|&i| cwd[i] == b'/') {
        parent[..i].copy_from_slice(&cwd[..i]);
        parent[i] = 0;
        syscall(__NR_mkdir, [parent.as_ptr() as usize, 0o755, 0, 0, 0, 0]);
    }
    syscall(__NR_mkdir, [boot.0 as usize, 0o755, 0, 0, 0, 0]);
    let cd = syscall(__NR_chdir, [boot.0 as usize, 0, 0, 0, 0, 0]);
    if cd < 0 {
        say_no_directory(cwd, -cd as u32);
        exit(125) // as Docker's run refusing a bad workdir
    }
    if head[0] == SERVE {
        serve(memory)
    }
    // RUN: its program in init's place, the rest of CONTROL its stdin.
    syscall(__NR_fcntl, [CONTROL, F_SETFD as usize, 0, 0, 0, 0]);
    exit(exec_down_path(memory.argv.as_ptr(), memory.base_env.as_ptr()))
}

/// `nook run -d`'s pid 1: the entrypoint in the background, then each
/// EXEC's command, its end said on EVENTS; orphans reaped; at CONTROL's
/// end, the entrypoint sent SIGTERM and given a second.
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
    let mut entrypoint = Some(spawn(&entry, &mut memory.stack)).filter(|&pid| pid > 0);
    let base_envc = memory.base_env.iter().position(|&p| p == 0).unwrap();
    let mut running: Option<Running> = None;
    loop {
        let mut status = 0u32;
        loop {
            let options = WNOHANG as usize;
            let pid = syscall(__NR_wait4, [!0, &raw mut status as usize, options, 0, 0, 0]);
            if pid <= 0 {
                break;
            }
            entrypoint = entrypoint.filter(|&entry| entry != pid);
            if let Some(command) = running.filter(|command| command.pid == pid) {
                running = None;
                // Its stdin's rest read and dropped, so CONTROL's next byte
                // is the next frame's.
                end_stdin(command, &mut memory.chunk);
                let code = match status & 0x7f {
                    0 => (status >> 8) & 0xff,
                    sig => 128 + sig,
                };
                exited(code);
            }
        }
        // CONTROL read before any wait, so that its READ's none yet is the
        // last response before the idle wait. While a command runs, only a
        // CANCEL comes, once its stdin is all read.
        let stdin_left = running.is_some_and(|command| command.left > 0);
        let mut head = [0u8; HEAD];
        let got = match stdin_left {
            true => -(EAGAIN as isize),
            false => syscall(__NR_read, [CONTROL, head.as_mut_ptr() as usize, HEAD, 0, 0, 0]),
        };
        if got == 0 {
            stop(entrypoint)
        }
        if got < 0 {
            // Nothing yet (EAGAIN): wait for it, room in the pipe, or a
            // child's end (EINTR).
            let pipe = running.and_then(|command| command.pipe).map_or(-1, |fd| fd as i32);
            let mut fds = [pollfd(CONTROL as i32, POLLIN), pollfd(pipe, POLLOUT)];
            let unmasked: u64 = 0;
            let watched = if stdin_left { &mut fds[1..] } else { &mut fds[..] };
            let (at, n) = (watched.as_mut_ptr() as usize, watched.len());
            syscall(__NR_ppoll, [at, n, 0, &raw const unmasked as usize, 8, 0]);
            if fds[1].revents != 0
                && let Some(command) = &mut running
            {
                feed(command, &mut memory.chunk);
            }
            continue;
        }
        read_exact(&mut head[got as usize..]);
        let len = u32::from_le_bytes(head[1..].try_into().unwrap()) as usize;
        match head[0] {
            EXEC if running.is_none() => running = start(memory, len, base_envc, null),
            CANCEL => {
                if let Some(command) = running {
                    // Its process group, and itself if it left that.
                    for pid in [-command.pid, command.pid] {
                        syscall(__NR_kill, [pid as usize, SIGKILL as usize, 0, 0, 0, 0]);
                    }
                }
            }
            _ => drop_bytes(len, &mut memory.chunk),
        }
    }
}

/// An EXEC's command started, its frame `len` long: its strings read
/// whole, its stdin left on CONTROL for `feed`. None if it can't be (its
/// strings past an exec's room: E2BIG's 126; no process).
fn start(memory: &mut Memory, len: usize, base_envc: usize, null: usize) -> Option<Running> {
    let mut counts = [0u8; COUNTS];
    read_exact(&mut counts);
    let strings = u32::from_le_bytes(counts[8..].try_into().unwrap()) as usize;
    if strings > memory.frame.len() - COUNTS {
        drop_bytes(len - COUNTS, &mut memory.chunk);
        exited(126);
        return None;
    }
    let payload = &mut memory.frame[..COUNTS + strings];
    payload[..COUNTS].copy_from_slice(&counts);
    read_exact(&mut payload[COUNTS..]);
    let (cwd, envc, _) = parse(payload, &mut memory.argv, &mut memory.envp);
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
    let left = len - COUNTS - strings;
    let mut ends = [0u32; 2];
    let flags = (O_CLOEXEC | O_NONBLOCK) as usize;
    let piped =
        left > 0 && syscall(__NR_pipe2, [ends.as_mut_ptr() as usize, flags, 0, 0, 0, 0]) == 0;
    if piped {
        // Its read end blocking, as a shell's pipe is.
        syscall(__NR_fcntl, [ends[0] as usize, F_SETFL as usize, 0, 0, 0, 0]);
    }
    let stdio = Stdio::Stdin(if piped { ends[0] as usize } else { null });
    let (argv, envp) = (memory.argv.as_ptr(), memory.envp.as_ptr());
    let pid = spawn(&Spawn { argv, envp, cwd, stdio }, &mut memory.stack);
    if piped {
        close(ends[0] as usize);
    }
    let command = Running { pid, pipe: piped.then_some(ends[1] as usize), left, at: 0, end: 0 };
    if pid < 0 {
        end_stdin(command, &mut memory.chunk);
        exited(126);
        return None;
    }
    Some(command)
}

/// Write what the pipe takes of the command's stdin, read from CONTROL a
/// chunk at a time; the pipe closed once all of it went, or none can (its
/// reader gone), the rest then read and dropped.
fn feed(command: &mut Running, chunk: &mut [u8]) {
    let Some(pipe) = command.pipe else { return };
    if command.at == command.end {
        let n = command.left.min(chunk.len());
        read_exact(&mut chunk[..n]);
        (command.left, command.at, command.end) = (command.left - n, 0, n);
    }
    let rest = &chunk[command.at..command.end];
    let n = syscall(__NR_write, [pipe, rest.as_ptr() as usize, rest.len(), 0, 0, 0]);
    if n > 0 {
        command.at += n as usize;
    }
    let gone = n < 0 && n != -(EAGAIN as isize);
    let all = command.at == command.end && command.left == 0;
    if all || gone {
        close(pipe);
        command.pipe = None;
        drop_bytes(command.left, chunk);
        command.left = 0;
    }
}

/// The command's stdin given up: its pipe closed, its rest on CONTROL
/// read and dropped.
fn end_stdin(command: Running, chunk: &mut [u8]) {
    if let Some(pipe) = command.pipe {
        close(pipe);
    }
    drop_bytes(command.left, chunk);
}

/// `len` bytes of CONTROL read and dropped, through `chunk`.
fn drop_bytes(mut len: usize, chunk: &mut [u8]) {
    while len > 0 {
        let n = len.min(chunk.len());
        read_exact(&mut chunk[..n]);
        len -= n;
    }
}

/// The command's end, `code`, on EVENTS.
fn exited(code: u32) {
    let mut event = [0u8; HEAD + 4];
    event[..HEAD].copy_from_slice(&head(EXITED, 4));
    event[HEAD..].copy_from_slice(&code.to_le_bytes());
    write_all(EVENTS, &event);
}

/// A stop: the entrypoint, if it still runs, sent SIGTERM (its process
/// group), and waited for a second at most; then the VM's end.
fn stop(entrypoint: Option<isize>) -> ! {
    if let Some(entry) = entrypoint {
        syscall(__NR_kill, [-entry as usize, SIGTERM as usize, 0, 0, 0, 0]);
        let deadline = monotonic() + 1_000_000_000;
        let unmasked: u64 = 0;
        // Each SIGCHLD ends a wait (another child's too), until its own.
        while syscall(__NR_wait4, [entry as usize, 0, WNOHANG as usize, 0, 0, 0]) == 0 {
            let Some(left) = deadline.checked_sub(monotonic()).filter(|&ns| ns > 0) else { break };
            let wait = [left / 1_000_000_000, left % 1_000_000_000];
            let (wait, unmasked) = (wait.as_ptr() as usize, &raw const unmasked as usize);
            syscall(__NR_ppoll, [0, 0, wait, unmasked, 8, 0]);
        }
    }
    exit(0)
}

/// A child of `spawn` (made as SPAWN says), on `stack`: its pid.
fn spawn(spawn: &Spawn, stack: &mut [u8]) -> isize {
    let top = stack.as_mut_ptr_range().end as usize & !15;
    let (f, arg) = (child as *const () as usize, spawn as *const Spawn as usize);
    // SAFETY: `child` runs on `stack`, which nothing else uses meanwhile:
    // a vfork's parent waits for its exec, a fork's has its own copy.
    unsafe { clone(SPAWN as usize, top, f, arg) }
}

/// The child: its own process group (CANCEL kills it), its stdio and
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
    // SAFETY: argv and envp are NULL-ended arrays of C strings (`parse`).
    let (argv0, envp_all) = unsafe { (*argv, core::slice::from_raw_parts(envp, MOST_STRINGS)) };
    if argv0 == 0 {
        return 127;
    }
    let cmd = cstr(argv0 as *const u8);
    let vars = envp_all.iter().take_while(|&&p| p != 0).map(|&p| cstr(p as *const u8));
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
/// into `payload`; the directory, the variables' count, and the stdin.
fn parse<'a>(
    payload: &'a [u8],
    argv: &mut [usize],
    envp: &mut [usize],
) -> (*const u8, usize, &'a [u8]) {
    let (argc, envc, strings, stdin) = command(payload);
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
    (cwd, envc, stdin)
}

/// The C string at `s`, without its NUL.
fn cstr<'a>(s: *const u8) -> &'a [u8] {
    // SAFETY: every string here is NUL-ended (a payload's).
    unsafe { core::ffi::CStr::from_ptr(s.cast()).to_bytes() }
}

/// Fill `buf` from CONTROL, waiting as it must (a non-blocking CONTROL's
/// EAGAIN); CONTROL's end ends init, between frames only (the host sends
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

/// CLOCK_MONOTONIC, in ns.
fn monotonic() -> u64 {
    let mut ts = [0u64; 2];
    syscall(__NR_clock_gettime, [CLOCK_MONOTONIC as usize, ts.as_mut_ptr() as usize, 0, 0, 0, 0]);
    ts[0] * 1_000_000_000 + ts[1]
}
