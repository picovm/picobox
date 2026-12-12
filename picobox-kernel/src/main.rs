//! A tiny guest "OS": it runs Linux programs from the file system image in
//! user mode (static or dynamically linked, as processes and threads), and
//! implements their syscalls. The CPU-specific code is in arch.rs (CPU
//! setup, the entry points and traps, and entering user mode; the VMM
//! enters `_start` there) and paging.rs. The kernel boots our init, a file
//! of our layer, as pid 1; the VMM's boot information (see picobox-abi)
//! says what init runs.
//!
//! Sections, in order:
//! - What every file shares: `Unchecked`, `Result`.
//! - Boot and the syscalls: `kmain`, and the syscall table by subsystem.
//! - Exceptions: `handle_exception`, which arch.rs's entry calls.

#![no_std]
#![feature(default_field_values)] // a state static's fields say their start
#![no_main]
// linux-raw-sys names, e.g. __NR_read
#![allow(non_upper_case_globals)]
// Each unsafe operation in its own block, each block with a `// SAFETY:`
// comment saying what it relies on (docs/kernel.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

extern crate alloc;

use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::ptrace::PTRACE_TRACEME;

// Declared first, because its macros, `log!` and `missing!`, are in scope
// only below the declaration.
#[macro_use]
mod hypercall;

mod arch;
mod exec;
mod fd;
mod file;
mod frame;
mod fs;
mod heap;
mod mm;
mod net;
mod paging;
mod pipe;
mod poll;
mod pseudo;
mod pty;
mod sched;
mod signal;
mod socket;
mod task;
mod time;
mod user;
mod wait;

use alloc::vec::Vec;
use arch::Regs;
use mm::Fault;
use picobox_abi::*;

// ## What every file shares

/// One of the kernel's two kinds of static, each meaning one thing. This
/// one holds state that is read and written through `&` alone (`Cell`s, or
/// a struct of them), so it is safe with no rule to keep; an `Unchecked`
/// field in such a struct still keeps `Unchecked`'s rule. The other kind is
/// `Unchecked`.
/// It is transparent, so a static's address is its `T`'s address: the
/// host's trace reads `CLOCK` there (picobox-host/src/profile.rs).
#[repr(transparent)]
pub struct OneCpu<T>(pub T);

// SAFETY: there is one CPU, with no preemption and no interrupts, so no two
// threads ever reach a static at once. (`Unchecked` is `Sync` through its
// `OneCpu`.)
unsafe impl<T> Sync for OneCpu<T> {}

impl<T> core::ops::Deref for OneCpu<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

/// The other of the kernel's two kinds of static (the first is `OneCpu`).
/// It holds the containers, whose `get` hands out `&mut` under the rule
/// below, and what is shared behind an `Rc`: a process (shared by its
/// threads) and its address space (shared with vfork children). Handing
/// out `&mut` is safe because there is one CPU and no preemption, so
/// nothing else runs while a syscall uses it, and callers don't hold it
/// across calls that change what they use: no `&mut` from `get` is held
/// across a call that may `get` it again. Every `Unchecked::get` relies on
/// this. It is not a `RefCell`, because a page fault taken while a syscall
/// writes to the program needs the space the syscall may hold (`mincore`),
/// which a `RefCell` would refuse.
/// In Rust's terms, `core::cell::SyncUnsafeCell` with an unchecked `&mut` getter.
/// It is transparent, so a static's address is its `T`'s address: the
/// host's trace reads `TASKS` there (picobox-host/src/profile.rs).
#[repr(transparent)]
pub struct Unchecked<T>(OneCpu<core::cell::UnsafeCell<T>>);

impl<T> Unchecked<T> {
    pub const fn new(value: T) -> Self {
        Unchecked(OneCpu(core::cell::UnsafeCell::new(value)))
    }

    #[allow(clippy::mut_from_ref)]
    pub fn get(&self) -> &mut T {
        // SAFETY: `Unchecked`'s invariant (above).
        unsafe { &mut *self.0.get() }
    }
}

/// A syscall's result: a value or an errno.
pub type Result<T> = core::result::Result<T, u32>;

// ## Boot and the syscalls

/// Our init (picobox-init), a file of our layer over every image.
const INIT: &[u8] = b"/pbox-init";

