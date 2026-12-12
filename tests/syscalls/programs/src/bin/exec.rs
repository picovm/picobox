//! execve replaces the program and closes the fds marked close-on-exec,
//! keeping the others. Runs itself again with an argument, by a relative
//! path to a chain of symlinks to a hard link: /proc/self/exe is still
//! absolute (glibc's ld.so asserts it), and names the file. A thread other
//! than the first execs, after writing through a shared file mapping: the
//! new program reads what it wrote, its tid is its pid (tgkill finds it so),
//! and it has no alternate signal stack, and
//! AT_RANDOM bytes of its own, and AT_EXECFN naming the path it was run by,
//! a script's for its interpreter (uutils' coreutils, one program for all,
//! reads it to pick the utility, taking its length unchecked). It execs /proc/self/exe, and that names the
//! file still (Chrome starts its helpers so). Arguments past a quarter of
//! the stack rlimit together are E2BIG, and the caller goes on (xargs sizes
//! its batches by that limit). The new program has the default handlers
//! but for the ignored, and the default FPU state (MXCSR, x87's control
//! word). A vfork parent goes on at its child's exec, not its exit.
//! The new program's name (/proc/self/comm) is the basename of the path
//! exec was given: a script's, not its interpreter's, and a symlink's,
//! not its target's (pgrep and killall find a script so); PR_SET_NAME
//! sets it, cut to 15 bytes, PR_GET_NAME reads it back, and a fork keeps it.

#![no_std]
#![no_main]

use guest::errno::{E2BIG, ELOOP, ENOEXEC};
use guest::linux::*;
use guest::{println, syscall3};
use linux_raw_sys::auxvec::{AT_EXECFN, AT_RANDOM};

guest::entry!(main);

static mut STACK: [u64; 2048] = [0; 2048];
static mut MAP: u64 = 0;
/// One argument, NUL-terminated, under the 128 KiB each may be.
static ARG: [u8; 64 * 1024] = {
    let mut arg = [b'a'; 64 * 1024];
    arg[64 * 1024 - 1] = 0;
    arg
};

/// The 16 bytes AT_RANDOM points at, in hex, NUL-terminated.
fn at_random() -> [u8; 33] {
    let bytes = guest::aux(AT_RANDOM as u64).unwrap() as *const u8;
    let mut hex = [0u8; 33];
    for i in 0..16 {
        let b = unsafe { *bytes.add(i) };
        hex[2 * i] = b"0123456789abcdef"[(b >> 4) as usize];
        hex[2 * i + 1] = b"0123456789abcdef"[(b & 0xf) as usize];
    }
    hex
}

/// Where /proc/self/exe points.
fn exe(link: &mut [u8; 256]) -> &[u8] {
    let exe = c"/proc/self/exe".as_ptr() as u64;
    let at = AT_FDCWD as u64;
    let n = guest::syscall4(__NR_readlinkat, at, exe, link.as_mut_ptr() as u64, 256);
    &link[..n.max(0) as usize]
}

/// /proc/self/comm, its newline left out.
fn comm(buf: &mut [u8; 32]) -> &[u8] {
    let fd = guest::open(c"/proc/self/comm", O_RDONLY) as u64;
    let n = guest::read(fd, buf);
    guest::close(fd);
    &buf[..n.max(1) as usize - 1]
}

/// The SSE and x87 control words.
fn fpu_controls() -> (u32, u16) {
    let (mut mxcsr, mut fcw) = (0u32, 0u16);
    let (m, f) = (&raw mut mxcsr, &raw mut fcw);
    unsafe { core::arch::asm!("stmxcsr [{}]", "fnstcw [{}]", in(reg) m, in(reg) f) };
    (mxcsr, fcw)
}

/// A signal's handler, as rt_sigaction answers.
fn handler(sig: u32) -> u64 {
    let mut old = [0u64; 4];
    guest::syscall4(__NR_rt_sigaction, sig as u64, 0, old.as_mut_ptr() as u64, 8);
    old[0]
}

extern "C" fn nothing(_: i32) {}

