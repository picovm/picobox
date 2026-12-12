//! A tiny guest "OS": runs Linux programs from the file system image in
//! user mode (static or dynamically linked; processes and threads), and
//! implements their syscalls. The CPU's own code (entry, traps, entering
//! user mode, page tables) is in arch/; the VMM enters
//! `_start` there. The VMM's boot information (see worldline-abi) gives the
//! command and its environment.

#![no_std]
#![no_main]
#![allow(non_upper_case_globals)] // linux-raw-sys names, e.g. __NR_read

extern crate alloc;

use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::slice;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ptrace::PTRACE_TRACEME;
use worldline_abi::{ANSWER_HEAD, EXIT, IO_BUF_SIZE, LOG, READ, REQUEST_HEAD, WRITE};

/// The kernel's address for physical address `p`.
const fn phys(p: u64) -> *mut u8 {
    (worldline_abi::DIRECT_MAP + p) as *mut u8
}

const BOOT: *mut u8 = phys(worldline_abi::BOOT);

mod arch;
mod fs;
mod mm;
mod net;
mod proc;
mod sys;
mod time;
use fs::{fd, file, poll};
use mm::frame;
use proc::{exec, signal};

use alloc::vec::Vec;
use arch::TrapFrame;

/// Kernel state. Safe to hand out as `&mut`: one CPU and no preemption, so
/// nothing else runs while a syscall uses it (callers don't hold it across
/// calls that may use it again).
pub struct Global<T>(core::cell::UnsafeCell<T>);

unsafe impl<T> Sync for Global<T> {}

impl<T> Global<T> {
    pub const fn new(value: T) -> Self {
        Global(core::cell::UnsafeCell::new(value))
    }

    #[allow(clippy::mut_from_ref)]
    pub fn get(&self) -> &mut T {
        unsafe { &mut *self.0.get() }
    }
}

/// A syscall's result: a value or an errno.
pub type Result<T> = core::result::Result<T, u32>;

/// Kernel messages, which are not program output.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let _ = writeln!($crate::Log, $($arg)*);
    }};
}

/// The boot information's fixed part, as the VMM wrote it.
fn boot() -> worldline_abi::Boot {
    unsafe { BOOT.cast::<worldline_abi::Boot>().read_unaligned() }
}

#[unsafe(no_mangle)]
extern "C" fn kmain() -> ! {
    arch::init();
    let boot = boot();
    time::init(boot.wall_ns);
    frame::init(boot.memory);
    fs::init();
    proc::init(fd::init(boot.stdin));

    // The boot strings: argc arguments, envc environment entries, the cwd.
    let (argc, envc) = (boot.argc as usize, boot.envc as usize);
    assert!(argc >= 1, "no boot command");
    let mut next = BOOT.wrapping_add(size_of::<worldline_abi::Boot>());
    let mut argv: Vec<Vec<u8>> = (0..=argc + envc)
        .map(|_| {
            let s = unsafe { core::ffi::CStr::from_ptr(next.cast()) }.to_bytes();
            next = next.wrapping_add(s.len() + 1);
            s.to_vec()
        })
        .collect();
    fd::set_cwd(&argv.pop().unwrap());
    let envp = argv.split_off(argc);
    // As docker writes them: localhost resolves (loopback is ours), and
    // names go to docker's fallback resolvers, Google's, which are public,
    // so the VMM's policy needs no exception for them.
    let hosts = b"127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n";
    fs::replace_file(b"/etc", b"hosts", hosts);
    let resolv = b"nameserver 8.8.8.8\nnameserver 8.8.4.4\n";
    fs::replace_file(b"/etc", b"resolv.conf", resolv);
    let cmd = argv[0].clone();
    match exec::exec(&cmd, argv, envp, true) {
        Ok((entry, sp)) => arch::enter_user(&TrapFrame::new(entry, sp)),
        Err(e) => {
            log!("{}: errno {e}", core::str::from_utf8(&cmd).unwrap_or("?"));
            sys_exit(127) // like a shell's "command not found"
        }
    }
}