extern "C" fn kmain() -> ! {
    arch::init();
    let (boot, control) = read_boot(hypercall::boot_block());
    time::catch_up_boot_time(boot.boot_time_ns); // both clocks are 0 until now
    // The first hypercall writes over the boot block, so CONTROL's first
    // bytes are copied out now; the heap needs only the direct map.
    let control = control.to_vec();
    // Set only after the copy, because a log line is a hypercall.
    hypercall::CALLS.logging.set(boot.console != 0);
    frame::init(boot.ram);
    // SAFETY: the image's metadata is at META, whole, and never written
    // while the run lasts.
    let meta = unsafe { picobox_image::meta::Meta::at(arch::phys(picobox_abi::META)) };
    fs::init(meta);
    pseudo::init_proc(&meta);
    net::init(control);
    // After fs::init: fd::init opens the root (`fs::tree_root`).
    task::init(fd::init());

    // Our init, pid 1, takes no arguments: CONTROL says what to run.
    let argv = alloc::vec![INIT.to_vec()];
    let loaded = exec::exec(INIT, argv, Vec::new()).expect("pbox-init missing or not executable");
    let (entry, sp) = loaded.expect("pbox-init's segments don't fit the address space");
    arch::enter_user(&Regs::new(entry, sp))
}

/// Called by arch.rs's `syscall_entry` for every syscall. If the syscall
/// had a fault absorbed (`user::absorb`), `user::absorbing` undoes it as
/// the syscall returns (when it is done, about to wait, or its process has
/// ended), before anything else runs, and the syscall fails with EFAULT.
extern "C" fn handle_syscall(regs: &mut Regs) {
    let ret = user::absorbing(regs.rax, || syscall(regs));
    sched::after_syscall(regs, ret);
}

