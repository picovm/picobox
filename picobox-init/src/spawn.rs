//! A command's process: what it starts from, the vfork, the child's
//! setup, the PATH search and Docker's exit codes, the parse of its
//! payload, and its variables: its own, the environment's, and Docker's
//! defaults.

use crate::sys::*;
use crate::user::User;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ioctl::TIOCSCTTY;
use picobox_abi::control::*;

/// How a command's process is made: vfork's, which copies nothing and
/// runs until its exec, or fork's.
const SPAWN: u32 = CLONE_VM | CLONE_VFORK | SIGCHLD;

/// What a child starts from: its program's arguments and environment
/// (NULL-ended arrays of C strings), its directory (empty: init's), its
/// stdio, and its user.
pub struct Spawn<'a> {
    pub argv: *const usize,
    pub envp: *const usize,
    pub cwd: *const u8,
    pub stdio: Stdio,
    pub user: &'a User,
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

/// The child: its own session and process group, its stdio, directory and
/// user, its signals unblocked, its program exec'd; or its end with
/// Docker's code (2: the directory missing, as a shell's `cd`). Pid 1 too,
/// becoming a foreground entrypoint.
pub extern "C" fn child(spawn: &Spawn) -> ! {
    syscall!(__NR_setsid);
    let (stdin, fds) = match spawn.stdio {
        Stdio::Null(null) => (null, 0..3),
        Stdio::Stdin(stdin) => (stdin, 0..1),
        Stdio::Terminal(pts) => {
            // Its group the terminal's foreground one: a typed ^C its SIGINT.
            syscall!(__NR_ioctl, pts, TIOCSCTTY);
            (pts, 0..3)
        }
    };
    for fd in fds {
        syscall!(__NR_dup2, stdin, fd);
    }
    let cwd = cstr(spawn.cwd);
    if !cwd.is_empty() && syscall!(__NR_chdir, spawn.cwd) < 0 {
        exit(2)
    }
    spawn.user.take();
    let none: u64 = 0;
    syscall!(__NR_rt_sigprocmask, SIG_SETMASK, &raw const none, 0, 8);
    exit(exec_down_path(spawn.argv, spawn.envp))
}

/// Exec argv[0] as execvp finds it, or the code Docker's gives if none
/// runs: 127 none found (or no command), 126 one found that can't run
/// (one that is no program too: no /bin/sh retry, as runc's).
fn exec_down_path(argv: *const usize, envp: *const usize) -> u64 {
    // SAFETY: argv and envp are NULL-ended arrays of C strings (`parse`,
    // `variables`),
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
        let there = syscall!(__NR_access, file.as_ptr(), F_OK);
        let e = if there < 0 { there } else { syscall!(__NR_execve, file.as_ptr(), argv, envp) };
        let e = -e as u32;
        if e != ENOENT && e != ENOTDIR {
            failed = e;
        }
    }
    if failed == ENOENT { 127 } else { 126 }
}

/// Fill the NULL-ended arrays with pointers into the command's strings.
/// Return its directory and user, or None if there are too few NUL-ended strings.
pub fn parse<'a>(
    command: Command<'a>,
    argv: &mut [usize],
    envp: &mut [usize],
) -> Option<(*const u8, &'a [u8])> {
    let Command { argc, envc, strings, .. } = command;
    let ended = strings.split_inclusive(|&b| b == 0).take_while(|s| s.ends_with(&[0]));
    let mut starts = ended.map(|s| s.as_ptr() as usize);
    let cwd = starts.next()? as *const u8;
    let user = cstr(starts.next()? as *const u8);
    for (slots, count) in [(argv, argc), (envp, envc)] {
        for slot in &mut slots[..count] {
            *slot = starts.next()?;
        }
        slots[count] = 0;
    }
    Some((cwd, user))
}

/// How many variables `defaults` gives.
pub const DEFAULTS: usize = 4;

/// What a program gets where nothing sets it, as Docker's: PATH, its
/// user's HOME, HOSTNAME, and on a terminal TERM, as tmux needs (docker's
/// `xterm`: ncurses-base's, so in an image's terminfo where a client's
/// may not be), else a NULL.
pub fn defaults(user: &User, hostname: &Hostname, terminal: bool) -> [usize; DEFAULTS] {
    let term = if terminal { c"TERM=xterm".as_ptr() as usize } else { 0 };
    let (home, hostname) = (user.home.as_ptr() as usize, hostname.as_ptr() as usize);
    [DEFAULT_PATH.as_ptr() as usize, home, hostname, term]
}

/// A program's variables: after its own, the first `count` of `envp`,
/// those of `base` (its NULL-ended environment's) it doesn't set, then
/// the `defaults` neither sets; one set empty is set.
pub fn variables(envp: &mut [usize], mut count: usize, base: &[usize], defaults: &[usize]) {
    for vars in [base, defaults] {
        let set = count;
        for var in vars.iter().copied().take_while(|&var| var != 0) {
            if !is_set(&envp[..set], var) {
                envp[count] = var;
                count += 1;
            }
        }
    }
    envp[count] = 0;
}

/// Whether `vars` set the variable `var` names, even empty.
fn is_set(vars: &[usize], var: usize) -> bool {
    let var = cstr(var as *const u8);
    let name = var.split_inclusive(|&b| b == b'=').next().unwrap_or(var);
    vars.iter().any(|&p| cstr(p as *const u8).starts_with(name))
}

/// Each of uname's six strings: sysname, nodename, release, version,
/// machine, domainname.
const UTS_FIELD: usize = 65;
const HOSTNAME_NAME: &[u8] = b"HOSTNAME=";
/// A `HOSTNAME=` variable: the name, uname's nodename and its NUL.
pub type Hostname = [u8; HOSTNAME_NAME.len() + UTS_FIELD];

/// The machine's, as Docker's is the container's.
pub fn hostname() -> Hostname {
    let mut uts = [0u8; 6 * UTS_FIELD];
    syscall!(__NR_uname, uts.as_mut_ptr());
    let mut hostname = [0; size_of::<Hostname>()];
    hostname[..HOSTNAME_NAME.len()].copy_from_slice(HOSTNAME_NAME);
    hostname[HOSTNAME_NAME.len()..].copy_from_slice(&uts[UTS_FIELD..][..UTS_FIELD]);
    hostname
}
