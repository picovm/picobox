//! A tiny guest "OS": runs Linux programs from the file system image in
//! user mode (static or dynamically linked; processes and threads), and
//! implements their syscalls. The CPU's own code is in arch.rs (its setup;
//! entry, traps, entering user mode; the VMM enters `_start` there), and
//! paging.rs. The VMM's boot information (see kernook-abi) gives the
//! command and its environment.
//!
//! Sections, in order:
//! - What the files share: `Global`, `Late`, `Result`, `BLOCK`, `copy_front`, the
//!   log macros.
//! - Boot and the syscalls: `kmain`, and the syscall table by subsystem.
//! - The system: `uname` and `sysinfo`'s answers.

#![no_std]
#![feature(default_field_values)] // a state static's fields say their start
#![no_main]
#![allow(non_upper_case_globals)]
// linux-raw-sys names, e.g. __NR_read
// Each unsafe operation in its own block, each block with a `// SAFETY:`
// comment saying what it relies on (docs/kernel.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

extern crate alloc;

use core::mem::offset_of;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ptrace::PTRACE_TRACEME;
use linux_raw_sys::system::{__NEW_UTS_LEN, new_utsname, sysinfo};

mod arch;
mod exec;
mod fd;
mod file;
mod frame;
mod fs;
mod hypercall;
mod mm;
mod net;
mod paging;
mod pipe;
mod poll;
mod process;
mod pseudo;
mod pty;
mod sched;
mod signal;
mod socket;
mod user;

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use arch::Regs;
use kernook_abi::*;

// ## What the files share

/// The kernel's address for physical address `p`.
const fn phys(p: u64) -> *mut u8 {
    (kernook_abi::DIRECT_MAP + p) as *mut u8
}

/// Kernel state: the statics, and what is shared behind an `Rc`: a process
/// (by its threads), its space (by vfork children). Safe to hand out as
/// `&mut`: one CPU and no preemption, so nothing else runs while a syscall
/// uses it, and callers don't hold it across calls that change what they
/// use: no `&mut` from `get` is held across a call that may `get` it
/// again. Every `Global::get` relies on this. Not a `RefCell`:
/// a page fault while a syscall writes to the program takes the space the
/// syscall may hold (`mincore`), which a `RefCell` would refuse.
pub struct Global<T>(core::cell::UnsafeCell<T>);

// SAFETY: one CPU, no preemption, no interrupts: no two threads ever
// reach a static at once.
unsafe impl<T> Sync for Global<T> {}

impl<T> Global<T> {
    pub const fn new(value: T) -> Self {
        Global(core::cell::UnsafeCell::new(value))
    }

    #[allow(clippy::mut_from_ref)]
    pub fn get(&self) -> &mut T {
        // SAFETY: `Global`'s invariant (above).
        unsafe { &mut *self.0.get() }
    }
}

/// State that exists only once boot makes it (`set`, once): what holds it
/// needs no placeholder, nor an `Option` to unwrap. Not an `Option` read with
/// `unwrap_unchecked`: its unreachable arm moved what the compiler inlined
/// (fork +2.35%, startup +1.83%).
pub struct Late<T>(Global<core::mem::MaybeUninit<T>>);

#[allow(clippy::new_without_default, clippy::mut_from_ref)] // a static's; as `Global::get`
impl<T> Late<T> {
    pub const fn new() -> Self {
        Late(Global::new(core::mem::MaybeUninit::uninit()))
    }

    pub fn set(&self, value: T) {
        self.0.get().write(value);
    }

    pub fn get(&self) -> &mut T {
        // SAFETY: boot sets every `Late` before anything reads it (kmain's
        // order); then as `Global::get`.
        unsafe { self.0.get().assume_init_mut() }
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

/// Not an errno: the syscall must wait (see sched.rs).
pub const BLOCK: u32 = u32::MAX;

/// What a call that would block does: fail, or wait.
pub fn would_block(nonblock: bool) -> u32 {
    if nonblock { EAGAIN } else { BLOCK }
}

/// Kernel messages, which are not program output.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        if $crate::hypercall::PORT.get().logging {
            let _ = writeln!($crate::hypercall::LogWriter, $($arg)*);
        }
    }};
}

/// `hypercall::missing`, formatting its line.
#[macro_export]
macro_rules! missing {
    ($($what:tt)*) => {
        $crate::hypercall::missing(format_args!($($what)*))
    };
}