/// The syscall `regs` asks for, by its number in rax.
fn syscall(regs: &mut Regs) -> Result<u64> {
    let nr = regs.rax as u32;
    let [a0, a1, a2, a3, a4, a5] = regs.args();
    const CWD: u64 = AT_FDCWD as u64;
    // x86-64's older calls sit beside the ones that replaced them.
    match nr {
        // The machine and time: time.rs's clocks, and pseudo.rs's answers about the system
        __NR_clock_gettime => time::clock_gettime(a0, a1),
        __NR_gettimeofday => time::gettimeofday(a0),
        __NR_time => time::time(a0),
        __NR_clock_getres => time::clock_getres(a1),
        __NR_getrandom => pseudo::getrandom(a0, a1),
        __NR_uname => pseudo::uname(a0),
        __NR_sysinfo => pseudo::sysinfo(a0),

        // Memory: mm.rs
        __NR_brk => mm::brk(a0),
        __NR_mmap => mm::mmap(a0, a1, a2, a3, a4, a5),
        __NR_munmap => mm::munmap(a0, a1),
        __NR_mremap => mm::mremap(a0, a1, a2, a3),
        __NR_mprotect => mm::mprotect(a0, a1, a2),
        __NR_madvise => mm::madvise(a0, a1, a2),
        __NR_mincore => mm::mincore(a0, a1, a2),
        __NR_msync => Ok(0), // nothing to persist

        // Processes: task.rs, exec.rs, sched.rs, signal.rs
        __NR_clone => task::clone(regs, a0 & task::CLONE_LEGACY_FLAGS, a1, a2, a3, a4),
        __NR_clone3 => task::clone3(regs, a0, a1),
        __NR_fork => task::clone(regs, SIGCHLD as u64, 0, 0, 0, 0),
        __NR_vfork => task::clone(regs, (CLONE_VM | CLONE_VFORK | SIGCHLD) as u64, 0, 0, 0, 0),
        __NR_execve => exec::execve(regs, a0, a1, a2),
        __NR_exit => task::exit(a0),
        __NR_exit_group => task::end_process(task::exited_with(a0)), // every thread
        __NR_wait4 => task::wait4(a0, a1, a2, a3),
        __NR_waitid => task::waitid(a0, a1, a2, a3, a4),
        __NR_set_tid_address => task::set_tid_address(a0),
        __NR_getpid => Ok(task::process().pid as u64),
        __NR_gettid => Ok(task::current().tid as u64),
        __NR_getppid => Ok(task::process().ppid as u64),
        __NR_getpgid => task::getpgid(a0),
        __NR_getpgrp => task::getpgid(0),
        // Only one session is kept (see setsid), so the process group stands
        // in for it.
        __NR_getsid => task::getpgid(a0),
        __NR_setpgid => task::setpgid(a0, a1),
        __NR_setsid => task::setsid(),
        __NR_arch_prctl => task::arch_prctl(&mut task::current().context, a0, a1),
        // PTRACE_TRACEME succeeds, as there is no tracer: anti-debugging
        // checks take its failure to mean a debugger. Tracing another
        // process isn't supported.
        __NR_ptrace if a0 == PTRACE_TRACEME as u64 => Ok(0),
        __NR_ptrace => Err(missing!(EPERM, "ptrace {a0}")),
        __NR_rseq => Err(missing!(ENOSYS, "rseq")), // glibc copes
        __NR_set_robust_list => Err(missing!(ENOSYS, "set_robust_list")), // glibc copes
        // A process's limits and usage, and its settings (root has every
        // capability already).
        __NR_prlimit64 => task::prlimit64(a1, a2, a3),
        __NR_getrlimit => task::prlimit64(a0, 0, a1),
        __NR_getrusage => task::getrusage(a1),
        __NR_prctl => task::prctl(a0, a1),
        __NR_capget => task::capget(a0, a1),
        __NR_capset => Ok(0),
        __NR_getuid => Ok(task::process().cred.ruid as u64),
        __NR_geteuid => Ok(task::process().cred.euid as u64),
        __NR_getgid => Ok(task::process().cred.rgid as u64),
        __NR_getegid => Ok(task::process().cred.egid as u64),
        __NR_getresuid => task::getresid(task::IdKind::User, [a0, a1, a2]),
        __NR_getresgid => task::getresid(task::IdKind::Group, [a0, a1, a2]),
        __NR_setuid => task::setid(task::IdKind::User, a0),
        __NR_setgid => task::setid(task::IdKind::Group, a0),
        __NR_setresuid => task::setresid(task::IdKind::User, [a0, a1, a2]),
        __NR_setresgid => task::setresid(task::IdKind::Group, [a0, a1, a2]),
        // No supplementary groups: getgroups gives none, and root's
        // setgroups keeps none (apt checks only that it is in no group but
        // its own).
        __NR_getgroups => Ok(0),
        __NR_setgroups if task::process().cred.euid == 0 => {
            missing!("supplementary groups (not kept)");
            Ok(0)
        }
        __NR_setgroups => Err(EPERM),
        __NR_futex => wait::futex(a0, a1, a2, a3, a4, a5),
        __NR_sched_yield => sched::sched_yield(),
        __NR_clock_nanosleep => sched::clock_nanosleep(a0, a1, a2),
        __NR_nanosleep => sched::clock_nanosleep(CLOCK_MONOTONIC as u64, 0, a0),
        __NR_setitimer => time::setitimer(task::process().pid, a0, a1, a2),
        __NR_alarm => time::alarm(task::process().pid, a0),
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

        // Files: file.rs, fs.rs, fd.rs, pipe.rs, poll.rs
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
        // With no flags and an explicit offset, these work as preadv and
        // pwritev. An offset of -1 (use the file's position) hasn't been
        // needed yet, so it is logged below.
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
        __NR_fallocate => Err(missing!(EOPNOTSUPP, "fallocate")),
        // flock is always granted (one environment, few contenders), there
        // is nothing to persist, and advice is only advice.
        __NR_flock | __NR_fsync | __NR_fdatasync | __NR_sync | __NR_fadvise64 => Ok(0),
        __NR_syncfs => fd::hold(a0).map(|_| 0),
        __NR_fstat => file::fstat(a0, a1),
        __NR_newfstatat => file::newfstatat(a0, a1, a2, a3),
        __NR_stat => file::newfstatat(CWD, a0, a1, 0),
        __NR_lstat => file::newfstatat(CWD, a0, a1, AT_SYMLINK_NOFOLLOW as u64),
        __NR_statx => file::statx(a0, a1, a2, a4),
        // There is one answer for every file system; the path or fd only
        // has to exist.
        __NR_statfs => fs::lookup_at(CWD, user::path(a0)?, true).and_then(|_| file::statfs(a1)),
        __NR_fstatfs => fd::hold(a0).and_then(|_| file::statfs(a1)),
        // Its flags are ignored. AT_EACCESS changes nothing, because no ids
        // are checked (glibc's eaccess asks for it); the others are logged.
        __NR_faccessat2 if a3 & !(AT_EACCESS as u64) != 0 => {
            missing!("faccessat2's flags {a3:#x}");
            file::faccessat(a0, a1, a2)
        }
        __NR_faccessat | __NR_faccessat2 => file::faccessat(a0, a1, a2),
        __NR_access => file::faccessat(CWD, a0, a1),
        __NR_readlinkat => fs::readlinkat(a0, a1, a2, a3),
        __NR_readlink => fs::readlinkat(CWD, a0, a1, a2),
        __NR_mkdirat => fs::mkdirat(a0, a1, a2),
        __NR_mkdir => fs::mkdirat(CWD, a0, a1),
        __NR_mknodat => fs::mknodat(a0, a1, a2),
        __NR_mknod => fs::mknodat(CWD, a0, a1),
        __NR_symlinkat => fs::symlinkat(a0, a1, a2),
        __NR_symlink => fs::symlinkat(a0, CWD, a1),
        __NR_linkat => fs::linkat(a0, a1, a2, a3, a4),
        __NR_link => fs::linkat(CWD, a0, CWD, a1, 0),
        __NR_unlinkat => fs::unlinkat(a0, a1, a2),
        __NR_unlink => fs::unlinkat(CWD, a0, 0),
        __NR_rmdir => fs::unlinkat(CWD, a0, AT_REMOVEDIR as u64),
        __NR_renameat2 => fs::renameat2(a0, a1, a2, a3, a4),
        __NR_renameat => fs::renameat2(a0, a1, a2, a3, 0),
        __NR_rename => fs::renameat2(CWD, a0, CWD, a1, 0),
        __NR_fchmod => fs::chmod(&fs::vnode_of_fd(a0)?, a1),
        __NR_fchmodat2 => fs::chmod(&fs::vnode_at(a0, a1, a3)?, a2),
        __NR_fchmodat => fs::chmod(&fs::vnode_at(a0, a1, 0)?, a2),
        __NR_chmod => fs::chmod(&fs::vnode_at(CWD, a0, 0)?, a1),
        __NR_fchown => fs::chown(&fs::vnode_of_fd(a0)?, a1, a2),
        __NR_fchownat => fs::chown(&fs::vnode_at(a0, a1, a4)?, a2, a3),
        __NR_chown => fs::chown(&fs::vnode_at(CWD, a0, 0)?, a1, a2),
        __NR_lchown => fs::chown(&fs::vnode_at(CWD, a0, AT_SYMLINK_NOFOLLOW as u64)?, a1, a2),
        __NR_utimensat => fs::utimensat(a0, a1, a2, a3),
        __NR_utimes => fs::utimes(a0, a1),
        // No extended attributes, as on a file system without them (shutil.copy2
        // lists, gets, and sets them, but never removes one).
        __NR_getxattr | __NR_lgetxattr | __NR_fgetxattr | __NR_listxattr | __NR_llistxattr
        | __NR_flistxattr | __NR_setxattr | __NR_lsetxattr | __NR_fsetxattr => Err(EOPNOTSUPP),
        __NR_close => fd::close(a0),
        // Its flags (CLOSE_RANGE_CLOEXEC, ...) aren't supported. Its
        // arguments are ints, so their registers' upper halves are ignored.
        __NR_close_range if a2 as u32 != 0 => Err(missing!(EINVAL, "close_range's flags")),
        __NR_close_range => {
            fd::close_range(a0 as u32, a1 as u32);
            Ok(0)
        }
        __NR_dup => fd::install(fd::hold(a0)?, 0, false),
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
        __NR_ppoll => poll::unmasked(time::timeout(a2).and_then(|t| poll::poll(a0, a1, t, a3))),
        __NR_poll => poll::poll(a0, a1, time::timeout_ms(a2), 0),
        __NR_pselect6 => {
            // Its sigmask argument is a struct: the sigset's address, then size.
            let set = if a5 == 0 { Ok(0) } else { user::read_struct::<u64>(a5) };
            let select = |set| poll::select(a0, [a1, a2, a3], time::timeout(a4)?, set);
            poll::unmasked(set.and_then(select))
        }
        __NR_select => poll::select(a0, [a1, a2, a3], time::timeval(a4)?, 0),
        __NR_epoll_create1 => poll::epoll_create1(a0),
        // glibc's nginx calls it (musl's wrapper calls epoll_create1); its
        // size is only a hint, but must be positive.
        __NR_epoll_create if (a0 as i32) <= 0 => Err(EINVAL),
        __NR_epoll_create => poll::epoll_create1(0),
        __NR_epoll_ctl => poll::epoll_ctl(a0, a1, a2, a3),
        __NR_epoll_pwait => poll::unmasked(poll::epoll_pwait(a0, a1, a2, time::timeout_ms(a3), a4)),
        __NR_epoll_wait => poll::epoll_pwait(a0, a1, a2, time::timeout_ms(a3), 0),
        __NR_eventfd2 => poll::eventfd2(a0, a1),
        __NR_inotify_init1 => poll::inotify_init1(a0),
        __NR_inotify_init => poll::inotify_init1(0),
        // Refused as when out of watches (max_user_watches).
        __NR_inotify_add_watch => Err(missing!(ENOSPC, "inotify watches (refused, ENOSPC)")),
        __NR_inotify_rm_watch => Err(EINVAL), // no watch to remove

        // The network: socket.rs
        __NR_socket => socket::socket(a0, a1, a2),
        __NR_socketpair => socket::socketpair(a0, a1, a3),
        __NR_bind => socket::bind(a0, a1, a2),
        __NR_listen => socket::listen(a0, a1),
        __NR_accept4 => socket::accept4(a0, a1, a2, a3),
        __NR_accept => socket::accept4(a0, a1, a2, 0),
        __NR_connect => socket::connect(a0, a1, a2),
        __NR_sendto => socket::sendto(a0, a1, a2, a3, a4, a5),
        __NR_recvfrom => socket::recvfrom(a0, a1, a2, a3, a4, a5),
        __NR_sendmsg => socket::sendmsg(a0, a1, a2),
        __NR_sendmmsg => socket::sendmmsg(a0, a1, a2 as u32, a3),
        __NR_recvmsg => socket::recvmsg(a0, a1, a2),
        __NR_shutdown => socket::shutdown(a0, a1),
        __NR_getsockname => socket::getsockname(a0, a1, a2),
        __NR_getpeername => socket::getpeername(a0, a1, a2),
        __NR_setsockopt => socket::setsockopt(a0, a1, a2, a3, a4),
        __NR_getsockopt => socket::getsockopt(a0, a1, a2, a3, a4),

        // Programs often try one and fall back.
        nr => Err(missing!(ENOSYS, "syscall {nr}")),
    }
}

