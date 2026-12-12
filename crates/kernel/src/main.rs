//! A tiny guest "OS": runs Linux programs from the file system image in
//! user mode (static or dynamically linked; processes and threads), and
//! implements their syscalls. The CPU's own code is in arch.rs (its setup;
//! entry, traps, entering user mode; the VMM enters `_start` there), and
//! paging.rs. The VMM's boot information (see kernook-abi) gives the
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
    (kernook_abi::DIRECT_MAP + p) as *mut u8
}

const BOOT: *mut u8 = phys(kernook_abi::BOOT);

mod arch;
mod exec;
mod fd;
mod file;
mod frame;
mod fs;
mod mm;
mod outbound;
mod paging;
mod pipe;
mod poll;
mod proc;
mod pseudo;
mod sched;
mod signal;
mod socket;
mod time;
mod vmm;

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use arch::TrapFrame;

/// Kernel state: the statics, and what is shared behind an `Rc`: a process
/// (by its threads), its space (by vfork children). Safe to hand out as
/// `&mut`: one CPU and no preemption, so nothing else runs while a syscall
/// uses it, and callers don't hold it across calls that change what they
/// use. Not a `RefCell`:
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

/// Copy the first bytes of `buf` into all of `out` (a pipe's read,
/// stdin's), a slice at a time: byte by byte, the cost hung on what the
/// compiler inlined (tar | gzip took 6% more instructions).
pub fn copy_front(buf: &VecDeque<u8>, out: &mut [u8]) {
    let (front, back) = buf.as_slices();
    let k = front.len().min(out.len());
    out[..k].copy_from_slice(&front[..k]);
    let rest = out.len() - k;
    out[k..].copy_from_slice(&back[..rest]);
}

/// A syscall's result: a value or an errno.
pub type Result<T> = core::result::Result<T, u32>;

/// Kernel messages, which are not program output.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        if *$crate::vmm::LOG_LEVEL.get() != kernook_abi::Log::Off {
            let _ = writeln!($crate::vmm::Log, $($arg)*);
        }
    }};
}

/// `vmm::missing`, formatting its line.
#[macro_export]
macro_rules! missing {
    ($($what:tt)*) => {
        $crate::vmm::missing(format_args!($($what)*))
    };
}

/// What a call that isn't supported fails with, `errno`, once its
/// `vmm::missing` line is logged.
#[macro_export]
macro_rules! unsupported {
    ($errno:expr, $($what:tt)*) => {{
        $crate::missing!($($what)*);
        $errno
    }};
}

#[unsafe(no_mangle)]
extern "C" fn kmain() -> ! {
    arch::init();
    // The boot information's fixed part, as the VMM wrote it.
    let boot = unsafe { BOOT.cast::<kernook_abi::Boot>().read_unaligned() };
    *vmm::LOG_LEVEL.get() = boot.log;
    time::init(boot.boot_time_ns);
    let index = unsafe { kernook_image::index::Index::at(phys(boot.memory + boot.index)) };
    frame::init(boot.memory, boot.index + index.span() as u64);
    fs::init(index);
    // pid 1 first: /dev's and /proc's lookups may follow an absolute
    // symlink (some images' /dev/shm), which starts at its root.
    proc::init(fd::init());
    pseudo::init_dev();
    pseudo::init_proc();

    // The boot strings: argc arguments, envc environment entries, the cwd.
    let (argc, envc) = (boot.argc as usize, boot.envc as usize);
    let mut next = BOOT.wrapping_add(size_of::<kernook_abi::Boot>());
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
            vmm::exit(127) // like a shell's "command not found"
        }
    }
}

/// Called by arch.rs's `syscall_entry` for every syscall.
#[unsafe(no_mangle)]
extern "C" fn handle_syscall(frame: &mut TrapFrame) {
    proc::new_try();
    let ret = syscall(frame);
    if *vmm::LOG_LEVEL.get() == kernook_abi::Log::Trace {
        trace(frame, ret);
    }
    match ret {
        Err(BLOCK) => sched::block(frame),
        _ => {
            sched::syscall_done();
            frame.set_result(ret);
        }
    }
    sched::reschedule(frame);
    signal::deliver(frame); // a handler first, if a signal waits
}

