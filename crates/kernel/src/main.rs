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

use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ptrace::PTRACE_TRACEME;

/// The kernel's address for physical address `p`.
const fn phys(p: u64) -> *mut u8 {
    (worldline_abi::DIRECT_MAP + p) as *mut u8
}

const BOOT: *mut u8 = phys(worldline_abi::BOOT);

mod arch;
mod frame;
mod fs;
mod host;
mod mm;
mod net;
mod proc;
mod sys;
mod time;
mod user;
use fs::{fd, file, node, pipe, poll};
use proc::cred::{self, EFFECTIVE, Id, REAL};
use proc::{exec, signal};

use alloc::vec::Vec;
use arch::TrapFrame;

/// Kernel state: the statics, and what is shared behind an `Rc`: a process
/// (by its threads), its space and files (by vfork and CLONE_FILES
/// children). Safe to hand out as `&mut`: one CPU and no
/// preemption, so nothing else runs while a syscall uses it, and callers
/// don't hold it across calls that change what they use. Not a `RefCell`:
/// a page fault while a syscall writes to the program takes the space the
/// syscall may hold (`mincore`), which a `RefCell` would refuse.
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
        if *$crate::host::LOGGING.get() {
            let _ = writeln!($crate::host::Log, $($arg)*);
        }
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
    *host::LOGGING.get() = boot.log;
    time::init(boot.wall_ns);
    frame::init(boot.memory, boot.image_len);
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
    let cmd = argv[0].clone();
    match exec::exec(&cmd, argv, envp, true) {
        Ok((entry, sp)) => arch::enter_user(&TrapFrame::new(entry, sp)),
        Err(e) => {
            log!("{}: errno {e}", core::str::from_utf8(&cmd).unwrap_or("?"));
            host::exit(127) // like a shell's "command not found"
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
            // Open files: fs/file.rs
            __NR_read => file::read(a0, a1, a2),
            __NR_write => file::write(a0, a1, a2),
            __NR_readv => file::readv(a0, a1, a2),
            __NR_writev => file::writev(a0, a1, a2),
            __NR_pread64 => file::pread64(a0, a1, a2, a3),
            __NR_pwrite64 => file::pwrite64(a0, a1, a2, a3),
            __NR_openat => file::openat(a0, a1, a2, a3),
            __NR_lseek => file::lseek(a0, a1, a2),
            __NR_ftruncate => file::ftruncate(a0, a1),
            __NR_getdents64 => file::getdents64(a0, a1, a2),
            // sendfile(out, in, offset, count)
            __NR_sendfile => file::splice(a1, a2, a0, 0, a3),
            __NR_splice | __NR_copy_file_range => file::splice(a0, a1, a2, a3, a4),
            __NR_pipe2 => pipe::pipe2(a0, a1),

            // Files themselves, their names and metadata: fs/node.rs
            __NR_fstat => node::fstat(a0, a1),
            __NR_newfstatat => node::newfstatat(a0, a1, a2, a3),
            __NR_statx => node::statx(a0, a1, a2, a4),
            __NR_statfs | __NR_fstatfs => node::statfs(a1),
            __NR_faccessat | __NR_faccessat2 => node::faccessat(a0, a1, a2),
            __NR_readlinkat => node::readlinkat(a0, a1, a2, a3),
            __NR_mkdirat => node::mkdirat(a0, a1, a2),
            __NR_mknodat => node::mknodat(a0, a1, a2),
            __NR_mknod => node::mknodat(CWD, a0, a1),
            __NR_symlinkat => node::symlinkat(a0, a1, a2),
            __NR_linkat => node::linkat(a0, a1, a2, a3, a4),
            __NR_unlinkat => node::unlinkat(a0, a1, a2),
            __NR_renameat => node::renameat2(a0, a1, a2, a3, 0),
            __NR_renameat2 => node::renameat2(a0, a1, a2, a3, a4),
            __NR_fchmod => node::fchmod(a0, a1),
            __NR_fchmodat => node::fchmodat(a0, a1, a2, 0),
            __NR_fchmodat2 => node::fchmodat(a0, a1, a2, a3),
            __NR_fchown => node::fchown(a0, a1, a2),
            __NR_fchownat => node::fchownat(a0, a1, a2, a3, a4),
            __NR_utimensat => node::utimensat(a0, a1, a2, a3),

            // File descriptors: fs/fd.rs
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

            // Waiting on files: fs/poll.rs
            __NR_ppoll => signal::with_sigmask(a3, poll::poll(a0, a1, time::timeout(a2))),
            __NR_pselect6 => {
                // Its sigmask argument is a struct: the sigset's address, then size.
                let set = if a5 == 0 { 0 } else { user::read_struct::<u64>(a5) };
                signal::with_sigmask(set, poll::select(a0, [a1, a2, a3], time::timeout(a4)))
            }
            __NR_epoll_create1 => poll::epoll_create1(a0),
            __NR_epoll_ctl => poll::epoll_ctl(a0, a1, a2, a3),
            __NR_epoll_pwait => signal::with_sigmask(a4, poll::epoll_pwait(a0, a1, a2, a3)),
            __NR_eventfd2 => poll::eventfd2(a0, a1),

            // Memory: mm.rs
            __NR_brk => mm::brk(a0),
            __NR_mmap => mm::mmap(a0, a1, a2, a3, a4, a5),
            __NR_munmap => mm::munmap(a0, a1),
            __NR_mremap => mm::mremap(a0, a1, a2, a3),
            __NR_mprotect => mm::mprotect(a0, a1, a2),
            __NR_madvise => mm::madvise(a0, a1, a2),
            __NR_mincore => mm::mincore(a0, a1, a2),

            // Time and randomness: time.rs; sleeping, proc.rs
            __NR_clock_gettime => time::clock_gettime(a0, a1),
            __NR_nanosleep => proc::clock_nanosleep(CLOCK_MONOTONIC as u64, 0, a0),
            __NR_clock_nanosleep => proc::clock_nanosleep(a0, a1, a2),
            __NR_gettimeofday => time::gettimeofday(a0),
            __NR_clock_getres => time::clock_getres(a1),
            __NR_getrandom => time::getrandom(a0, a1),

            // Processes and threads: proc.rs, proc/exec.rs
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
            __NR_waitid => proc::waitid(a0, a1, a2, a3),
            __NR_exit => proc::exit(a0),
            __NR_exit_group => proc::exit_group(a0),

            // User and group ids: proc/cred.rs
            __NR_getuid => cred::getid(Id::User, REAL),
            __NR_geteuid => cred::getid(Id::User, EFFECTIVE),
            __NR_getgid => cred::getid(Id::Group, REAL),
            __NR_getegid => cred::getid(Id::Group, EFFECTIVE),
            __NR_getresuid => cred::getresid(Id::User, [a0, a1, a2]),
            __NR_getresgid => cred::getresid(Id::Group, [a0, a1, a2]),
            __NR_setuid => cred::setid(Id::User, a0),
            __NR_setgid => cred::setid(Id::Group, a0),
            __NR_setresuid => cred::setresid(Id::User, [a0, a1, a2]),
            __NR_setresgid => cred::setresid(Id::Group, [a0, a1, a2]),
            __NR_getgroups => cred::getgroups(a0, a1),
            __NR_setgroups => cred::setgroups(a0, a1),

            // Signals and timers: proc/signal.rs
            __NR_setitimer => signal::setitimer(a0, a1, a2),
            __NR_alarm => signal::alarm(a0),
            __NR_pause => signal::rt_sigsuspend(None),
            __NR_rt_sigtimedwait => signal::sigtimedwait(a0, a1, a2),
            __NR_sigaltstack => signal::sigaltstack(a0, a1),
            __NR_tgkill => signal::tkill(a1, a2),
            __NR_tkill => signal::tkill(a0, a1),
            __NR_kill => signal::kill(a0, a1),
            __NR_rt_sigaction => signal::rt_sigaction(a0, a1, a2),
            __NR_rt_sigprocmask => signal::rt_sigprocmask(a0, a1, a2),
            __NR_rt_sigsuspend => signal::rt_sigsuspend(Some(user::read_struct::<u64>(a0))),
            __NR_rt_sigreturn => signal::rt_sigreturn(frame),

            // Sockets: net.rs
            __NR_socket => net::socket(a0, a1, a2),
            __NR_socketpair => net::socketpair(a0, a1, a3),
            __NR_connect => net::connect(a0, a1, a2),
            __NR_bind => net::bind(a0, a1, a2),
            __NR_listen => net::listen(a0),
            __NR_accept => net::accept4(a0, a1, a2, 0),
            __NR_accept4 => net::accept4(a0, a1, a2, a3),
            __NR_sendto => net::sendto(a0, a1, a2, a3, a4, a5),
            __NR_recvfrom => net::recvfrom(a0, a1, a2, a3, a4, a5),
            __NR_sendmsg => net::msg::sendmsg(a0, a1, a2),
            __NR_sendmmsg => net::msg::sendmmsg(a0, a1, a2, a3),
            __NR_recvmsg => net::msg::recvmsg(a0, a1, a2),
            __NR_shutdown => net::shutdown(a0, a1),
            __NR_getsockname => net::getsockname(a0, a1, a2),
            __NR_getpeername => net::getpeername(a0, a1, a2),
            __NR_setsockopt => net::setsockopt(a0, a1, a2, a3, a4),
            __NR_getsockopt => net::getsockopt(a0, a1, a2, a3, a4),

            // Fixed answers: sys.rs
            __NR_prctl => sys::prctl(a0, a1),
            __NR_capget => sys::capget(a1),
            __NR_uname => sys::uname(a0),
            __NR_prlimit64 => sys::prlimit64(a1, a3),
            __NR_sched_getaffinity => sys::sched_getaffinity(a1, a2),
            __NR_sysinfo => sys::sysinfo(a0),
            __NR_getcpu => sys::getcpu(a0, a1),
            __NR_getrusage => sys::getrusage(a1),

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
            __NR_flock | __NR_fsync | __NR_fdatasync | __NR_msync | __NR_fadvise64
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
            // Every thread runs under SCHED_NORMAL, at its only priority, 0,
            // and setting them changes nothing (ZeroMQ's threads read them
            // and set them back, through pthread_{get,set}schedparam).
            __NR_sched_getscheduler => Ok(SCHED_NORMAL as u64),
            __NR_sched_setscheduler => Ok(0),
            __NR_sched_getparam => {
                user::write_struct(a1, &0i32);
                Ok(0)
            }
            __NR_rseq | __NR_set_robust_list => Err(ENOSYS), // glibc copes

            // x86-64's older calls, as the ones that replaced them.
            __NR_open => file::openat(CWD, a0, a1, a2),
            __NR_creat => file::openat(CWD, a0, (O_CREAT | O_WRONLY | O_TRUNC) as u64, a1),
            __NR_stat => node::newfstatat(CWD, a0, a1, 0),
            __NR_lstat => node::newfstatat(CWD, a0, a1, AT_SYMLINK_NOFOLLOW as u64),
            __NR_readlink => node::readlinkat(CWD, a0, a1, a2),
            __NR_access => node::faccessat(CWD, a0, a1),
            __NR_mkdir => node::mkdirat(CWD, a0, a1),
            __NR_symlink => node::symlinkat(a0, CWD, a1),
            __NR_unlink => node::unlinkat(CWD, a0, 0),
            __NR_rmdir => node::unlinkat(CWD, a0, AT_REMOVEDIR as u64),
            __NR_rename => node::renameat2(CWD, a0, CWD, a1, 0),
            __NR_link => node::linkat(CWD, a0, CWD, a1, 0),
            __NR_chmod => node::fchmodat(CWD, a0, a1, 0),
            __NR_chown => node::fchownat(CWD, a0, a1, a2, 0),
            __NR_lchown => node::fchownat(CWD, a0, a1, a2, AT_SYMLINK_NOFOLLOW as u64),
            __NR_dup2 => fd::dup2(a0, a1),
            __NR_getrlimit => sys::prlimit64(a0, a1),
            __NR_epoll_create => poll::epoll_create1(0),
            __NR_epoll_wait => poll::epoll_pwait(a0, a1, a2, a3),
            __NR_eventfd => poll::eventfd2(a0, 0),
            __NR_pipe => pipe::pipe2(a0, 0),
            __NR_fork => proc::clone(frame, SIGCHLD as u64, 0, 0, 0, 0),
            __NR_vfork => proc::clone(frame, (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64, 0, 0, 0, 0),
            __NR_poll => poll::poll(a0, a1, poll::from_ms(a2)),
            __NR_select => poll::select(a0, [a1, a2, a3], (a4 != 0).then(|| time::timeval(a4))),
            __NR_time => time::time(a0),
            __NR_arch_prctl => arch::arch_prctl(proc::fpu(), a0, a1),
            nr => {
                // Programs often try one and fall back.
                host::missing(format_args!("syscall {nr}"));
                Err(ENOSYS)
            }
        },
    };
    end_syscall(frame, ret);
}

/// The syscall `frame` describes returns `ret` (or blocks), and the next
/// thread to run is in `frame`.
pub fn end_syscall(frame: &mut TrapFrame, ret: Result<u64>) {
    match ret {
        Err(BLOCK) => proc::block(frame),
        _ => {
            proc::syscall_done();
            frame.set_result(ret);
        }
    }
    proc::reschedule(frame);
    signal::deliver(frame); // a handler first, if a signal waits
}

/// Not an errno: the syscall must wait (see proc.rs).
pub const BLOCK: u32 = u32::MAX;

/// What a call that would block does: fail, or wait.
pub fn would_block(nonblock: bool) -> u32 {
    if nonblock { EAGAIN } else { BLOCK }
}