/// What a call that isn't supported fails with, `errno`, once its
/// `hypercall::missing` line is logged.
#[macro_export]
macro_rules! unsupported {
    ($errno:expr, $($what:tt)*) => {{
        $crate::missing!($($what)*);
        $errno
    }};
}

// ## Boot and the syscalls

extern "C" fn kmain() -> ! {
    arch::init();
    // The boot block, as the VMM wrote it in the call area: read before
    // the first call, which writes over it (none before the heap, nor
    // before the log is on: no line logged meanwhile can reach it).
    let (start, end) = HYPERCALL_AREA;
    // SAFETY: the call area is RAM in the direct map, which the VMM wrote
    // and nothing else writes before the first call.
    let block = unsafe { core::slice::from_raw_parts(phys(start), (end - start) as usize) };
    let (boot, strings) = read_boot(block);
    sched::init_clock(boot.boot_time_ns);
    pseudo::seed(boot.seed);
    // SAFETY: the image's metadata is where the boot block says, whole,
    // and never written while the run lasts.
    let meta = unsafe { kernook_image::tree::Tree::at(phys(boot.ram + boot.meta)) };
    let inodes = frame::init(boot.ram, boot.meta + meta.span() as u64, meta.dinodes.len());
    // The boot strings: argc arguments, envc environment entries, the cwd,
    // and the program's path, which the host found on PATH (`cli::program`;
    // empty if none: ENOENT).
    let (argc, envc) = (boot.argc as usize, boot.envc as usize);
    let mut argv: Vec<Vec<u8>> = strings.take(argc + envc + 2).map(<[u8]>::to_vec).collect();
    hypercall::PORT.get().logging = boot.log != 0;
    fs::init(meta, inodes);
    process::init(fd::init());
    net::init();
    pseudo::init_proc(&meta);

    let program = argv.pop().unwrap();
    let cwd = argv.pop().unwrap();
    if let Err(e) = fd::set_cwd(&cwd) {
        let why = match e {
            ENOTDIR => "not a directory".into(),
            ENOENT => "no such file or directory".into(),
            _ => alloc::format!("errno {e}"),
        };
        let line = [b"working directory ", &cwd[..], b": ", why.as_bytes(), b"\n"].concat();
        hypercall::output(Stream::Stderr, &line);
        hypercall::exit(125) // as Docker's run refusing a bad workdir
    }
    let envp = argv.split_off(argc);
    let cmd = argv[0].clone();
    match exec::exec(&program, argv, envp).and_then(|loaded| loaded.ok_or(ENOEXEC)) {
        Ok((entry, sp)) => arch::enter_user(&Regs::new(entry, sp)),
        Err(e) => {
            log!("{}: errno {e}", core::str::from_utf8(&cmd).unwrap_or("?"));
            hypercall::exit(127) // like a shell's "command not found"
        }
    }
}

/// Called by arch.rs's `syscall_entry` for every syscall. If the syscall
/// had a fault absorbed (`user::absorb`), `user::absorbing` undoes it as the
/// syscall returns (done, about to wait, or its process ended), before
/// anything else runs, and the syscall fails, EFAULT.
extern "C" fn handle_syscall(regs: &mut Regs) {
    let ret = user::absorbing(regs.rax, || syscall(regs));
    sched::syscall_done(regs, ret);
}