/// Called by the arch code for every syscall.
#[unsafe(no_mangle)]
extern "C" fn handle_syscall(frame: &mut TrapFrame) {
    let nr = frame.rax as u32;
    let [a0, a1, a2, a3, a4, a5] = frame.args();
    const CWD: u64 = AT_FDCWD as u64;
    // A thread woken from a wait finishes the syscall it blocked in.
    let ret = match proc::woken() {
        Some(ret) => ret,
        None => match nr {
            __NR_read => file::read(a0, a1, a2),
            __NR_write => file::write(a0, a1, a2),
            __NR_readv => file::readv(a0, a1, a2),
            __NR_writev => file::writev(a0, a1, a2),
            __NR_pread64 => file::pread64(a0, a1, a2, a3),
            __NR_pwrite64 => file::pwrite64(a0, a1, a2, a3),
            __NR_socketpair => file::socketpair(a0, a1, a3),
            __NR_statfs | __NR_fstatfs => file::statfs(a1),
            __NR_openat => file::openat(a0, a1, a2, a3),
            __NR_lseek => file::lseek(a0, a1, a2),
            __NR_ftruncate => file::ftruncate(a0, a1),
            __NR_utimensat => file::utimensat(a0, a1, a2, a3),
            __NR_fstat => file::fstat(a0, a1),
            __NR_newfstatat => file::newfstatat(a0, a1, a2, a3),
            __NR_getdents64 => file::getdents64(a0, a1, a2),
            __NR_readlinkat => file::readlinkat(a0, a1, a2, a3),
            __NR_faccessat | __NR_faccessat2 => file::faccessat(a0, a1, a2),
            __NR_mkdirat => file::mkdirat(a0, a1, a2),
            __NR_mknodat => file::mknodat(a0, a1, a2),
            __NR_mknod => file::mknodat(CWD, a0, a1),
            __NR_symlinkat => file::symlinkat(a0, a1, a2),
            __NR_unlinkat => file::unlinkat(a0, a1, a2),
            __NR_linkat => file::linkat(a0, a1, a2, a3, a4),
            __NR_renameat => file::renameat2(a0, a1, a2, a3, 0),
            __NR_renameat2 => file::renameat2(a0, a1, a2, a3, a4),
            __NR_fchmodat => file::fchmodat(a0, a1, a2, 0),
            __NR_fchmodat2 => file::fchmodat(a0, a1, a2, a3),
            __NR_statx => file::statx(a0, a1, a2, a4),
            __NR_fchmod => file::fchmod(a0, a1),
            __NR_fchownat => file::fchownat(a0, a1, a2, a3, a4),
            __NR_fchown => file::fchown(a0, a1, a2),
            // sendfile(out, in, offset, count)
            __NR_sendfile => file::splice(a1, a2, a0, 0, a3),
            __NR_splice | __NR_copy_file_range => file::splice(a0, a1, a2, a3, a4),
            __NR_pipe2 => file::pipe2(a0, a1),

            __NR_close => fd::close(a0),
            __NR_umask => fd::umask(a0),
            __NR_chdir => fd::chdir(a0),
            __NR_chroot => fd::chroot(a0),
            __NR_fchdir => fd::fchdir(a0),
            __NR_close_range => fd::close_range(a0, a1, a2),
            __NR_getcwd => fd::getcwd(a0, a1),
            __NR_ioctl => fd::ioctl(a0, a1, a2),
            __NR_fcntl => fd::fcntl(a0, a1, a2),
            __NR_dup => fd::dup(a0),
            __NR_dup3 => fd::dup3(a0, a1, a2),

            __NR_ppoll => signal::masked(a3, poll::poll(a0, a1, time::timeout(a2))),
            __NR_pselect6 => {
                // Its sigmask argument is a struct: the sigset's address, then size.
                let set = if a5 == 0 { 0 } else { user_u64(a5) };
                signal::masked(set, poll::select(a0, [a1, a2, a3], time::timeout(a4)))
            }
            __NR_epoll_create1 => poll::epoll_create1(a0),
            __NR_epoll_ctl => poll::epoll_ctl(a0, a1, a2, a3),
            __NR_epoll_pwait => signal::masked(a4, poll::epoll_pwait(a0, a1, a2, a3)),
            __NR_eventfd2 => poll::eventfd2(a0, a1),

            __NR_brk => mm::brk(a0),
            __NR_mmap => mm::mmap(a0, a1, a2, a3, a4, a5),
            __NR_munmap => mm::munmap(a0, a1),
            __NR_mremap => mm::mremap(a0, a1, a2, a3),
            __NR_mprotect => mm::mprotect(a0, a1, a2),
            __NR_madvise => mm::madvise(a0, a1, a2),
            __NR_mincore => mm::mincore(a0, a1, a2),

            __NR_clock_gettime => time::clock_gettime(a0, a1),
            __NR_nanosleep => proc::clock_nanosleep(CLOCK_MONOTONIC as u64, 0, a0),
            __NR_clock_nanosleep => proc::clock_nanosleep(a0, a1, a2),
            __NR_gettimeofday => time::gettimeofday(a0),

            __NR_futex => proc::futex(a0, a1, a2, a3),
            __NR_sched_yield => proc::sched_yield(),
            __NR_getpgrp => proc::getpgid(0),
            __NR_getpgid => proc::getpgid(a0),
            // One session is kept (see setsid): its group stands in.
            __NR_getsid => proc::getpgid(a0),
            __NR_setpgid => proc::setpgid(a0, a1),
            __NR_set_tid_address => proc::set_tid_address(a0),
            __NR_getpid => proc::getpid(),
            __NR_gettid => proc::gettid(),
            __NR_getppid => proc::getppid(),
            __NR_setsid => proc::setsid(),
            __NR_clone => proc::clone(frame, a0, a1, a2, a3, a4),
            __NR_execve => proc::execve(frame, a0, a1, a2),
            __NR_wait4 => proc::wait4(a0, a1, a2),
            __NR_exit => proc::exit(a0),
            __NR_exit_group => proc::exit_group(a0),

            __NR_getuid => proc::getid(false, 0),
            __NR_geteuid => proc::getid(false, 1),
            __NR_getgid => proc::getid(true, 0),
            __NR_getegid => proc::getid(true, 1),
            __NR_getresuid => proc::getresid([a0, a1, a2], false),
            __NR_getresgid => proc::getresid([a0, a1, a2], true),
            __NR_setuid => proc::setid(a0, false),
            __NR_setgid => proc::setid(a0, true),
            __NR_setreuid => proc::setreid(a0, a1, false),
            __NR_setregid => proc::setreid(a0, a1, true),
            __NR_setresuid => proc::setresid([a0, a1, a2], false),
            __NR_setresgid => proc::setresid([a0, a1, a2], true),
            __NR_getgroups => proc::getgroups(a0, a1),
            __NR_setgroups => proc::setgroups(a0, a1),

            __NR_setitimer => signal::setitimer(a0, a1, a2),
            __NR_getitimer => signal::setitimer(a0, 0, a1),
            __NR_alarm => signal::alarm(a0),
            __NR_pause => signal::rt_sigsuspend(None),
            __NR_rt_sigtimedwait => signal::sigtimedwait(a0, a1, a2),
            __NR_sigaltstack => signal::sigaltstack(a0, a1),
            __NR_tgkill => signal::tkill(a1, a2),
            __NR_tkill => signal::tkill(a0, a1),
            __NR_kill => signal::kill(a0, a1),
            __NR_rt_sigaction => signal::rt_sigaction(a0, a1, a2),
            __NR_rt_sigprocmask => signal::rt_sigprocmask(a0, a1, a2),
            __NR_rt_sigsuspend => signal::rt_sigsuspend(Some(user_u64(a0))),
            __NR_rt_sigreturn => signal::rt_sigreturn(frame),

            __NR_socket => net::socket(a0, a1),
            __NR_connect => net::connect(a0, a1, a2),
            __NR_bind => net::bind(a0, a1, a2),
            __NR_listen => net::listen(a0),
            __NR_accept => net::accept4(a0, a1, a2, 0),
            __NR_accept4 => net::accept4(a0, a1, a2, a3),
            __NR_sendto => net::sendto(a0, a1, a2, a3, a4, a5),
            __NR_recvfrom => net::recvfrom(a0, a1, a2, a3, a4, a5),
            __NR_sendmsg => net::sendmsg(a0, a1, a2),
            __NR_sendmmsg => net::sendmmsg(a0, a1, a2, a3),
            __NR_recvmsg => net::recvmsg(a0, a1, a2),
            __NR_shutdown => net::shutdown(a0, a1),
            __NR_getsockname => net::getsockname(a0, a1, a2),
            __NR_getpeername => net::getpeername(a0, a1, a2),
            __NR_setsockopt => net::setsockopt(a0, a1, a2, a3, a4),
            __NR_getsockopt => net::getsockopt(a0, a1, a2, a3, a4),

            __NR_prctl => sys::prctl(a0, a1),
            __NR_capget => sys::capget(a1),
            __NR_uname => sys::uname(a0),
            __NR_getrandom => sys::getrandom(a0, a1),
            __NR_prlimit64 => sys::prlimit64(a1, a3),
            __NR_sched_getaffinity => sys::sched_getaffinity(a1, a2),
            __NR_sysinfo => sys::sysinfo(a0),
            __NR_getcpu => sys::getcpu(a0, a1),
            __NR_getrusage => sys::getrusage(a1),
            __NR_clock_getres => sys::clock_getres(a1),

            // Optional for a file system; callers fall back (Go's linker
            // ftruncates instead).
            __NR_fallocate => Err(EOPNOTSUPP),
            // No extended attributes, as on a file system without them.
            __NR_getxattr | __NR_lgetxattr | __NR_fgetxattr | __NR_listxattr | __NR_llistxattr
            | __NR_flistxattr | __NR_setxattr | __NR_lsetxattr | __NR_fsetxattr
            | __NR_removexattr | __NR_lremovexattr | __NR_fremovexattr => Err(EOPNOTSUPP),
            // flock is always granted (one environment, few contenders),
            // there is nothing to persist, advice is only advice, and root
            // has every capability already.
            __NR_flock | __NR_fsync | __NR_fdatasync | __NR_sync_file_range | __NR_fadvise64
            | __NR_capset => Ok(0),
            // PTRACE_TRACEME succeeds, as there is no tracer: anti-debugging
            // checks read its failure as a debugger. Tracing another process
            // isn't supported.
            __NR_ptrace if a0 == PTRACE_TRACEME as u64 => Ok(0),
            __NR_ptrace => Err(EPERM),
            // Every process has nice 0, which getpriority gives as 20 - nice,
            // and setting it changes nothing (CPU time isn't counted).
            __NR_getpriority => Ok(20),
            __NR_setpriority => Ok(0),
            __NR_rseq | __NR_set_robust_list => Err(ENOSYS), // glibc copes

            // x86-64's older calls, as the ones that replaced them.
            __NR_open => file::openat(CWD, a0, a1, a2),
            __NR_creat => file::openat(CWD, a0, (O_CREAT | O_WRONLY | O_TRUNC) as u64, a1),
            __NR_stat => file::newfstatat(CWD, a0, a1, 0),
            __NR_lstat => file::newfstatat(CWD, a0, a1, AT_SYMLINK_NOFOLLOW as u64),
            __NR_readlink => file::readlinkat(CWD, a0, a1, a2),
            __NR_access => file::faccessat(CWD, a0, a1),
            __NR_mkdir => file::mkdirat(CWD, a0, a1),
            __NR_symlink => file::symlinkat(a0, CWD, a1),
            __NR_unlink => file::unlinkat(CWD, a0, 0),
            __NR_rmdir => file::unlinkat(CWD, a0, AT_REMOVEDIR as u64),
            __NR_rename => file::renameat2(CWD, a0, CWD, a1, 0),
            __NR_link => file::linkat(CWD, a0, CWD, a1, 0),
            __NR_chmod => file::fchmodat(CWD, a0, a1, 0),
            __NR_chown => file::fchownat(CWD, a0, a1, a2, 0),
            __NR_lchown => file::fchownat(CWD, a0, a1, a2, AT_SYMLINK_NOFOLLOW as u64),
            __NR_dup2 => fd::dup2(a0, a1),
            __NR_getrlimit => sys::prlimit64(a0, a1),
            __NR_epoll_create => poll::epoll_create1(0),
            __NR_epoll_wait => poll::epoll_pwait(a0, a1, a2, a3),
            __NR_eventfd => poll::eventfd2(a0, 0),
            __NR_pipe => file::pipe2(a0, 0),
            __NR_fork => proc::clone(frame, SIGCHLD as u64, 0, 0, 0, 0),
            __NR_vfork => proc::clone(frame, (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64, 0, 0, 0, 0),
            __NR_poll => poll::poll(a0, a1, poll::from_ms(a2)),
            __NR_select => poll::select(a0, [a1, a2, a3], (a4 != 0).then(|| time::timeval(a4))),
            __NR_time => time::time(a0),
            __NR_arch_prctl => arch::arch_prctl(a0, a1),
            nr => {
                // Once each: programs often try one and fall back.
                static LOGGED: Global<[bool; 512]> = Global::new([false; 512]);
                if !core::mem::replace(&mut LOGGED.get()[nr as usize % 512], true) {
                    log!("unimplemented syscall {nr}");
                }
                Err(ENOSYS)
            }
        },
    };
    match ret {
        Err(BLOCK) => proc::block(frame),
        _ => {
            proc::clear_timeout();
            frame.rax = ret.unwrap_or_else(|e| -(e as i64) as u64);
        }
    }
    proc::reschedule(frame);
    signal::deliver(frame); // a handler first, if a signal waits
}

/// Not an errno: the syscall must wait (see proc.rs).
pub const BLOCK: u32 = u32::MAX;

/// exit(code): like Linux, only the low 8 bits of the code count.
fn sys_exit(code: u64) -> ! {
    let _ = call(EXIT, (code & 0xff) as u32, &[]);
    unreachable_vm_stopped()
}

/// The program's memory, at an address it passed us. Pointers are not
/// checked: a bad one faults in the kernel, which panics (an empty range may
/// come with a NULL pointer).
fn user_bytes(addr: u64, len: usize) -> &'static [u8] {
    user_bytes_mut(addr, len)
}

