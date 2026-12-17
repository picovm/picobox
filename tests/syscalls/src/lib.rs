//! Shared runtime for the test programs: raw syscalls, the entry point,
//! `println!`, and a panic handler. Each program is a `no_std` static
//! executable, so it runs both natively and in the VM.

#![no_std]

use core::arch::asm;
use core::ffi::CStr;
use core::fmt;
use core::ptr::null_mut;
use linux_raw_sys::general::*;

pub use linux_raw_sys::errno;
pub use linux_raw_sys::general as linux;
pub use linux_raw_sys::ioctl;
pub use linux_raw_sys::net;

/// A syscall, the rest of its six arguments zero (epoll_pwait's sigmask);
/// the result is a value or -errno, as the kernel returns it.
pub fn syscall4(nr: u32, a: u64, b: u64, c: u64, d: u64) -> i64 {
    syscall6(nr, a, b, c, d, 0, 0)
}

pub fn syscall6(nr: u32, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> i64 {
    let ret: u64;
    unsafe {
        asm!("syscall", inlateout("rax") nr as u64 => ret, in("rdi") a, in("rsi") b, in("rdx") c,
             in("r10") d, in("r8") e, in("r9") f, lateout("rcx") _, lateout("r11") _);
    };
    ret as i64
}

core::arch::global_asm!(
    r#"
    // spawn(flags, stack, ptid, ctid, f): clone a thread that runs f() on
    // stack, then exits. Returns the thread's tid.
    .global spawn
spawn:
    mov     [rsi - 8], r8
    sub     rsi, 16
    mov     r10, rcx
    xor     r8, r8
    mov     eax, 56             // clone
    syscall
    test    rax, rax
    jnz     1f
    call    [rsp + 8]
    xor     edi, edi
    mov     eax, 60             // exit: this thread only
    syscall
1:
    ret

    // spawn3(args, size, f): clone3 a thread that runs f() on the stack
    // args give, then exits. Returns the thread's tid.
    .global spawn3
spawn3:
    mov     r8, rdx             // the child keeps it too
    mov     eax, 435            // clone3
    syscall
    test    rax, rax
    jnz     1f
    and     rsp, -16
    call    r8
    xor     edi, edi
    mov     eax, 60             // exit: this thread only
    syscall
1:
    ret

    // Where a handler `sigaction` sets returns: rt_sigreturn.
    .global restorer
restorer:
    mov     eax, 15
    syscall
"#
);

unsafe extern "C" {
    pub fn spawn(flags: u64, stack: u64, ptid: *mut u32, ctid: *mut u32, f: extern "C" fn())
    -> i64;
    pub fn spawn3(args: *const clone_args, size: u64, f: extern "C" fn()) -> i64;
    fn restorer();
}

/// rt_sigaction: `sig`'s handler (a function's address, or SIG_DFL's 0
/// and SIG_IGN's 1) with `flags`, returning through `restorer`.
pub fn sigaction(sig: u32, handler: u64, flags: u32) -> i64 {
    let act = [handler, (flags | SA_RESTORER) as u64, restorer as *const () as u64, 0];
    syscall4(__NR_rt_sigaction, sig as u64, act.as_ptr() as u64, 0, 8)
}

/// CLOCK_MONOTONIC, in nanoseconds.
pub fn monotonic() -> u64 {
    let mut ts = [0u64; 2];
    syscall3(__NR_clock_gettime, CLOCK_MONOTONIC as u64, ts.as_mut_ptr() as u64, 0);
    ts[0] * 1_000_000_000 + ts[1]
}

pub fn syscall3(nr: u32, a: u64, b: u64, c: u64) -> i64 {
    syscall4(nr, a, b, c, 0)
}

/// The clone flags of a thread, as pthread_create's (without its tid and
/// TLS ones).
pub const THREAD: u32 = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;

/// A thread's stack, 16 KiB.
pub type Stack = [u64; 2048];

/// The stack of a program's other thread, where it has one: a program
/// runs alone in its process, so the cases of a binary share it.
pub static mut STACK: Stack = [0; 2048];

/// Sleeps `ms` milliseconds; nanosleep's result.
pub fn sleep_ms(ms: u64) -> i64 {
    let time = [ms / 1000, ms % 1000 * 1_000_000];
    syscall3(__NR_nanosleep, time.as_ptr() as u64, 0, 0)
}

/// A thread that runs `f` on `stack`, then exits; its tid.
pub fn thread(stack: *mut Stack, f: extern "C" fn()) -> i64 {
    let top = stack as u64 + size_of::<Stack>() as u64;
    unsafe { spawn(THREAD as u64, top, null_mut(), null_mut(), f) }
}

/// fork: the child's pid, or 0 in the child.
pub fn fork() -> i64 {
    syscall3(__NR_clone, SIGCHLD as u64, 0, 0)
}

/// Waits for the child `pid` (-1: any child) to end; its status.
pub fn wait(pid: i64) -> u32 {
    let mut status = 0u32;
    syscall4(__NR_wait4, pid as u64, &raw mut status as u64, 0, 0);
    status
}

/// pipe2: the read end and the write end.
pub fn pipe(flags: u32) -> (u64, u64) {
    let mut fds = [0u32; 2];
    syscall3(__NR_pipe2, fds.as_mut_ptr() as u64, flags as u64, 0);
    (fds[0] as u64, fds[1] as u64)
}

/// A connected pair of Unix sockets of type `ty` (its flags or'ed in).
pub fn socketpair(ty: u32) -> (u64, u64) {
    let mut fds = [0u32; 2];
    syscall4(__NR_socketpair, net::AF_UNIX as u64, ty as u64, 0, fds.as_mut_ptr() as u64);
    (fds[0] as u64, fds[1] as u64)
}

/// epoll_ctl's EPOLL_CTL_ADD of `fd` for `events`, its event's data `data`.
pub fn epoll_add(ep: u64, fd: u64, events: u32, data: u64) -> i64 {
    let mut event = [0u8; 12]; // a packed struct epoll_event
    event[..4].copy_from_slice(&events.to_le_bytes());
    event[4..].copy_from_slice(&data.to_le_bytes());
    syscall4(__NR_epoll_ctl, ep, EPOLL_CTL_ADD as u64, fd, event.as_ptr() as u64)
}

/// A new pseudo-terminal's master, and its terminal's path.
pub fn open_pty() -> (u64, Path) {
    let master = open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64;
    let (mut n, unlock) = (0u32, 0u32);
    syscall3(__NR_ioctl, master, ioctl::TIOCGPTN as u64, &raw mut n as u64);
    syscall3(__NR_ioctl, master, ioctl::TIOCSPTLCK as u64, &raw const unlock as u64);
    (master, path!("/dev/pts/{n}"))
}

/// Reads `fd` into `buf` until its end, an error, or `buf` is full; the
/// length read.
pub fn read_to_end(fd: u64, buf: &mut [u8]) -> usize {
    let mut len = 0;
    loop {
        let n = read(fd, &mut buf[len..]);
        if n <= 0 {
            return len;
        }
        len += n as usize;
    }
}

/// File `path`'s bytes, read to its end or until `buf` is full, if it
/// opens.
pub fn read_file<'a>(path: &CStr, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let len = read_to_end(fd as u64, buf);
    close(fd as u64);
    Some(&buf[..len])
}

