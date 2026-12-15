//! Our init, /pbox-init (docs/environments.md, "init"): pid 1. Its fd 0 is
//! CONTROL, the host's messages (picobox-abi's `init`), close-on-exec; 1 and 2 are stdout
//! and stderr. The first message, an EXEC, is the entrypoint: in the
//! foreground, init becomes its program, the rest of CONTROL its stdin; in
//! the background, init starts it and serves until CONTROL ends, running
//! each EXEC's command in turn (serve.rs), each with a stdin pipe of its
//! own, so a job a command left reads none of the next one's. Here the
//! start; spawn.rs a command's process, user.rs its ids, dump.rs the tools.

#![no_std]
#![no_main]

mod dump;
mod load;
mod serve;
mod spawn;
mod sys;
mod user;

use core::arch::naked_asm;
use core::mem::MaybeUninit;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::init::*;
use serve::serve;
use spawn::{DEFAULTS, DEFAULTS_ROOM, Spawn, Stdio, child, defaults, has_var, parse};
use sys::*;
use user::User;

/// The most of a command's strings (each with its NUL and its pointer):
/// Linux's ARG_MAX, the kernel's execve room.
const ROOM: usize = 2 << 20;
const MOST_STRINGS: usize = ROOM / 9;

/// What init keeps, in its .bss (beside its code, so no page tables of its
/// own): the entrypoint's EXEC, a later EXEC, a chunk of stdin on its way
/// to a pipe (or a passwd or group file), the pointer arrays an exec
/// takes, a child's stack, and the users. The fields' order is fixed
/// (`repr(C)`) so a foreground entrypoint's `argv` and `entry` start in the
/// leaf table of init's code, and its exec frees no other.
#[repr(C)]
struct Memory {
    argv: [usize; MOST_STRINGS + DEFAULTS + 2],
    entry: [u8; FLAGS + COUNTS + ROOM],
    exec: [u8; FLAGS + COUNTS + ROOM],
    chunk: [u8; MOST_STDIN],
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
    let len = payload_len(&head);
    read_exact(&mut memory.entry[..len]);
    let (&flags, payload) = memory.entry[..len].split_first().unwrap();
    let background = flags & BACKGROUND != 0;
    // A foreground entrypoint's variables after its arguments, in `argv`.
    let (argv, envp) = if background {
        (&mut memory.argv[..], &mut memory.base_env[..])
    } else {
        let (argc, _, _) = command(payload);
        memory.argv.split_at_mut(argc + 1)
    };
    let (cwd, user, envc) = parse(payload, argv, envp);
    // A user not found fails the start, as docker's run (125).
    let Ok(user) = user::find(user, &mut memory.chunk) else { exit(125) };
    memory.entry_user = user;
    // Whether the image's variables set HOME: then every command has
    // theirs, whatever its user.
    let home_set = has_var(&envp[..envc], b"HOME=");
    // On main's stack: main never returns, so they outlive every exec.
    let mut room = [0u8; DEFAULTS_ROOM];
    defaults(envp, envc, &mut room, &memory.entry_user);
    let envp = envp.as_ptr();
    // The environment's directory, made if missing, as Docker's WORKDIR
    // (most images' is there: one chdir).
    let dir = cstr(cwd);
    let mut cd = syscall!(__NR_chdir, cwd);
    if cd == -(ENOENT as isize) {
        make_dirs(dir);
        cd = syscall!(__NR_chdir, cwd);
    }
    if cd < 0 {
        say_no_directory(dir, -cd as u32);
        exit(125) // as Docker's run refusing a bad workdir
    }
    if background {
        serve(memory, home_set)
    }
    // In the foreground: its program in init's place, the rest of CONTROL
    // its stdin, opened again read-only, so a write to it fails (EBADF) as
    // one to a pipe's read end does.
    let path = c"/proc/self/fd/0".as_ptr();
    let stdin = syscall!(__NR_open, path, O_RDONLY | O_CLOEXEC) as usize;
    let (argv, cwd, user) = (memory.argv.as_ptr(), c"".as_ptr().cast(), &memory.entry_user);
    child(&Spawn { argv, envp, cwd, stdio: Stdio::Stdin(stdin), user })
}

/// "working directory <cwd>: <why>" on stderr.
fn say_no_directory(cwd: &[u8], e: u32) {
    let why: &[u8] = match e {
        ENOTDIR => b"not a directory",
        ENOENT => b"no such file or directory",
        _ => b"not one",
    };
    for part in [&b"working directory "[..], cwd, b": ", why, b"\n"] {
        let _ = write_all(2, part);
    }
}

// picobox-abi, init's protocol's crate, links `alloc` (`Hypercall::decode`'s
// error), which needs an allocator; init allocates nothing.
struct NoHeap;

// SAFETY: every allocation fails (null), as `GlobalAlloc` allows.
unsafe impl core::alloc::GlobalAlloc for NoHeap {
    unsafe fn alloc(&self, _: core::alloc::Layout) -> *mut u8 {
        core::ptr::null_mut()
    }
    unsafe fn dealloc(&self, _: *mut u8, _: core::alloc::Layout) {}
}

#[global_allocator]
static HEAP: NoHeap = NoHeap;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(126)
}