fn user_bytes_mut(addr: u64, len: usize) -> &'static mut [u8] {
    if len == 0 { &mut [] } else { unsafe { slice::from_raw_parts_mut(addr as *mut u8, len) } }
}

/// Write `values` at `addr`, unless it is NULL.
pub fn write_u64s(addr: u64, values: &[u64]) {
    if addr != 0 {
        let out = user_bytes_mut(addr, values.len() * 8);
        for (chunk, v) in out.chunks_mut(8).zip(values) {
            chunk.copy_from_slice(&v.to_le_bytes());
        }
    }
}

/// Copy `value`, a C struct, to the program's memory at `addr`; the
/// syscall's 0.
fn write_struct<T>(addr: u64, value: &T) -> Result<u64> {
    let bytes = unsafe { slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>()) };
    user_bytes_mut(addr, bytes.len()).copy_from_slice(bytes);
    Ok(0)
}

/// A u64 from the program's memory at `addr`.
fn user_u64(addr: u64) -> u64 {
    u64::from_le_bytes(user_bytes(addr, 8).try_into().unwrap())
}

/// A NUL-terminated path from the program.
fn user_cstr(addr: u64) -> Result<&'static [u8]> {
    user_str(addr, PATH_MAX as usize, ENAMETOOLONG)
}