/// Call `nr` on `path`, relative to the working directory, with `arg`.
pub fn at(nr: u32, path: &CStr, arg: u64) -> i64 {
    syscall3(nr, AT_FDCWD as u64, path.as_ptr() as u64, arg)
}

/// Call `nr` on two paths, each relative to the working directory.
pub fn two(nr: u32, from: &CStr, to: &CStr) -> i64 {
    let (from, to) = (from.as_ptr() as u64, to.as_ptr() as u64);
    syscall6(nr, AT_FDCWD as u64, from, AT_FDCWD as u64, to, 0, 0)
}

/// rt_sigprocmask(`how`, `set`), the old mask not asked for.
pub fn sigmask(how: u32, set: u64) {
    syscall4(__NR_rt_sigprocmask, how as u64, &raw const set as u64, 0, 8);
}

/// A futex operation; `timeout` points to a timespec, or is 0 for none.
pub fn futex(addr: *const u32, op: u32, val: u32, timeout: u64) -> i64 {
    syscall4(__NR_futex, addr as u64, op as u64, val as u64, timeout)
}

pub fn write(fd: u64, buf: &[u8]) -> i64 {
    syscall3(__NR_write, fd, buf.as_ptr() as u64, buf.len() as u64)
}

pub fn read(fd: u64, buf: &mut [u8]) -> i64 {
    syscall3(__NR_read, fd, buf.as_mut_ptr() as u64, buf.len() as u64)
}

