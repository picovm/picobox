//! A command's process: what it starts from, the vfork, the child's
//! setup, the PATH search and Docker's exit codes, the parse of its
//! payload, and Docker's default variables.

use crate::sys::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::TIOCSCTTY;
use picobox_guest::*;

/// How a command's process is made: vfork's, which copies nothing and
/// runs until its exec, or fork's (measured both).
const SPAWN: u32 = CLONE_VM | CLONE_VFORK | SIGCHLD;

/// What a child starts from: its program's arguments and environment
/// (NULL-ended arrays of C strings), its directory (empty: init's), and
/// its stdio.
pub struct Spawn {
    pub argv: *const usize,
    pub envp: *const usize,
    pub cwd: *const u8,
    pub stdio: Stdio,
}

/// A child's stdio, by fds of init's (close-on-exec, dup'd into place).
pub enum Stdio {
    /// The entrypoint's: all three /dev/null, this fd.
    Null(usize),
    /// A command's: its stdin this fd (a pipe's read end, or /dev/null);
    /// fds 1 and 2 init's.
    Stdin(usize),
    /// A TERMINAL command's: all three this fd, a pseudo-terminal's
    /// terminal end, its controlling terminal too.
    Terminal(usize),
}

/// A child of `spawn` (made as SPAWN says), on `stack`: its pid.
pub fn spawn(spawn: &Spawn, stack: &mut [u8]) -> isize {
    let top = stack.as_mut_ptr_range().end as usize & !15;
    let (f, arg) = (child as *const () as usize, spawn as *const Spawn as usize);
    // SAFETY: `child` runs on `stack`, which nothing else uses meanwhile:
    // a vfork's parent waits for its exec, a fork's has its own copy.
    unsafe { clone(SPAWN as usize, top, f, arg) }
}

/// The child: its own session and process group (a SIGNAL's; a session,
/// as a terminal's needs), its stdio and directory, its signals
/// unblocked, its program exec'd; or its end with the code Docker's gives
/// (2: the directory missing, as a shell's `cd`; else exec's).
extern "C" fn child(spawn: &Spawn) -> ! {
    syscall(__NR_setsid, [0, 0, 0, 0, 0, 0]);
    let (stdin, fds) = match spawn.stdio {
        Stdio::Null(null) => (null, 0..3),
        Stdio::Stdin(stdin) => (stdin, 0..1),
        Stdio::Terminal(pts) => {
            // Its group the terminal's foreground one: a typed ^C its SIGINT.
            syscall(__NR_ioctl, [pts, TIOCSCTTY as usize, 0, 0, 0, 0]);
            (pts, 0..3)
        }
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
pub fn exec_down_path(argv: *const usize, envp: *const usize) -> u64 {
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
pub fn parse(payload: &[u8], argv: &mut [usize], envp: &mut [usize]) -> (*const u8, usize) {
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

/// How many variables `defaults` may add.
pub const DEFAULTS: usize = 3;
/// How much of /etc/passwd `defaults` reads: root's line is first in
/// every distribution's.
const PASSWD_READ: usize = 4096;
/// Room for the strings `defaults` adds: HOME's, at most what is read of
/// /etc/passwd, and PATH's and HOSTNAME's, under 256 bytes together.
pub const DEFAULTS_ROOM: usize = PASSWD_READ + 256;

/// Docker's defaults after the entrypoint's `envc` variables in `envp`,
/// each only if they leave it out (one there, even empty, is set): PATH,
/// HOME (uid 0's home in /etc/passwd, or `/`, as runc's) and HOSTNAME
/// (uname's nodename, as Docker's hostname). Their strings go in `room`.
pub fn defaults(envp: &mut [usize], mut envc: usize, room: &mut [u8; DEFAULTS_ROOM]) {
    let mut passwd = [0u8; PASSWD_READ];
    let mut uts = [0u8; 6 * UTS_FIELD];
    let mut at = 0;
    for name in [&b"PATH="[..], b"HOME=", b"HOSTNAME="] {
        if envp[..envc].iter().any(|&p| cstr(p as *const u8).starts_with(name)) {
            continue;
        }
        let value = match name {
            b"PATH=" => DEFAULT_PATH.as_bytes(),
            b"HOME=" => home(&mut passwd),
            _ => nodename(&mut uts), // HOSTNAME='s
        };
        envp[envc] = room[at..].as_ptr() as usize;
        envc += 1;
        for part in [name, value, b"\0"] {
            room[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
    }
    envp[envc] = 0;
}

/// uid 0's home in /etc/passwd's whole lines in its first `buf.len()`
/// bytes, or `/`.
fn home(buf: &mut [u8]) -> &[u8] {
    let path = c"/etc/passwd".as_ptr() as usize;
    let fd = syscall(__NR_open, [path, (O_RDONLY | O_CLOEXEC) as usize, 0, 0, 0, 0]);
    if fd < 0 {
        return b"/";
    }
    // One read: a file's gives all it can hold of the head at once.
    let n = syscall(__NR_read, [fd as usize, buf.as_mut_ptr() as usize, buf.len(), 0, 0, 0]);
    close(fd as usize);
    let mut got = n.max(0) as usize;
    // A line the read cut is no line: its home may be cut too.
    if got == buf.len() {
        got = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    }
    // name:password:uid:gid:gecos:home:shell
    for line in buf[..got].split(|&b| b == b'\n') {
        let mut fields = line.split(|&b| b == b':');
        let uid = fields.nth(2);
        let home = fields.nth(2);
        if let (Some(b"0"), Some(home)) = (uid, home) {
            return home;
        }
    }
    b"/"
}

/// Each of uname's six strings: sysname, nodename, release, version,
/// machine, domainname.
const UTS_FIELD: usize = 65;

/// uname's nodename, `uts` its answer.
fn nodename(uts: &mut [u8]) -> &[u8] {
    syscall(__NR_uname, [uts.as_mut_ptr() as usize, 0, 0, 0, 0, 0]);
    cstr(uts[UTS_FIELD..].as_ptr())
}