/// A NUL-terminated string from the program, `too_long` past `max` bytes.
/// Reads only up to the NUL, since the bytes after it may not be mapped.
fn user_str(addr: u64, max: usize, too_long: u32) -> Result<&'static [u8]> {
    if addr == 0 {
        return Err(EFAULT); // Rust's std probes with NULL
    }
    let len = (0..max).find(|&i| unsafe { *(addr as *const u8).add(i) } == 0).ok_or(too_long)?;
    Ok(user_bytes(addr, len))
}

/// A request to the VMM (see worldline-abi): one VM exit. The result, and
/// the answer's data, in IO_BUF until the next request.
fn call(op: u32, handle: u32, data: &[&[u8]]) -> (Result<usize>, &'static [u8]) {
    let buf = unsafe { slice::from_raw_parts_mut(phys(worldline_abi::IO_BUF), IO_BUF_SIZE) };
    buf[..4].copy_from_slice(&op.to_le_bytes());
    buf[4..8].copy_from_slice(&handle.to_le_bytes());
    let mut len = REQUEST_HEAD;
    for d in data {
        buf[len..len + d.len()].copy_from_slice(d);
        len += d.len();
    }
    unsafe { phys(worldline_abi::CALL).cast::<u64>().write_volatile(len as u64) };
    let result = i64::from_le_bytes(buf[..8].try_into().unwrap());
    time::sync(u64::from_le_bytes(buf[8..16].try_into().unwrap()));
    let result = match result {
        ..0 => Err(-result as u32),
        n => Ok(n as usize),
    };
    (result, &buf[ANSWER_HEAD..])
}