/// A syscall's line in the log, with `--log=trace`: virtual time (ns), the
/// thread, the number, the first three arguments, and the result (an errno
/// negative; "wait" if it must wait, as each retry is a line of its own,
/// but for a futex wait's end, which has none),
/// and in debug builds the heap allocations since the previous line (the
/// syscall's, and those of the page faults before it) and the frames taken
/// so far (`frame::TAKEN`). Read from the frame
/// after the syscall, not saved before it (with the trace off, fork's
/// guest instructions +2.7% saved, +2.4% this way): so execve's and
/// rt_sigreturn's line shows the frame they loaded.
#[cold]
fn trace(frame: &TrapFrame, ret: Result<u64>) {
    let allocs = *frame::ALLOCS.get() - *TRACED.get();
    let (nr, [a0, a1, a2, ..]) = (frame.rax, frame.args());
    let ret = match ret {
        Ok(v) => alloc::format!("{v:#x}"),
        Err(BLOCK) => "wait".into(),
        Err(e) => alloc::format!("-{e}"),
    };
    let (now, tid) = (time::monotonic(), proc::gettid().unwrap());
    let mut line = alloc::format!("{now} {tid} {nr} {a0:#x} {a1:#x} {a2:#x} = {ret}");
    if cfg!(debug_assertions) {
        let (scanned, taken) = (*sched::SCANNED.get(), *frame::TAKEN.get());
        line += &alloc::format!(" scanned {scanned} frames {taken} allocs {allocs}");
    }
    line.push('\n');
    vmm::out(kernook_abi::LOG, line.as_bytes()); // one call, where log! makes several
    *TRACED.get() = *frame::ALLOCS.get(); // the trace's own not counted
}

/// `frame::ALLOCS` at the end of the last traced syscall's line.
static TRACED: Global<u64> = Global::new(0);

