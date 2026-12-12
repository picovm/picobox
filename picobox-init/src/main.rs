//! Our init, /pbox-init (docs/running.md, "init"): pid 1, which the
//! kernel boots with no arguments. Its fds: 0 CONTROL, the host's messages
//! in and its own out (lib.rs), close-on-exec, which no other process can
//! open (the kernel's /proc refuses it); 1 and 2 the stdout and stderr
//! channels. The first message, an EXEC, is the entrypoint: in the
//! foreground (`pbox run`), init becomes its program, the rest of CONTROL
//! its stdin; in the background (`pbox run -d`), init starts it as its
//! child, its stdio /dev/null, and serves until CONTROL ends (a stop):
//! each EXEC's command runs, one at a time, its variables added to the
//! entrypoint's, its fds 1 and 2 init's, its stdin a pipe of its own fed
//! by STDIN messages (so a job a command left reads none of the next
//! one's), a SIGNAL sent to it, and how it ended said on CONTROL.
//! Each command runs as its user, the entrypoint's by default (the
//! image's USER); serving, init stays root. Orphans are reaped. Its
//! parts: here the start (the user, the directory, then the foreground's
//! exec or the background's serving), serve.rs the background's loop,
//! spawn.rs a command's process, user.rs a user's ids, sys.rs the
//! syscalls, dump.rs the tool a command runs it as (`/pbox-init dump
//! ...`).

#![no_std]
#![no_main]

mod dump;
mod serve;
mod spawn;
mod sys;
mod user;

use core::arch::naked_asm;
use core::mem::MaybeUninit;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_init::*;
use serve::serve;
use spawn::{DEFAULTS, DEFAULTS_ROOM, defaults, exec_down_path, parse};
use sys::*;
use user::User;

/// The most of a command's strings (each with its NUL and its pointer):
/// Linux's ARG_MAX, the kernel's execve room.
const ROOM: usize = 2 << 20;
const MOST_STRINGS: usize = ROOM / 9;

/// What init keeps, in its .bss (zeroed by the loader, beside its code:
/// an mmap of it took two page tables more, each walked and freed at a
/// foreground entrypoint's exec): the entrypoint's EXEC (its variables
/// every command's), a later EXEC, a chunk of stdin on the way to a pipe
/// (or /etc/passwd or /etc/group, read to find a user), the pointer
/// arrays an exec takes, a stack for a child until its exec, and the
/// entrypoint's user and a later command's. The fields' order is fixed (`repr(C)`): a foreground
/// entrypoint's arguments and variables (`argv`, the one array) and its
/// strings (`entry`) start in the leaf table of init's code, so its exec
/// frees no other.
#[repr(C)]
struct Memory {
    argv: [usize; MOST_STRINGS + DEFAULTS + 2],
    entry: [u8; FLAGS + COUNTS + ROOM],
    exec: [u8; FLAGS + COUNTS + ROOM],
    chunk: [u8; 1 << 16],
    base_env: [usize; MOST_STRINGS + DEFAULTS + 1],
    envp: [usize; 2 * MOST_STRINGS + DEFAULTS + 1],
    stack: [u8; 1 << 16],
    entry_user: User,
    user: User,
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    naked_asm!("mov rdi, rsp", "and rsp, -16", "call {}", sym main);
}

extern "C" fn main(sp: *const usize) -> ! {
    // SAFETY: the first stack, as exec builds it: argc, then argv.
    let argv = unsafe { core::slice::from_raw_parts(sp.add(1).cast::<*const u8>(), *sp) };
    // Run as a command with arguments: a tool (dump.rs); as pid 1, argv is
    // its name alone.
    if argv.len() > 1 {
        dump::tool(&argv[1..])
    }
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
    let (cwd, user, envc) = parse(payload, argv, envp);
    // A user not found fails the start, as docker's run (125).
    let Ok(user) = user::find(user, &mut memory.chunk) else { exit(125) };
    memory.entry_user = user;
    // Whether the image's variables set HOME: then every command has
    // theirs, whatever its user.
    let home_set = envp[..envc].iter().any(|&p| cstr(p as *const u8).starts_with(b"HOME="));
    // On main's stack: main never returns, so they outlive every exec.
    let mut room = [0u8; DEFAULTS_ROOM];
    defaults(envp, envc, &mut room, &memory.entry_user);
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
        serve(memory, home_set)
    }
    // In the foreground: its program in init's place, as its user, the
    // rest of CONTROL its stdin, opened again read-only, so a write to it
    // fails (EBADF) as one to a pipe's read end does, not taken and
    // dropped by the host. dup2 leaves fd 0 open across the exec.
    memory.entry_user.take();
    let path = c"/proc/self/fd/0".as_ptr() as usize;
    let stdin = syscall(__NR_open, [path, O_RDONLY as usize, 0, 0, 0, 0]) as usize;
    syscall(__NR_dup2, [stdin, CONTROL, 0, 0, 0, 0]);
    close(stdin);
    exit(exec_down_path(memory.argv.as_ptr(), envp))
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

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(126)
}