/// Output to `stream` (STDOUT, STDERR, or LOG), a VM exit per IO_BUF full.
fn out(stream: u32, bytes: &[u8]) {
    for chunk in bytes.chunks(IO_BUF_SIZE - REQUEST_HEAD) {
        let _ = call(WRITE, stream, &[chunk]); // nothing to answer
    }
}

/// Read stdin into `buf`, waiting for it: 0 at its end. The whole VM waits,
/// so nothing else runs meanwhile, and the run doesn't depend on timing.
fn stdin_read(buf: &mut [u8]) -> usize {
    // The program waits for input (a live environment, for its next
    // command): a time to give memory back, at no cost to running.
    frame::give_back();
    let max = buf.len().min(IO_BUF_SIZE - ANSWER_HEAD);
    let (n, data) = call(READ, 0, &[&(max as u32).to_le_bytes()]);
    let n = n.unwrap_or(0).min(max);
    buf[..n].copy_from_slice(&data[..n]);
    n
}

/// After EXIT the VMM stops the VM; this never runs.
fn unreachable_vm_stopped() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Something a program asked for that isn't there (a path under /proc or
/// /sys, control messages), logged the first time only, as unimplemented
/// syscalls are: a run's log says what to add next.
pub fn missing(what: alloc::string::String) {
    static SEEN: Global<alloc::collections::BTreeSet<alloc::string::String>> =
        Global::new(alloc::collections::BTreeSet::new());
    if !SEEN.get().contains(&what) {
        log!("missing {what}");
        SEEN.get().insert(what);
    }
}

pub struct Log;

impl Write for Log {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        out(LOG, s.as_bytes());
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    log!("kernel {info}");
    let _ = call(EXIT, worldline_abi::EXIT_PANIC, &[]);
    unreachable_vm_stopped()
}