/// The syscall `regs` asks for, by its number in rax.
fn syscall(regs: &mut Regs) -> Result<u64> {
    let nr = regs.rax as u32;
    let [a0, a1, a2, a3, a4, a5] = regs.args();
    const CWD: u64 = AT_FDCWD as u64;
    // x86-64's older calls sit beside the ones that replaced them.
    match nr {
        // The machine and time: sched.rs's clocks, and the system's answers below
        __NR_clock_gettime => sched::clock_gettime(a0, a1),
        __NR_gettimeofday => sched::gettimeofday(a0),
        __NR_time => sched::time(a0),
        __NR_clock_getres => sched::clock_getres(a1),
        __NR_getrandom => pseudo::getrandom(a0, a1, a2),
        __NR_uname => uname(a0),
        __NR_sysinfo => sysinfo(a0),

        // Memory: mm.rs
        __NR_brk => mm::brk(a0),
        __NR_mmap => mm::mmap(a0, a1, a2, a3, a4, a5),
        __NR_munmap => mm::munmap(a0, a1),
        __NR_mremap => mm::mremap(a0, a1, a2, a3),
        __NR_mprotect => mm::mprotect(a0, a1, a2),
        __NR_madvise => mm::madvise(a0, a1, a2),
        __NR_mincore => mm::mincore(a0, a1, a2),
        __NR_msync => Ok(0), // nothing to persist

        // Processes: process.rs, exec.rs, arch.rs, sched.rs, signal.rs
        __NR_clone => process::clone(regs, a0 & process::CLONE_LEGACY_FLAGS, a1, a2, a3, a4),
        __NR_clone3 => process::clone3(regs, a0, a1),
        __NR_fork => process::clone(regs, SIGCHLD as u64, 0, 0, 0, 0),
        __NR_vfork => process::clone(regs, (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64, 0, 0, 0, 0),
        __NR_execve => exec::execve(regs, a0, a1, a2),
        __NR_exit => process::exit(a0),
        __NR_exit_group => process::end_process(process::exited_with(a0)), // every thread
        __NR_wait4 => process::wait4(a0, a1, a2, a3),
        __NR_waitid => process::waitid(a0, a1, a2, a3, a4),
        __NR_set_tid_address => process::set_tid_address(a0),
        __NR_getpid => Ok(process::process().pid as u64),
        __NR_gettid => Ok(process::current().tid as u64),
        __NR_getppid => Ok(process::process().ppid as u64),
        __NR_getpgid => process::getpgid(a0),
        __NR_getpgrp => process::getpgid(0),
        // One session is kept (see setsid): its group stands in.
        __NR_getsid => process::getpgid(a0),
        __NR_setpgid => process::setpgid(a0, a1),
        __NR_setsid => process::setsid(),
        __NR_arch_prctl => arch::arch_prctl(&mut process::current().arch, a0, a1),
        // PTRACE_TRACEME succeeds, as there is no tracer: anti-debugging
        // checks read its failure as a debugger. Tracing another process
        // isn't supported.
        __NR_ptrace if a0 == PTRACE_TRACEME as u64 => Ok(0),
        __NR_ptrace => Err(unsupported!(EPERM, "ptrace {a0}")),
        __NR_rseq | __NR_set_robust_list => Err(ENOSYS), // glibc copes
        // A process's limits and usage, and its settings (root has every
        // capability already).
        __NR_prlimit64 => process::prlimit64(a1, a2, a3),
        __NR_getrlimit => process::prlimit64(a0, 0, a1),
        __NR_setrlimit => process::prlimit64(a0, a1, 0),
        __NR_getrusage => process::getrusage(a1),
        __NR_prctl => process::prctl(a0, a1),
        __NR_capget => process::capget(a0, a1),
        __NR_capset => Ok(0),
        __NR_getuid => Ok(process::process().cred.ruid as u64),
        __NR_geteuid => Ok(process::process().cred.euid as u64),
        __NR_getgid => Ok(process::process().cred.rgid as u64),
        __NR_getegid => Ok(process::process().cred.egid as u64),
        __NR_getresuid => process::getresid(process::IdKind::User, [a0, a1, a2]),
        __NR_getresgid => process::getresid(process::IdKind::Group, [a0, a1, a2]),
        __NR_setuid => process::setid(process::IdKind::User, a0),
        __NR_setgid => process::setid(process::IdKind::Group, a0),
        __NR_setresuid => process::setresid(process::IdKind::User, [a0, a1, a2]),
        __NR_setresgid => process::setresid(process::IdKind::Group, [a0, a1, a2]),
        // No supplementary groups: getgroups gives none, and root's
        // setgroups keeps none (apt checks only that it is in no group but
        // its own).
        __NR_getgroups => Ok(0),
        __NR_setgroups if process::process().cred.euid == 0 => {
            missing!("supplementary groups (not kept)");
            Ok(0)
        }
        __NR_setgroups => Err(EPERM),
        __NR_futex => sched::futex(a0, a1, a2, a3, a5),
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
        __NR_rt_sigaction => signal::rt_sigaction(a0, a1, a2),
        __NR_rt_sigprocmask => signal::rt_sigprocmask(a0, a1, a2),
        __NR_rt_sigreturn => signal::rt_sigreturn(regs),
        __NR_rt_sigsuspend => signal::rt_sigsuspend(Some(user::read_struct::<u64>(a0)?)),
        __NR_pause => signal::rt_sigsuspend(None),
        __NR_rt_sigtimedwait => signal::rt_sigtimedwait(a0, a1, a2),
        __NR_sigaltstack => signal::sigaltstack(a0, a1),
        __NR_kill => signal::kill(a0, a1),
        __NR_tgkill => signal::tkill(a1, a2),
        __NR_tkill => signal::tkill(a0, a1),

        // Files: file.rs, fd.rs, pipe.rs, poll.rs
        __NR_openat => file::openat(a0, a1, a2, a3),
        __NR_open => file::openat(CWD, a0, a1, a2),
        __NR_creat => file::openat(CWD, a0, (O_CREAT | O_WRONLY | O_TRUNC) as u64, a1),
        __NR_read => file::read(a0, a1, a2, None),
        __NR_write => file::write(a0, a1, a2, None),
        __NR_readv => file::vectored(a0, a1, a2, None, file::read),
        __NR_writev => file::vectored(a0, a1, a2, None, file::write),
        __NR_pread64 => file::read(a0, a1, a2, Some(file::offset(a3)?)),
        __NR_pwrite64 => file::write(a0, a1, a2, Some(file::offset(a3)?)),
        __NR_preadv => file::vectored(a0, a1, a2, Some(file::offset(a3)?), file::read),
        __NR_pwritev => file::vectored(a0, a1, a2, Some(file::offset(a3)?), file::write),
        // With no flags and an offset (not -1, the file's position: none
        // needed it yet, so it is logged below), as preadv and pwritev.
        __NR_preadv2 | __NR_pwritev2 if a5 == 0 && a3 as i64 >= 0 => {
            let io = if nr == __NR_preadv2 { file::read } else { file::write };
            file::vectored(a0, a1, a2, Some(a3), io)
        }
        __NR_lseek => file::lseek(a0, a1, a2),
        __NR_ftruncate => file::ftruncate(a0, a1),
        __NR_truncate => file::truncate(a0, a1),
        __NR_getdents64 => file::getdents64(a0, a1, a2),
        // sendfile(out, in, offset, count)
        __NR_sendfile => file::splice(a1, a2, a0, 0, a3),
        __NR_splice | __NR_copy_file_range => file::splice(a0, a1, a2, a3, a4),
        // Optional for a file system; callers fall back (Go's linker
        // ftruncates instead).
        __NR_fallocate => Err(unsupported!(EOPNOTSUPP, "fallocate")),
        // flock is always granted (one environment, few contenders), there
        // is nothing to persist, and advice is only advice.
        __NR_flock | __NR_fsync | __NR_fdatasync | __NR_sync | __NR_fadvise64 => Ok(0),
        __NR_syncfs => fd::get(a0).map(|_| 0),
        __NR_fstat => file::fstat(a0, a1),
        __NR_newfstatat => file::newfstatat(a0, a1, a2, a3),
        __NR_stat => file::newfstatat(CWD, a0, a1, 0),
        __NR_lstat => file::newfstatat(CWD, a0, a1, AT_SYMLINK_NOFOLLOW as u64),
        __NR_statx => file::statx(a0, a1, a2, a4),
        // The one answer, of a path or an fd that is there.
        __NR_statfs => fs::found_at(CWD, user::path(a0)?, true).and_then(|_| file::statfs(a1)),
        __NR_fstatfs => fd::get(a0).and_then(|_| file::statfs(a1)),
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
        __NR_fchmod => file::chmod(&file::target_of(a0)?, a1),
        __NR_fchmodat2 => file::chmod(&file::target_at(a0, a1, a3)?, a2),
        __NR_fchmodat => file::chmod(&file::target_at(a0, a1, 0)?, a2),
        __NR_chmod => file::chmod(&file::target_at(CWD, a0, 0)?, a1),
        __NR_fchown => file::chown(&file::target_of(a0)?, a1, a2),
        __NR_fchownat => file::chown(&file::target_at(a0, a1, a4)?, a2, a3),
        __NR_chown => file::chown(&file::target_at(CWD, a0, 0)?, a1, a2),
        __NR_lchown => file::chown(&file::target_at(CWD, a0, AT_SYMLINK_NOFOLLOW as u64)?, a1, a2),
        __NR_utimensat => file::utimensat(a0, a1, a2, a3),
        __NR_utimes => file::utimes(a0, a1),
        // No extended attributes, as on a file system without them (shutil.copy2
        // lists, gets, and sets them, but never removes one).
        __NR_getxattr | __NR_lgetxattr | __NR_fgetxattr | __NR_listxattr | __NR_llistxattr
        | __NR_flistxattr | __NR_setxattr | __NR_lsetxattr | __NR_fsetxattr => Err(EOPNOTSUPP),
        __NR_close => fd::close(a0),
        __NR_close_range => fd::close_range(a0, a1, a2),
        __NR_dup => fd::install(fd::get(a0)?, 0, false),
        __NR_dup3 => fd::dup3(a0, a1, a2),
        __NR_dup2 => fd::dup2(a0, a1),
        __NR_fcntl => fd::fcntl(a0, a1, a2),
        __NR_ioctl => fd::ioctl(a0, a1, a2),
        __NR_umask => fd::umask(a0),
        __NR_chdir => fd::chdir(a0),
        __NR_fchdir => fd::fchdir(a0),
        __NR_chroot => fd::chroot(a0),
        __NR_getcwd => fd::getcwd(a0, a1),
        __NR_pipe2 => pipe::pipe2(a0, a1),
        __NR_pipe => pipe::pipe2(a0, 0),
        __NR_ppoll => poll::unmasked(poll::poll(a0, a1, sched::timeout(a2)?, a3)),
        __NR_poll => poll::poll(a0, a1, sched::timeout_ms(a2), 0),
        __NR_pselect6 => {
            // Its sigmask argument is a struct: the sigset's address, then size.
            let set = if a5 == 0 { 0 } else { user::read_struct::<u64>(a5)? };
            poll::unmasked(poll::select(a0, [a1, a2, a3], sched::timeout(a4)?, set))
        }
        __NR_select => poll::select(a0, [a1, a2, a3], sched::timeval(a4)?, 0),
        __NR_epoll_create1 => poll::epoll_create1(a0),
        // glibc's nginx calls it (musl's wrapper calls epoll_create1); its
        // size is only a hint, but must be positive.
        __NR_epoll_create if (a0 as i32) <= 0 => Err(EINVAL),
        __NR_epoll_create => poll::epoll_create1(0),
        __NR_epoll_ctl => poll::epoll_ctl(a0, a1, a2, a3),
        __NR_epoll_pwait => {
            poll::unmasked(poll::epoll_pwait(a0, a1, a2, sched::timeout_ms(a3), a4))
        }
        __NR_epoll_wait => poll::epoll_pwait(a0, a1, a2, sched::timeout_ms(a3), 0),
        __NR_eventfd2 => poll::eventfd2(a0, a1),

        // The network: socket.rs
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

        // Programs often try one and fall back.
        nr => Err(unsupported!(ENOSYS, "syscall {nr}")),
    }
}

// ## The system

/// The system, as programs ask about it.
fn uname(buf: u64) -> Result<u64> {
    let fields = ["Linux", "kernook", UTS_RELEASE, UTS_VERSION, "x86_64", "(none)"];
    let out = user::bytes_mut(buf, size_of::<new_utsname>())?;
    out.fill(0);
    for (field, f) in out.chunks_mut(__NEW_UTS_LEN as usize + 1).zip(fields) {
        field[..f.len()].copy_from_slice(f.as_bytes());
    }
    Ok(0)
}

/// Uptime, total and free RAM (bytes), and one process: what programs size
/// caches and worker pools by.
fn sysinfo(info: u64) -> Result<u64> {
    // Zeros, then the fields, as Linux's memset: a struct's own padding is
    // unspecified, so none is copied out.
    user::bytes_mut(info, size_of::<sysinfo>())?.fill(0);
    let at = |offset: usize| info + offset as u64;
    user::write_struct(at(offset_of!(sysinfo, uptime)), &(sched::read_clock() / sched::SEC))?;
    user::write_struct(at(offset_of!(sysinfo, totalram)), &frame::ram())?;
    user::write_struct(at(offset_of!(sysinfo, freeram)), &frame::free_bytes())?;
    user::write_struct(at(offset_of!(sysinfo, procs)), &1u16)?;
    user::write_struct(at(offset_of!(sysinfo, mem_unit)), &1u32)?;
    Ok(0)
}