// ## Exceptions

const DIVIDE_ERROR: u64 = 0;
const DEBUG: u64 = 1;
const INVALID_OPCODE: u64 = 6;
const STACK_SEGMENT: u64 = 12;
const GENERAL_PROTECTION: u64 = 13;
pub const PAGE_FAULT: u64 = 14;
/// x87 (#MF, with CR0.NE) and SSE (#XM, with CR4.OSXMMEXCPT) exceptions
/// a program unmasked (feenableexcept).
const X87_FPU: u64 = 16;
const SIMD_FP: u64 = 19;
/// A page fault's error code: the page was present (a protection fault);
/// the access was a write.
const PF_PROT: u64 = 1 << 0;
const PF_WRITE: u64 = 1 << 1;
/// rdtsc and rdtscp, which fault in user mode (CR4.TSD) and are emulated;
/// rdtscp also gives the CPU's number in ecx.
const RDTSC: [u8; 2] = [0x0f, 0x31];
const RDTSCP: [u8; 3] = [0x0f, 0x01, 0xf9];
/// int 0x80, Linux's 32-bit syscall entry, a general-protection fault here.
const INT_80: [u8; 2] = [0xcd, 0x80];

extern "C" fn handle_exception(regs: &mut Regs) {
    let cr2: u64;
    // SAFETY: reads a register (the faulting address), no memory.
    unsafe { core::arch::asm!("mov {}, cr2", out(reg) cr2) };
    // A fault in the program's half that `page_fault` refuses is absorbed
    // (`user::absorb`) if it came during a syscall (the fault is then the
    // kernel's, as no program code runs during one) or `user::on_its_own`.
    let write = regs.error & PF_WRITE != 0;
    let paged = (regs.vector == PAGE_FAULT).then(|| mm::page_fault(cr2, write));
    // RAM can't hold the page. In a syscall, which can't be abandoned half
    // done, the run ends; otherwise the process is killed below (and pid
    // 1's end is the run's end), with the log saying why.
    if paged == Some(Err(Fault::OutOfMemory)) {
        if !regs.in_user_mode() {
            frame::out_of_memory();
        }
        log!("out of memory: pid {} killed", task::process().pid);
    }
    let absorbed = matches!(paged, Some(Err(_))) && user::absorb(cr2);
    if paged == Some(Ok(())) || absorbed {
        return;
    }
    if regs.in_user_mode() {
        // rdtsc and rdtscp in user mode fault (CR4.TSD); they read virtual
        // time instead. glibc's ld.so uses rdtsc at startup. An int 0x80
        // faults too, and is logged.
        if regs.vector == GENERAL_PROTECTION {
            // The faulting instruction's bytes; both instructions answer in
            // edx:eax, and the program goes on after it.
            let code = user::read_if_mapped::<[u8; 3]>(regs.rip).unwrap_or_default();
            let len = if code.starts_with(&RDTSC) {
                RDTSC.len()
            } else if code == RDTSCP {
                regs.rcx = 0; // TSC_AUX: CPU 0
                RDTSCP.len()
            } else {
                0
            };
            if len > 0 {
                let ns = time::tsc();
                regs.rax = ns & 0xffff_ffff;
                regs.rdx = ns >> 32;
                regs.rip += len as u64;
                return sched::after_rdtsc(regs);
            }
            if code.starts_with(&INT_80) {
                missing!("int 0x80 from 64-bit code (SIGSEGV)");
            }
        }
        // Other faults in the program are signals: its handler runs (the JVM
        // reads address 0 for its null checks), or the process ends.
        let signal = match regs.vector {
            DIVIDE_ERROR => Some((SIGFPE, FPE_INTDIV, regs.rip)),
            // Linux's code names the first unmasked flag; "unknown" is enough
            // for a program that unmasked one.
            X87_FPU | SIMD_FP => Some((SIGFPE, FPE_FLTUNK, regs.rip)),
            DEBUG => Some((SIGTRAP, TRAP_TRACE, regs.rip)), // the trap flag (popf, sigreturn)
            arch::BREAKPOINT => Some((SIGTRAP, SI_KERNEL, 0)), // int3: Linux's code and address
            INVALID_OPCODE => {
                // Logged: RDRAND, which Intel's KVM traps, must not pass unnoticed.
                missing!("an undefined instruction (SIGILL)");
                Some((SIGILL, ILL_ILLOPN, regs.rip))
            }
            STACK_SEGMENT => Some((SIGBUS, SI_KERNEL, 0)), // a stack pointer not canonical
            GENERAL_PROTECTION => Some((SIGSEGV, SI_KERNEL, 0)),
            PAGE_FAULT if paged == Some(Err(Fault::Bus)) => Some((SIGBUS, BUS_ADRERR, cr2)),
            PAGE_FAULT if paged == Some(Err(Fault::OutOfMemory)) => Some((SIGKILL, SI_KERNEL, 0)),
            PAGE_FAULT if regs.error & PF_PROT == 0 => Some((SIGSEGV, SEGV_MAPERR, cr2)),
            PAGE_FAULT => Some((SIGSEGV, SEGV_ACCERR, cr2)),
            _ => None,
        };
        if let Some((sig, code, addr)) = signal {
            return signal::fault(sig, code, addr, regs);
        }
    }
    let mode = if regs.in_user_mode() { "user" } else { "kernel" };
    panic!(
        "exception {} in {mode} mode at rip={:#x}, error code {:#x}, cr2={cr2:#x}",
        regs.vector, regs.rip, regs.error
    );
}