/// The syscall `frame` asks for, by its number in rax.
fn syscall(frame: &mut TrapFrame) -> Result<u64> {
    let nr = frame.rax as u32;
    let [a0, a1, a2, a3, a4, a5] = frame.args();
    const CWD: u64 = AT_FDCWD as u64;
    // x86-64's older calls sit beside the ones that replaced them.
    match nr {
        // Open files: file.rs
        __NR_openat => file::openat(a0, a1, a2, a3),
        __NR_open => file::openat(CWD, a0, a1, a2),
        __NR_creat => file::openat(CWD, a0, (O_CREAT | O_WRONLY | O_TRUNC) as u64, a1),
        __NR_read => file::read(a0, a1, a2),
        __NR_write => file::write(a0, a1, a2),
        __NR_readv => file::readv(a0, a1, a2),
        __NR_writev => file::writev(a0, a1, a2),
        __NR_pread64 => file::pread64(a0, a1, a2, a3),
        __NR_pwrite64 => file::pwrite64(a0, a1, a2, a3),
        __NR_lseek => file::lseek(a0, a1, a2),
        __NR_ftruncate => file::ftruncate(a0, a1),
        __NR_getdents64 => file::getdents64(a0, a1, a2),
        // sendfile(out, in, offset, count)
        __NR_sendfile => file::splice(a1, a2, a0, 0, a3),
        __NR_splice | __NR_copy_file_range => file::splice(a0, a1, a2, a3, a4),
        // Optional for a file system; callers fall back (Go's linker
        // ftruncates instead).
        __NR_fallocate => Err(unsupported!(EOPNOTSUPP, "fallocate")),
        // flock is always granted (one environment, few contenders), there
        // is nothing to persist, and advice is only advice.
        __NR_flock | __NR_fsync | __NR_fdatasync | __NR_fadvise64 => Ok(0),

        // Names and metadata: file.rs too
        __NR_fstat => file::fstat(a0, a1),
        __NR_newfstatat => file::newfstatat(a0, a1, a2, a3),
        __NR_stat => file::newfstatat(CWD, a0, a1, 0),
        __NR_lstat => file::newfstatat(CWD, a0, a1, AT_SYMLINK_NOFOLLOW as u64),
        __NR_statx => file::statx(a0, a1, a2, a4),
        __NR_statfs | __NR_fstatfs => file::statfs(a1),
        __NR_faccessat | __NR_faccessat2 => file::faccessat(a0, a1, a2),
        __NR_access => file::faccessat(CWD, a0, a1),
        __NR_readlinkat => file::readlinkat(a0, a1, a2, a3),
        __NR_readlink => file::readlinkat(CWD, a0, a1, a2),
        __NR_mkdirat => file::mkdirat(a0, a1, a2),
        __NR_mkdir => file::mkdirat(CWD, a0, a1),
        __NR_mknodat => file::mknodat(a0, a1, a2),
        __NR_mknod => file::mknodat(CWD, a0, a1),
        __NR_symlinkat => file::symlinkat(a0, a1, a2),
        __NR_symlink => file::symlinkat(a0, CWD, a1),
        __NR_linkat => file::linkat(a0, a1, a2, a3, a4),
        __NR_link => file::linkat(CWD, a0, CWD, a1, 0),
        __NR_unlinkat => file::unlinkat(a0, a1, a2),
        __NR_unlink => file::unlinkat(CWD, a0, 0),
        __NR_rmdir => file::unlinkat(CWD, a0, AT_REMOVEDIR as u64),
        __NR_renameat2 => file::renameat2(a0, a1, a2, a3, a4),
        __NR_renameat => file::renameat2(a0, a1, a2, a3, 0),
        __NR_rename => file::renameat2(CWD, a0, CWD, a1, 0),
        __NR_fchmod => file::fchmod(a0, a1),
        __NR_fchmodat2 => file::fchmodat(a0, a1, a2, a3),
        __NR_fchmodat => file::fchmodat(a0, a1, a2, 0),
        __NR_chmod => file::fchmodat(CWD, a0, a1, 0),
        __NR_fchown => file::fchown(a0, a1, a2),
        __NR_fchownat => file::fchownat(a0, a1, a2, a3, a4),
        __NR_chown => file::fchownat(CWD, a0, a1, a2, 0),
        __NR_lchown => file::fchownat(CWD, a0, a1, a2, AT_SYMLINK_NOFOLLOW as u64),
        __NR_utimensat => file::utimensat(a0, a1, a2, a3),
        // No extended attributes, as on a file system without them.
        __NR_getxattr | __NR_lgetxattr | __NR_fgetxattr | __NR_listxattr | __NR_llistxattr
        | __NR_flistxattr | __NR_setxattr | __NR_lsetxattr | __NR_fsetxattr | __NR_removexattr
        | __NR_lremovexattr | __NR_fremovexattr => Err(EOPNOTSUPP),

        // File descriptors, and the cwd, root, and umask: fd.rs
        __NR_close => fd::close(a0),
        __NR_close_range => fd::close_range(a0, a1, a2),
        __NR_dup => fd::dup(a0),
        __NR_dup3 => fd::dup3(a0, a1, a2),
        __NR_dup2 => fd::dup2(a0, a1),
        __NR_fcntl => fd::fcntl(a0, a1, a2),
        __NR_ioctl => fd::ioctl(a0, a1, a2),
        __NR_umask => fd::umask(a0),
        __NR_chdir => fd::chdir(a0),
        __NR_fchdir => fd::fchdir(a0),
        __NR_chroot => fd::chroot(a0),
        __NR_getcwd => fd::getcwd(a0, a1),

        // Pipes: pipe.rs
        __NR_pipe2 => pipe::pipe2(a0, a1),
        __NR_pipe => pipe::pipe2(a0, 0),

        // Sockets: socket.rs
        __NR_socket => socket::socket(a0, a1, a2),
        __NR_socketpair => socket::socketpair(a0, a1, a3),
        __NR_bind => socket::bind(a0, a1, a2),
        __NR_listen => socket::listen(a0),
        __NR_accept4 => socket::accept4(a0, a1, a2, a3),
        __NR_accept => socket::accept4(a0, a1, a2, 0),
        __NR_connect => socket::connect(a0, a1, a2),
        __NR_sendto => socket::sendto(a0, a1, a2, a3, a4, a5),
        __NR_recvfrom => socket::recvfrom(a0, a1, a2, a3, a4, a5),
        __NR_sendmsg => socket::sendmsg(a0, a1, a2),
        __NR_sendmmsg => socket::sendmmsg(a0, a1, a2, a3),
        __NR_recvmsg => socket::recvmsg(a0, a1, a2),
        __NR_shutdown => socket::shutdown(a0, a1),
        __NR_getsockname => socket::getsockname(a0, a1, a2),
        __NR_getpeername => socket::getpeername(a0, a1, a2),
        __NR_setsockopt => socket::setsockopt(a0, a1, a2, a3, a4),
        __NR_getsockopt => socket::getsockopt(a0, a1, a2, a3, a4),

        // Waiting on files: poll.rs
        __NR_ppoll => poll::poll(a0, a1, poll::Wait(time::timeout(a2)?, a3)),
        __NR_poll => poll::poll(a0, a1, poll::Wait(time::timeout_ms(a2), 0)),
        __NR_pselect6 => {
            // Its sigmask argument is a struct: the sigset's address, then size.
            let set = if a5 == 0 { 0 } else { mm::read_struct::<u64>(a5)? };
            poll::select(a0, [a1, a2, a3], poll::Wait(time::timeout(a4)?, set))
        }
        __NR_select => poll::select(a0, [a1, a2, a3], poll::Wait(time::timeval(a4)?, 0)),
        __NR_epoll_create1 => poll::epoll_create1(a0),
        // glibc's nginx calls it (musl's wrapper calls epoll_create1); its
        // size is only a hint, but must be positive.
        __NR_epoll_create if (a0 as i32) <= 0 => Err(EINVAL),
        __NR_epoll_create => poll::epoll_create1(0),
        __NR_epoll_ctl => poll::epoll_ctl(a0, a1, a2, a3),
        __NR_epoll_pwait => poll::epoll_pwait(a0, a1, a2, poll::Wait(time::timeout_ms(a3), a4)),
        __NR_epoll_wait => poll::epoll_pwait(a0, a1, a2, poll::Wait(time::timeout_ms(a3), 0)),
        __NR_eventfd2 => poll::eventfd2(a0, a1),

        // Memory: mm.rs
        __NR_brk => mm::brk(a0),
        __NR_mmap => mm::mmap(a0, a1, a2, a3, a4, a5),
        __NR_munmap => mm::munmap(a0, a1),
        __NR_mremap => mm::mremap(a0, a1, a2, a3),
        __NR_mprotect => mm::mprotect(a0, a1, a2),
        __NR_madvise => mm::madvise(a0, a1, a2),
        __NR_mincore => mm::mincore(a0, a1, a2),
        __NR_msync => Ok(0), // nothing to persist

        // Processes and threads: proc.rs, exec.rs, arch.rs
        __NR_clone => proc::clone(frame, a0 & proc::CLONE_FLAGS, a1, a2, a3, a4),
        __NR_clone3 => proc::clone3(frame, a0, a1),
        __NR_fork => proc::clone(frame, SIGCHLD as u64, 0, 0, 0, 0),
        __NR_vfork => proc::clone(frame, (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64, 0, 0, 0, 0),
        __NR_execve => exec::execve(frame, a0, a1, a2),
        __NR_exit => proc::exit(a0),
        __NR_exit_group => proc::end_process(proc::exited_with(a0)), // every thread
        __NR_wait4 => proc::wait4(a0, a1, a2),
        __NR_waitid => proc::waitid(a0, a1, a2, a3),
        __NR_set_tid_address => proc::set_tid_address(a0),
        __NR_getpid => proc::getpid(),
        __NR_gettid => proc::gettid(),
        __NR_getppid => proc::getppid(),
        __NR_getpgid => proc::getpgid(a0),
        __NR_getpgrp => proc::getpgid(0),
        // One session is kept (see setsid): its group stands in.
        __NR_getsid => proc::getpgid(a0),
        __NR_setpgid => proc::setpgid(a0, a1),
        __NR_setsid => proc::setsid(),
        __NR_arch_prctl => arch::arch_prctl(&mut proc::current().fpu, a0, a1),
        // PTRACE_TRACEME succeeds, as there is no tracer: anti-debugging
        // checks read its failure as a debugger. Tracing another process
        // isn't supported.
        __NR_ptrace if a0 == PTRACE_TRACEME as u64 => Ok(0),
        __NR_ptrace => Err(EPERM),
        __NR_rseq | __NR_set_robust_list => Err(ENOSYS), // glibc copes
        // A process's limits and usage, and its settings (root has every
        // capability already).
        __NR_prlimit64 => proc::prlimit64(a1, a3),
        __NR_getrlimit => proc::prlimit64(a0, a1),
        __NR_getrusage => proc::getrusage(a1),
        __NR_prctl => proc::prctl(a0, a1),
        __NR_capset => Ok(0),

        // User and group ids: proc.rs
        __NR_getuid => Ok(proc::process().ids.ruid as u64),
        __NR_geteuid => Ok(proc::process().ids.euid as u64),
        __NR_getgid => Ok(proc::process().ids.rgid as u64),
        __NR_getegid => Ok(proc::process().ids.egid as u64),
        __NR_getresuid => proc::getresid(proc::Kind::User, [a0, a1, a2]),
        __NR_getresgid => proc::getresid(proc::Kind::Group, [a0, a1, a2]),
        __NR_setuid => proc::setid(proc::Kind::User, a0),
        __NR_setgid => proc::setid(proc::Kind::Group, a0),
        __NR_setresuid => proc::setresid(proc::Kind::User, [a0, a1, a2]),
        __NR_setresgid => proc::setresid(proc::Kind::Group, [a0, a1, a2]),
        // No supplementary groups: getgroups gives none, and root's
        // setgroups keeps none (apt checks only that it is in no group but
        // its own).
        __NR_getgroups => Ok(0),
        __NR_setgroups if proc::process().ids.euid == 0 => {
            missing!("supplementary groups (not kept)");
            Ok(0)
        }
        __NR_setgroups => Err(EPERM),

        // Scheduling, sleeping, and timers: sched.rs
        __NR_futex => sched::futex(a0, a1, a2, a3),
        __NR_sched_yield => sched::sched_yield(),
        __NR_clock_nanosleep => sched::clock_nanosleep(a0, a1, a2),
        __NR_nanosleep => sched::clock_nanosleep(CLOCK_MONOTONIC as u64, 0, a0),
        __NR_setitimer => sched::setitimer(a0, a1, a2),
        __NR_alarm => sched::alarm(a0),
        // The one CPU. Every process has nice 0, which getpriority gives as
        // 20 - nice, and setting it changes nothing (CPU time isn't
        // counted).
        __NR_sched_getaffinity => sched::sched_getaffinity(a1, a2),
        __NR_sched_getparam => sched::sched_getparam(a1),
        __NR_sched_getscheduler => Ok(SCHED_NORMAL as u64),
        __NR_sched_setscheduler => Ok(0),
        __NR_getcpu => sched::getcpu(a0, a1),
        __NR_getpriority => Ok(20),
        __NR_setpriority => Ok(0),

        // Signals: signal.rs
        __NR_rt_sigaction => signal::rt_sigaction(a0, a1, a2),
        __NR_rt_sigprocmask => signal::rt_sigprocmask(a0, a1, a2),
        __NR_rt_sigreturn => signal::rt_sigreturn(frame),
        __NR_rt_sigsuspend => signal::rt_sigsuspend(Some(mm::read_struct::<u64>(a0)?)),
        __NR_pause => signal::rt_sigsuspend(None),
        __NR_rt_sigtimedwait => signal::sigtimedwait(a0, a1, a2),
        __NR_sigaltstack => signal::sigaltstack(a0, a1),
        __NR_kill => signal::kill(a0, a1),
        __NR_tgkill => signal::tkill(a1, a2),
        __NR_tkill => signal::tkill(a0, a1),

        // Time and randomness: time.rs
        __NR_clock_gettime => time::clock_gettime(a0, a1),
        __NR_gettimeofday => time::gettimeofday(a0),
        __NR_time => time::time(a0),
        __NR_clock_getres => time::clock_getres(a1),
        __NR_getrandom => time::getrandom(a0, a1),

        // The system: below
        __NR_uname => uname(a0),
        __NR_sysinfo => sysinfo(a0),

        // Programs often try one and fall back.
        nr => Err(unsupported!(ENOSYS, "syscall {nr}")),
    }
}

/// Not an errno: the syscall must wait (see sched.rs).
pub const BLOCK: u32 = u32::MAX;

/// What a call that would block does: fail, or wait.
pub fn would_block(nonblock: bool) -> u32 {
    if nonblock { EAGAIN } else { BLOCK }
}

// The system.

/// The kernel's release and version as programs see them (uname,
/// /proc/version): a Linux new enough for what they check.
pub const RELEASE: &str = "6.8.0";
pub const VERSION: &str = "#1 SMP";

/// The system, as programs ask about it.
fn uname(buf: u64) -> Result<u64> {
    let fields = ["Linux", "kernook", RELEASE, VERSION, "x86_64", "(none)"];
    let out = mm::bytes_mut(buf, 6 * 65)?; // struct new_utsname
    out.fill(0);
    for (field, f) in out.chunks_mut(65).zip(fields) {
        field[..f.len()].copy_from_slice(f.as_bytes());
    }
    Ok(0)
}

/// Uptime, total and free RAM (bytes), and one process: what programs size
/// caches and worker pools by.
fn sysinfo(info: u64) -> Result<u64> {
    let mut si: linux_raw_sys::system::sysinfo = unsafe { core::mem::zeroed() };
    si.uptime = (time::read_clock() / time::SEC) as _;
    si.totalram = frame::ram();
    si.freeram = frame::free_bytes();
    si.procs = 1;
    si.mem_unit = 1;
    mm::write_struct(info, &si)?;
    Ok(0)
}