fn main() -> u64 {
    let fd_open = |fd| syscall3(__NR_fcntl, fd, F_GETFD as u64, 0) >= 0;
    if let Some(vforked) = guest::args().nth(1).filter(|a| a.to_bytes().starts_with(b"vfork ")) {
        // Its parent goes on only now, and writes this pipe.
        let mut got = [0u8; 1];
        guest::read((vforked.to_bytes()[6] - b'0') as u64, &mut got);
        println!("the vfork child, after its exec, read {:?}", got[0] as char);
        return 0;
    }
    if guest::args().count() > 2 {
        println!("after exec of /proc/self/exe, the file: {}", exe(&mut [0; 256]).ends_with(b"/b"));
        println!("its name: {:?}", core::str::from_utf8(comm(&mut [0; 32])));
        const PR_SET_NAME: u64 = 15;
        const PR_GET_NAME: u64 = 16;
        syscall3(__NR_prctl, PR_SET_NAME, c"a-name-of-twenty-bytes".as_ptr() as u64, 0);
        let mut got = [0xffu8; 16];
        syscall3(__NR_prctl, PR_GET_NAME, got.as_mut_ptr() as u64, 0);
        let mut buf = [0; 32];
        let set = core::str::from_utf8(comm(&mut buf));
        println!("PR_SET_NAME: PR_GET_NAME {:?}, its name {set:?}", core::str::from_utf8(&got));
        if guest::fork() == 0 {
            println!("its fork's name: {:?}", core::str::from_utf8(comm(&mut buf)));
            guest::exit(0);
        }
        guest::wait(-1);
        return 0;
    }
    if guest::args().count() > 1 {
        println!("after exec: fd 3 open: {}, fd 4 open: {}", fd_open(3), fd_open(4));
        // The old program's AT_RANDOM came as the argument: each gets its own.
        let old = guest::args().nth(1).unwrap().to_bytes();
        println!("AT_RANDOM new: {}", &at_random()[..32] != old);
        let execfn = guest::aux(AT_EXECFN as u64);
        let execfn = execfn.map(|p| unsafe { core::ffi::CStr::from_ptr(p as *const _) });
        println!("AT_EXECFN: {execfn:?}");
        println!("its name: {:?}", core::str::from_utf8(comm(&mut [0; 32])));
        let (pid, tid) = (syscall3(__NR_getpid, 0, 0, 0), syscall3(__NR_gettid, 0, 0, 0));
        let found = syscall3(__NR_tgkill, pid as u64, pid as u64, 0) == 0;
        println!("its tid its pid: {}, tgkill(pid, pid) finds it: {found}", tid == pid);
        // stack_t: sp, flags (then padding), size.
        let mut old = [0u64; 3];
        syscall3(__NR_sigaltstack, 0, old.as_mut_ptr() as u64, 0);
        println!("no alternate signal stack: {}", old[1] as u32 == SS_DISABLE);
        let (usr1, usr2) = (handler(SIGUSR1), handler(SIGUSR2));
        println!("SIGUSR1's handler the default: {}, SIGUSR2 ignored: {}", usr1 == 0, usr2 == 1);
        let (mxcsr, fcw) = fpu_controls();
        println!("MXCSR {mxcsr:#x}, x87's control word {fcw:#x}");
        let mut link = [0u8; 256];
        let link = exe(&mut link);
        println!(
            "exe absolute: {}, the file, not the symlink run: {}",
            link.first() == Some(&b'/'),
            link.ends_with(b"/sub/b")
        );
        let mut buf = [0u8; 4];
        let fd = guest::open(c"../shared", O_RDONLY) as u64;
        guest::read(fd, &mut buf);
        println!("the shared mapping's write: {:?}", core::str::from_utf8(&buf));
        let me = c"/proc/self/exe";
        let argv = [me.as_ptr(), me.as_ptr(), me.as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        syscall3(__NR_execve, me.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64);
        return 1;
    }
    let cloexec = guest::open(c"data/hello.txt", O_RDONLY | O_CLOEXEC);
    let plain = guest::open(c"data/hello.txt", O_RDONLY);
    println!("before exec: fds {cloexec} and {plain}");
    // A script that runs itself is ELOOP, a broken ELF file ENOEXEC (not a
    // kernel panic), and a script run with no argv at all works.
    let script = |path: &core::ffi::CStr, bytes: &[&[u8]]| {
        let flags = (O_WRONLY | O_CREAT | O_TRUNC) as u64;
        let fd = guest::syscall4(__NR_openat, AT_FDCWD as u64, path.as_ptr() as u64, flags, 0o755);
        bytes.iter().for_each(|b| _ = guest::write(fd as u64, b));
        guest::close(fd as u64);
    };
    let run = |path: &core::ffi::CStr, argv: &[*const u8]| {
        let envp = [core::ptr::null::<u8>()];
        let (p, a, e) = (path.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64);
        syscall3(__NR_execve, p, a, e)
    };
    script(c"data/loop", &[b"#!data/loop\n"]);
    script(c"data/bad", &[b"\x7fELF\x02", &[0; 20]]);
    let null = [core::ptr::null::<u8>()];
    println!(
        "ELOOP {}, ENOEXEC {}",
        -run(c"data/loop", &null) == ELOOP as i64,
        -run(c"data/bad", &null) == ENOEXEC as i64
    );
    // A program of one read-only segment whose .bss starts mid-page runs
    // (a kernel panic once), and reads the byte after its file part as the
    // file has it, not zeroed: Linux's zeroing faults there, and is
    // ignored. It exits with that byte.
    script(c"data/rodata-bss", &[&read_only_bss()]);
    if guest::fork() == 0 {
        run(c"data/rodata-bss", &null);
        guest::exit(1);
    }
    println!("a read-only segment's .bss: exit {}", guest::wait(-1) >> 8);
    // 3 MiB of arguments, past the 2 MiB an 8 MiB stack rlimit allows.
    let mut big = [ARG.as_ptr(); 49];
    big[48] = core::ptr::null();
    println!("E2BIG {}", -run(c"/proc/self/exe", &big) == E2BIG as i64);
    script(c"data/s", &[b"#!", guest::args().next().unwrap().to_bytes(), b"\n"]);
    if guest::fork() == 0 {
        run(c"data/s", &null);
        guest::exit(1);
    }
    guest::wait(-1);
    let (r, w) = guest::pipe(0);
    unsafe { VFORKED = *b"vfork 0\0" };
    unsafe { VFORKED[6] += r as u8 };
    let flags = (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64;
    let top = (&raw mut STACK as u64) + size_of::<[u64; 2048]>() as u64;
    unsafe { guest::spawn(flags, top, core::ptr::null_mut(), core::ptr::null_mut(), vfork_exec) };
    guest::write(w, b"x");
    guest::wait(-1);
    println!("the vfork parent went on at its child's exec");
    guest::close(r);
    guest::close(w);
    // As ./b from its directory, b a hard link to a copy of this program
    // whose first name is gone: /proc/self/exe is still absolute, though no
    // directory lists the name the file was made with.
    let from = guest::open(guest::args().next().unwrap(), O_RDONLY) as u64;
    let to = guest::open(c"data/a", O_WRONLY | O_CREAT) as u64;
    syscall3(__NR_fchmod, to, 0o755, 0);
    let mut buf = [0u8; 4096];
    loop {
        let n = guest::read(from, &mut buf);
        if n <= 0 {
            break;
        }
        guest::write(to, &buf[..n as usize]);
    }
    guest::close(to);
    let at = AT_FDCWD as u64;
    let (a, b) = (c"data/a".as_ptr() as u64, c"data/sub/b".as_ptr() as u64);
    guest::syscall6(__NR_linkat, at, a, at, b, 0, 0);
    syscall3(__NR_unlinkat, at, a, 0);
    syscall3(__NR_chdir, c"data/sub".as_ptr() as u64, 0, 0);
    // Run through symlinks, m to l to b, l's by a directory's symlink:
    // /proc/self/exe names the file, in its own directory ($ORIGIN in a
    // venv's python's RPATH is the real python's directory).
    syscall3(__NR_symlinkat, c".".as_ptr() as u64, AT_FDCWD as u64, c"here".as_ptr() as u64);
    syscall3(__NR_symlinkat, c"here/b".as_ptr() as u64, AT_FDCWD as u64, c"l".as_ptr() as u64);
    syscall3(__NR_symlinkat, c"l".as_ptr() as u64, AT_FDCWD as u64, c"m".as_ptr() as u64);
    let (at, path) = (AT_FDCWD as u64, c"../shared".as_ptr() as u64);
    let shared = guest::syscall4(__NR_openat, at, path, (O_RDWR | O_CREAT) as u64, 0o644) as u64;
    guest::write(shared, b"old\n");
    let (rw, flags) = ((PROT_READ | PROT_WRITE) as u64, MAP_SHARED as u64);
    unsafe { MAP = guest::syscall6(__NR_mmap, 0, 4096, rw, flags, shared, 0) as u64 };
    guest::thread(&raw mut STACK, thread);
    loop {
        syscall3(__NR_sched_yield, 0, 0, 0); // until the thread's exec ends this
    }
}

/// A static ELF file, its one segment read-only and executable at 0x400000:
/// the headers, then code exiting with the byte at `TAIL`, the file's last,
/// past the segment's file part (its .bss).
fn read_only_bss() -> [u8; 136] {
    const BASE: u64 = 0x400000;
    const CODE: u64 = 64 + 56; // after the ELF header and the one program header
    const TAIL: u64 = CODE + 15;
    let mut file = [0u8; 136];
    let mut at = 0;
    let mut put = |bytes: &[u8]| {
        file[at..at + bytes.len()].copy_from_slice(bytes);
        at += bytes.len();
    };
    put(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    put(&2u16.to_le_bytes()); // ET_EXEC
    put(&0x3eu16.to_le_bytes()); // x86-64
    put(&1u32.to_le_bytes());
    put(&(BASE + CODE).to_le_bytes()); // entry
    put(&64u64.to_le_bytes()); // program headers
    put(&[0; 12]); // no sections; flags
    // The sizes of the headers, one program header, no sections.
    for half in [64u16, 56, 1, 64, 0, 0] {
        put(&half.to_le_bytes());
    }
    put(&1u32.to_le_bytes()); // PT_LOAD
    put(&5u32.to_le_bytes()); // PF_R | PF_X
    // Its offset, addresses, sizes in the file and in memory, alignment.
    for word in [0, BASE, BASE, TAIL, 0x2000, 0x1000] {
        put(&u64::to_le_bytes(word));
    }
    put(&[0x0f, 0xb6, 0x3c, 0x25]); // movzx edi, byte ptr [BASE + TAIL]
    put(&((BASE + TAIL) as u32).to_le_bytes());
    put(&[0xb8, 60, 0, 0, 0, 0x0f, 0x05]); // exit
    put(&[7]);
    file
}

static mut ALT_STACK: [u8; 16384] = [0; 16384];
/// The vfork child's argument: "vfork " and the pipe's read end.
static mut VFORKED: [u8; 8] = [0; 8];

extern "C" fn vfork_exec() {
    let me = c"/proc/self/exe";
    let argv = [me.as_ptr(), (&raw const VFORKED).cast(), core::ptr::null()];
    let envp = [core::ptr::null::<u8>()];
    syscall3(__NR_execve, me.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64);
    guest::exit(1);
}

extern "C" fn thread() {
    // The new program starts without the old one's alternate stack.
    let stack = [(&raw mut ALT_STACK) as u64, 0, 16384];
    syscall3(__NR_sigaltstack, stack.as_ptr() as u64, 0, 0);
    // Handlers but the ignored, and the FPU's state, are reset.
    guest::sigaction(SIGUSR1, nothing as *const () as u64, 0);
    guest::sigaction(SIGUSR2, 1, 0); // SIG_IGN
    let (mxcsr, fcw) = (0x7f80u32, 0x27fu16); // rounding toward zero; 53-bit precision
    unsafe { core::arch::asm!("ldmxcsr [{}]", "fldcw [{}]", in(reg) &mxcsr, in(reg) &fcw) };
    unsafe { core::ptr::copy_nonoverlapping(b"new\n".as_ptr(), MAP as *mut u8, 4) };
    let me = c"./m";
    let random = at_random();
    let argv = [me.as_ptr(), random.as_ptr().cast(), core::ptr::null()];
    let envp = [core::ptr::null::<u8>()];
    let ret = syscall3(__NR_execve, me.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64);
    println!("execve failed: {ret}");
    guest::exit(1);
}