pub fn open(path: &CStr, flags: u32) -> i64 {
    syscall3(__NR_openat, AT_FDCWD as u64, path.as_ptr() as u64, flags as u64)
}

pub fn close(fd: u64) -> i64 {
    syscall3(__NR_close, fd, 0, 0)
}

/// stat, or lstat with AT_SYMLINK_NOFOLLOW.
pub fn stat(path: &CStr, flags: u32) -> Result<stat, i64> {
    let mut st: stat = unsafe { core::mem::zeroed() };
    let ptr = &mut st as *mut stat as u64;
    let ret = syscall4(__NR_newfstatat, AT_FDCWD as u64, path.as_ptr() as u64, ptr, flags as u64);
    if ret < 0 { Err(ret) } else { Ok(st) }
}

pub fn exit(code: u64) -> ! {
    syscall3(__NR_exit, code, 0, 0);
    loop {
        core::hint::spin_loop(); // exit does not return
    }
}

/// A path made by `path!`, NUL-ended.
#[derive(Default)]
pub struct Path {
    bytes: [u8; 32],
    len: usize,
}

impl Path {
    pub fn cstr(&self) -> &CStr {
        CStr::from_bytes_until_nul(&self.bytes).unwrap()
    }
}

impl fmt::Write for Path {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len + s.len();
        self.bytes[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// A path, as `format!` makes a string: `path!("/proc/self/fd/{fd}")`.
#[macro_export]
macro_rules! path {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let mut path = $crate::Path::default();
        let _ = write!(path, $($arg)*);
        path
    }};
}

pub struct Stdout;

impl fmt::Write for Stdout {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        write(1, s.as_bytes());
        Ok(())
    }
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let _ = writeln!($crate::Stdout, $($arg)*);
    }};
}

/// `cases!(a, b)`: a binary of several programs, its cases, each in a
/// module of its own (`a.rs`, whose `pub fn run() -> u64` is its `main`).
/// argv[0]'s last component picks the one run; tests-common's build.rs
/// links the binary under each case's name.
#[macro_export]
macro_rules! cases {
    ($($case:ident),+) => {
        $(mod $case;)+

        fn main() -> u64 {
            let name = $crate::name();
            $(if name == stringify!($case).as_bytes() {
                return $case::run();
            })+
            panic!("no case {:?}", core::str::from_utf8(name))
        }

        $crate::entry!(main);
    };
}

/// argv[0]'s last component: the name the program was run as.
pub fn name() -> &'static [u8] {
    let argv0 = args().next().unwrap().to_bytes();
    argv0.rsplit(|&b| b == b'/').next().unwrap()
}

/// `entry!(main)` makes `fn main() -> u64` the program's entry point; its
/// return value is the exit code.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        /// The initial stack pointer points at argc, then argv.
        #[unsafe(naked)]
        #[unsafe(no_mangle)]
        extern "C" fn _start() -> ! {
            core::arch::naked_asm!("mov rdi, rsp", "call {}", sym start);
        }

        extern "C" fn start(sp: *const u64) -> ! {
            $crate::set_args(sp);
            $crate::exit($main())
        }
    };
}

static mut ARGS: *const u64 = core::ptr::null();

#[doc(hidden)]
pub fn set_args(sp: *const u64) {
    unsafe { ARGS = sp };
}

/// The program's arguments.
pub fn args() -> impl Iterator<Item = &'static CStr> {
    let sp = unsafe { ARGS };
    let argc = unsafe { *sp } as usize;
    (1..=argc).map(move |i| unsafe { CStr::from_ptr(*sp.add(i) as *const _) })
}

/// The value of auxv's entry `key`, which follows argv and envp, each
/// NULL-terminated.
pub fn aux(key: u64) -> Option<u64> {
    let sp = unsafe { ARGS };
    let argc = unsafe { *sp } as usize;
    let mut p = unsafe { sp.add(1 + argc + 1) }; // envp
    while unsafe { *p } != 0 {
        p = unsafe { p.add(1) };
    }
    p = unsafe { p.add(1) };
    loop {
        let entry = unsafe { [*p, *p.add(1)] };
        match entry {
            [0, _] => return None,
            [k, value] if k == key => return Some(value),
            _ => p = unsafe { p.add(2) },
        }
    }
}

// Not in the host's build, which the tests beside the programs link with std.
#[cfg(target_os = "none")]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write as _;
    let _ = writeln!(Stdout, "test program {info}");
    exit(101)
}
