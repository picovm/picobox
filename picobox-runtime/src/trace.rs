//! A line per syscall, traced from outside the guest (`pbox run --trace`,
//! `pbox replay --trace`): the VMM stops the guest where the kernel
//! dispatches a syscall (`handle_syscall`, its frame of registers in rdi)
//! and where it returns (the address on the stack at entry), and reads
//! what the line says from guest memory. The kernel runs unmodified and
//! no instruction is added: a traced run is the run, its journal the same.
//! The addresses are the kernel's symbols, found when it is built
//! (build.rs). And where a failed run's guest was (`report`).
//! docs/running.md has the line, docs/vmm.md the report.

use kvm_bindings::{KVM_GUESTDBG_ENABLE, KVM_GUESTDBG_USE_HW_BP, kvm_guest_debug};
use picobox_abi::*;
use picobox_vmm::Vm;
use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};

/// The word of guest `memory` (the `Vm`'s `guest_bytes`) at the kernel address
/// `addr` (KERNEL_VIRT maps physical 0: the kernel's image and stack), or
/// None where it isn't all in it: a taken-over kernel's registers can hold
/// any address.
fn kernel_word(memory: &[u8], addr: u64) -> Option<u64> {
    let offset = usize::try_from(addr.checked_sub(KERNEL_VIRT)?).ok()?;
    let word = memory.get(offset..)?.first_chunk()?;
    Some(u64::from_le_bytes(*word))
}

// From build.rs: the kernel's symbols in its half by address,
// `KERNEL_SYMBOLS`, so a panic's report names its functions with no file
// or tool beside the binary; and where these probes are:
// - `HANDLE_SYSCALL`, where the kernel dispatches a syscall;
// - `MONOTONIC_NS`, its `time::CLOCK`, whose first word is time since boot;
// - `TASKS`, whose first word is the running thread's slot;
// - `RESCHEDULE`, where it switches threads.
include!(concat!(env!("OUT_DIR"), "/picobox-kernel.symbols.rs"));
/// The words of the kernel's `Regs` (arch.rs), which handle_syscall gets,
/// by their places: those a line shows.
const RAX: u64 = 0;
const RDX: u64 = 3;
const RSI: u64 = 4;
const RDI: u64 = 5;
const RIP: u64 = 17;

/// The numbers x86-64's syscalls take, and some to spare.
const NUMBERS: usize = 470;

/// The names' array: each `__NR_*` constant's name, past its prefix, at
/// the constant's value.
macro_rules! names {
    ($($nr:ident),* $(,)?) => {{
        let mut names = [""; NUMBERS];
        $(names[linux_raw_sys::general::$nr as usize] = past_nr(stringify!($nr));)*
        names
    }};
}

/// x86-64's syscall names at their numbers, empty where a number has
/// none, each placed by linux-raw-sys's constant, so a name can't sit at
/// the wrong number. (Writing `read` for `__NR_read` would take joining
/// identifiers, which stable macros can't.)
#[rustfmt::skip]
const NAMES: [&str; NUMBERS] = names![
    __NR_read, __NR_write, __NR_open, __NR_close, __NR_stat, __NR_fstat, __NR_lstat, __NR_poll,
    __NR_lseek, __NR_mmap, __NR_mprotect, __NR_munmap, __NR_brk, __NR_rt_sigaction,
    __NR_rt_sigprocmask, __NR_rt_sigreturn, __NR_ioctl, __NR_pread64, __NR_pwrite64, __NR_readv,
    __NR_writev, __NR_access, __NR_pipe, __NR_select, __NR_sched_yield, __NR_mremap, __NR_msync,
    __NR_mincore, __NR_madvise, __NR_shmget, __NR_shmat, __NR_shmctl, __NR_dup, __NR_dup2,
    __NR_pause, __NR_nanosleep, __NR_getitimer, __NR_alarm, __NR_setitimer, __NR_getpid,
    __NR_sendfile, __NR_socket, __NR_connect, __NR_accept, __NR_sendto, __NR_recvfrom,
    __NR_sendmsg, __NR_recvmsg, __NR_shutdown, __NR_bind, __NR_listen, __NR_getsockname,
    __NR_getpeername, __NR_socketpair, __NR_setsockopt, __NR_getsockopt, __NR_clone, __NR_fork,
    __NR_vfork, __NR_execve, __NR_exit, __NR_wait4, __NR_kill, __NR_uname, __NR_semget,
    __NR_semop, __NR_semctl, __NR_shmdt, __NR_msgget, __NR_msgsnd, __NR_msgrcv, __NR_msgctl,
    __NR_fcntl, __NR_flock, __NR_fsync, __NR_fdatasync, __NR_truncate, __NR_ftruncate,
    __NR_getdents, __NR_getcwd, __NR_chdir, __NR_fchdir, __NR_rename, __NR_mkdir, __NR_rmdir,
    __NR_creat, __NR_link, __NR_unlink, __NR_symlink, __NR_readlink, __NR_chmod, __NR_fchmod,
    __NR_chown, __NR_fchown, __NR_lchown, __NR_umask, __NR_gettimeofday, __NR_getrlimit,
    __NR_getrusage, __NR_sysinfo, __NR_times, __NR_ptrace, __NR_getuid, __NR_syslog, __NR_getgid,
    __NR_setuid, __NR_setgid, __NR_geteuid, __NR_getegid, __NR_setpgid, __NR_getppid,
    __NR_getpgrp, __NR_setsid, __NR_setreuid, __NR_setregid, __NR_getgroups, __NR_setgroups,
    __NR_setresuid, __NR_getresuid, __NR_setresgid, __NR_getresgid, __NR_getpgid, __NR_setfsuid,
    __NR_setfsgid, __NR_getsid, __NR_capget, __NR_capset, __NR_rt_sigpending,
    __NR_rt_sigtimedwait, __NR_rt_sigqueueinfo, __NR_rt_sigsuspend, __NR_sigaltstack, __NR_utime,
    __NR_mknod, __NR_uselib, __NR_personality, __NR_ustat, __NR_statfs, __NR_fstatfs, __NR_sysfs,
    __NR_getpriority, __NR_setpriority, __NR_sched_setparam, __NR_sched_getparam,
    __NR_sched_setscheduler, __NR_sched_getscheduler, __NR_sched_get_priority_max,
    __NR_sched_get_priority_min, __NR_sched_rr_get_interval, __NR_mlock, __NR_munlock,
    __NR_mlockall, __NR_munlockall, __NR_vhangup, __NR_modify_ldt, __NR_pivot_root, __NR__sysctl,
    __NR_prctl, __NR_arch_prctl, __NR_adjtimex, __NR_setrlimit, __NR_chroot, __NR_sync, __NR_acct,
    __NR_settimeofday, __NR_mount, __NR_umount2, __NR_swapon, __NR_swapoff, __NR_reboot,
    __NR_sethostname, __NR_setdomainname, __NR_iopl, __NR_ioperm, __NR_create_module,
    __NR_init_module, __NR_delete_module, __NR_get_kernel_syms, __NR_query_module, __NR_quotactl,
    __NR_nfsservctl, __NR_getpmsg, __NR_putpmsg, __NR_afs_syscall, __NR_tuxcall, __NR_security,
    __NR_gettid, __NR_readahead, __NR_setxattr, __NR_lsetxattr, __NR_fsetxattr, __NR_getxattr,
    __NR_lgetxattr, __NR_fgetxattr, __NR_listxattr, __NR_llistxattr, __NR_flistxattr,
    __NR_removexattr, __NR_lremovexattr, __NR_fremovexattr, __NR_tkill, __NR_time, __NR_futex,
    __NR_sched_setaffinity, __NR_sched_getaffinity, __NR_set_thread_area, __NR_io_setup,
    __NR_io_destroy, __NR_io_getevents, __NR_io_submit, __NR_io_cancel, __NR_get_thread_area,
    __NR_lookup_dcookie, __NR_epoll_create, __NR_epoll_ctl_old, __NR_epoll_wait_old,
    __NR_remap_file_pages, __NR_getdents64, __NR_set_tid_address, __NR_restart_syscall,
    __NR_semtimedop, __NR_fadvise64, __NR_timer_create, __NR_timer_settime, __NR_timer_gettime,
    __NR_timer_getoverrun, __NR_timer_delete, __NR_clock_settime, __NR_clock_gettime,
    __NR_clock_getres, __NR_clock_nanosleep, __NR_exit_group, __NR_epoll_wait, __NR_epoll_ctl,
    __NR_tgkill, __NR_utimes, __NR_vserver, __NR_mbind, __NR_set_mempolicy, __NR_get_mempolicy,
    __NR_mq_open, __NR_mq_unlink, __NR_mq_timedsend, __NR_mq_timedreceive, __NR_mq_notify,
    __NR_mq_getsetattr, __NR_kexec_load, __NR_waitid, __NR_add_key, __NR_request_key, __NR_keyctl,
    __NR_ioprio_set, __NR_ioprio_get, __NR_inotify_init, __NR_inotify_add_watch,
    __NR_inotify_rm_watch, __NR_migrate_pages, __NR_openat, __NR_mkdirat, __NR_mknodat,
    __NR_fchownat, __NR_futimesat, __NR_newfstatat, __NR_unlinkat, __NR_renameat, __NR_linkat,
    __NR_symlinkat, __NR_readlinkat, __NR_fchmodat, __NR_faccessat, __NR_pselect6, __NR_ppoll,
    __NR_unshare, __NR_set_robust_list, __NR_get_robust_list, __NR_splice, __NR_tee,
    __NR_sync_file_range, __NR_vmsplice, __NR_move_pages, __NR_utimensat, __NR_epoll_pwait,
    __NR_signalfd, __NR_timerfd_create, __NR_eventfd, __NR_fallocate, __NR_timerfd_settime,
    __NR_timerfd_gettime, __NR_accept4, __NR_signalfd4, __NR_eventfd2, __NR_epoll_create1,
    __NR_dup3, __NR_pipe2, __NR_inotify_init1, __NR_preadv, __NR_pwritev, __NR_rt_tgsigqueueinfo,
    __NR_perf_event_open, __NR_recvmmsg, __NR_fanotify_init, __NR_fanotify_mark, __NR_prlimit64,
    __NR_name_to_handle_at, __NR_open_by_handle_at, __NR_clock_adjtime, __NR_syncfs,
    __NR_sendmmsg, __NR_setns, __NR_getcpu, __NR_process_vm_readv, __NR_process_vm_writev,
    __NR_kcmp, __NR_finit_module, __NR_sched_setattr, __NR_sched_getattr, __NR_renameat2,
    __NR_seccomp, __NR_getrandom, __NR_memfd_create, __NR_kexec_file_load, __NR_bpf,
    __NR_execveat, __NR_userfaultfd, __NR_membarrier, __NR_mlock2, __NR_copy_file_range,
    __NR_preadv2, __NR_pwritev2, __NR_pkey_mprotect, __NR_pkey_alloc, __NR_pkey_free, __NR_statx,
    __NR_io_pgetevents, __NR_rseq, __NR_uretprobe, __NR_pidfd_send_signal, __NR_io_uring_setup,
    __NR_io_uring_enter, __NR_io_uring_register, __NR_open_tree, __NR_move_mount, __NR_fsopen,
    __NR_fsconfig, __NR_fsmount, __NR_fspick, __NR_pidfd_open, __NR_clone3, __NR_close_range,
    __NR_openat2, __NR_pidfd_getfd, __NR_faccessat2, __NR_process_madvise, __NR_epoll_pwait2,
    __NR_mount_setattr, __NR_quotactl_fd, __NR_landlock_create_ruleset, __NR_landlock_add_rule,
    __NR_landlock_restrict_self, __NR_memfd_secret, __NR_process_mrelease, __NR_futex_waitv,
    __NR_set_mempolicy_home_node, __NR_cachestat, __NR_fchmodat2, __NR_map_shadow_stack,
    __NR_futex_wake, __NR_futex_wait, __NR_futex_requeue, __NR_statmount, __NR_listmount,
    __NR_lsm_get_self_attr, __NR_lsm_set_self_attr, __NR_lsm_list_modules, __NR_mseal,
    __NR_setxattrat, __NR_getxattrat, __NR_listxattrat, __NR_removexattrat, __NR_open_tree_attr,
    __NR_file_getattr, __NR_file_setattr,
];

const fn past_nr(constant: &'static str) -> &'static str {
    constant.split_at("__NR_".len()).1
}

/// A syscall's name, or its number where it has none.
pub(crate) fn name(nr: u64) -> String {
    match NAMES.get(nr as usize) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => nr.to_string(),
    }
}

/// A trace under way (`picobox_runtime::run_with`'s): a line to `out` for
/// each syscall: the journal's index at its entry (`pbox replay --at` it
/// stops just before it), virtual time (ns), the thread (its slot in the
/// kernel's table), the name, the first three arguments, the result (an
/// errno negative; "wait" if it must wait, each retry a line of its own),
/// and the guest's instructions from entry to there ("ins": the kernel's
/// work for it, and in a switch the next thread's too).
///
/// A line is written where the syscall is over and its thread goes on
/// (`handle_syscall`'s return), or, if the kernel switches threads first,
/// where it does (`reschedule`, given the frame of the thread that leaves):
/// the result is in that frame either way. What the registers point at
/// outside the kernel's memory costs its line, nothing else.
pub(crate) struct Trace<'a> {
    pending: Option<Entry>,
    instructions: File,
    out: &'a mut dyn Write,
}

impl<'a> Trace<'a> {
    /// Trace `vm` from now on, to `out`: its probe armed.
    pub fn start(vm: &Vm, out: &'a mut dyn Write) -> io::Result<Self> {
        probe(vm, &[HANDLE_SYSCALL])?;
        let instructions = counter()?;
        Ok(Trace { pending: None, instructions, out })
    }

    /// `vm` stopped at the probe `at` (`debugged`'s), at the journal's
    /// `index`: a syscall's entry, its return, or a switch, where its
    /// line is written; its instruction runs on resuming (RF).
    pub(crate) fn hit(&mut self, vm: &Vm, at: u64, index: usize) -> Result<(), Box<dyn Error>> {
        let mut regs = vm.vcpu.get_regs()?;
        regs.rflags |= RFLAGS_RF;
        vm.vcpu.set_regs(&regs)?;
        let instructions = count(&self.instructions)?;
        if at == HANDLE_SYSCALL {
            self.pending = entry(vm, regs.rdi, index, instructions);
            let returns = if self.pending.is_some() { word(vm, regs.rsp) } else { None };
            match returns {
                Some(returns) => probe(vm, &[HANDLE_SYSCALL, returns, RESCHEDULE])?,
                None => probe(vm, &[HANDLE_SYSCALL])?,
            }
            return Ok(());
        }
        // The return, or a switch: the frame is rsp's once handle_syscall has
        // returned, and reschedule's argument at a switch.
        let frame = if at == RESCHEDULE { regs.rdi } else { regs.rsp };
        probe(vm, &[HANDLE_SYSCALL])?;
        let Some(entry) = self.pending.take() else { return Ok(()) };
        let spent = instructions - entry.instructions;
        if let Some(line) = line(vm, &entry, frame, spent) {
            writeln!(self.out, "{line}")?;
        }
        Ok(())
    }
}

/// A syscall in flight: the journal's index and the guest's
/// instructions at its entry, its thread, where its instruction was, and
/// what it asked.
struct Entry {
    index: usize,
    instructions: u64,
    thread: u64,
    rip: u64,
    nr: u64,
    args: [u64; 3],
}

/// What `counter` counted so far.
fn count(mut counter: &File) -> io::Result<u64> {
    let mut count = [0; 8];
    counter.read_exact(&mut count)?;
    Ok(u64::from_le_bytes(count))
}

/// The kernel's word at `at` in `vm`, if there is one (`kernel_word`): a
/// taken-over kernel could have the registers say anything.
fn word(vm: &Vm, at: u64) -> Option<u64> {
    kernel_word(vm.memory.guest_bytes(), at)
}

/// The word `i` of the `Regs` frame at `frame`.
fn reg(vm: &Vm, frame: u64, i: u64) -> Option<u64> {
    word(vm, frame.wrapping_add(8 * i))
}

/// The syscall the frame at `frame`, `handle_syscall`'s, asks for, at the
/// journal's `index` and the guest's `instructions`.
fn entry(vm: &Vm, frame: u64, index: usize, instructions: u64) -> Option<Entry> {
    let reg = |i| reg(vm, frame, i);
    let args = [reg(RDI)?, reg(RSI)?, reg(RDX)?];
    let (thread, rip, nr) = (word(vm, TASKS)?, reg(RIP)?, reg(RAX)?);
    Some(Entry { index, instructions, thread, rip, nr, args })
}

/// `entry`'s line, its result in the frame at `frame`, `spent` guest
/// instructions after its entry.
fn line(vm: &Vm, entry: &Entry, frame: u64, spent: u64) -> Option<String> {
    let Entry { index, thread, rip, nr, args: [a0, a1, a2], .. } = *entry;
    let result = reg(vm, frame, RAX)? as i64;
    let result = match result {
        // A syscall that waits is retried: its rip is put back to its syscall.
        _ if reg(vm, frame, RIP)? == rip.wrapping_sub(2) => "wait".to_string(),
        -4095..=-1 => result.to_string(),
        _ => format!("{result:#x}"),
    };
    let time = word(vm, MONOTONIC_NS)?;
    let name = name(nr);
    Some(format!("{index} {time} {thread} {name} {a0:#x} {a1:#x} {a2:#x} = {result} ins {spent}"))
}

/// A symbol of the kernel: its address, its size, and its name.
struct Symbol {
    addr: u64,
    size: u64,
    name: &'static str,
}

/// The name of the kernel function `addr` is in: the nearest symbol at
/// or before it, if it reaches it.
fn function(addr: u64) -> Option<&'static str> {
    let before = &KERNEL_SYMBOLS[..KERNEL_SYMBOLS.partition_point(|s| s.addr <= addr)];
    let covering = before.last().filter(|s| addr - s.addr < s.size);
    covering.map(|s| s.name)
}

/// A counter of this thread's guest instructions (perf's `instructions:G`),
/// a read giving the count.
fn counter() -> io::Result<File> {
    let count_alone = 0;
    open(PERF_COUNT_HW_INSTRUCTIONS, count_alone, None)
}

pub(crate) const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
pub(crate) const PERF_COUNT_HW_BRANCH_INSTRUCTIONS: u64 = 4;

/// perf_event_open of this thread's guest `event` (a hardware one), a read
/// giving `read_format`'s fields; a member of `leader`'s group if given.
pub(crate) fn open(event: u64, read_format: u64, leader: Option<&File>) -> io::Result<File> {
    const ATTR_SIZE: u64 = 64; // the first version of perf_event_attr: its words below
    const EXCLUDE_HOST: u64 = 1 << 19;
    const PERF_FLAG_FD_CLOEXEC: u64 = 1 << 3;
    const PERF_TYPE_HARDWARE: u64 = 0;
    let attr: [u64; 8] = [
        PERF_TYPE_HARDWARE | ATTR_SIZE << 32,
        event,
        0, // sample_period: never overflowing
        0, // sample_type: nothing recorded
        read_format,
        EXCLUDE_HOST,
        0, // wakeup_events and bp_type: no signal
        0, // bp_addr: no breakpoint
    ];
    let (this_thread, any_cpu) = (0, -1);
    let group = leader.map_or(-1, AsRawFd::as_raw_fd);
    // SAFETY: the kernel reads `attr`'s 64 bytes, the size it names.
    let fd = unsafe {
        let flags = PERF_FLAG_FD_CLOEXEC;
        libc::syscall(libc::SYS_perf_event_open, &attr, this_thread, any_cpu, group, flags)
    } as i32;
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd, owned by nothing else.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Where the guest is, for a kernel's panic or a run's error: `vm`'s
/// registers, the kernel function its rip is in, and the word at its
/// stack's top and where that is (a return address, in a function with no
/// frame of its own), named by the symbols pbox embeds. No walk up the
/// stack: the release kernel has no frame pointers.
pub fn report(vm: &Vm) -> io::Result<String> {
    let regs = vm.vcpu.get_regs()?;
    let name = |at| function(at).unwrap_or("?");
    let mut report = format!("{regs:#x?}\nrip {:#x} is in {}\n", regs.rip, name(regs.rip));
    if let Some(top) = word(vm, regs.rsp) {
        report += &format!("the stack's top word {top:#x} is in {}\n", name(top));
    }
    Ok(report)
}

// ## The vCPU's probes, through the `Vm`'s `vcpu`: no guest call reaches them

/// Stop `Vm::run` (`Ran::Debug`) before the guest runs any instruction at
/// `addrs` (up to four: the CPU's breakpoint registers), with no change
/// to what the guest does: a probe's exit runs no guest instruction.
pub fn probe(vm: &Vm, addrs: &[u64]) -> io::Result<()> {
    let mut debug = kvm_guest_debug {
        control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP,
        ..Default::default()
    };
    for (i, addr) in addrs.iter().enumerate() {
        debug.arch.debugreg[i] = *addr;
        debug.arch.debugreg[7] |= 1 << (2 * i); // enabled, to run (RW and LEN 0)
    }
    Ok(vm.vcpu.set_guest_debug(&debug)?)
}

/// A debug exit (`Ran::Debug`) at `pc`: a probe's, its address returned
/// for the caller to handle (`Trace::hit`, which runs on past it); or else
/// a program's own (its trap flag's: with probes armed KVM sends every #DB
/// to the VMM), the guest's, so back to it, and None.
pub(crate) fn debugged(vm: &Vm, pc: u64, dr6: u64) -> io::Result<Option<u64>> {
    if dr6 & DR6_BREAKPOINTS != 0 {
        return Ok(Some(pc));
    }
    let mut events = vm.vcpu.get_vcpu_events()?;
    events.exception.injected = 1;
    events.exception.nr = DEBUG_VECTOR;
    events.exception.has_error_code = 0;
    vm.vcpu.set_vcpu_events(&events)?;
    Ok(None)
}

/// RFLAGS' resume flag: the instruction at rip runs without its breakpoint.
const RFLAGS_RF: u64 = 1 << 16;
/// The debug exception's vector.
const DEBUG_VECTOR: u8 = 1;
/// DR6's B0 to B3: which breakpoint register's address the guest reached.
const DR6_BREAKPOINTS: u64 = 0xf;

#[cfg(test)]
mod tests {
    use super::*;

    /// A kernel address's word is in memory or None, whatever the
    /// address, however it wraps.
    #[test]
    fn a_kernel_word_stays_in_memory() {
        let memory: Vec<u8> = (0..64).collect();
        let at = |offset: u64| KERNEL_VIRT.wrapping_add(offset);
        let word = |from: usize| u64::from_le_bytes(memory[from..][..8].try_into().unwrap());
        assert_eq!(kernel_word(&memory, at(0)), Some(word(0)));
        assert_eq!(kernel_word(&memory, at(56)), Some(word(56)));
        let outside = [at(57), at(64), at(1 << 40), 0, KERNEL_VIRT - 1, u64::MAX];
        let wrapping = [at(u64::MAX - 3), at(u64::MAX)];
        for addr in outside.into_iter().chain(wrapping) {
            assert_eq!(kernel_word(&memory, addr), None, "{addr:#x}");
        }
    }

    /// A syscall's name is linux-raw-sys's at its number, and a number with
    /// none (a gap, or past the last) is itself.
    #[test]
    fn a_syscall_is_named_by_its_number() {
        use linux_raw_sys::general::*;
        let named = [(__NR_read, "read"), (__NR_getppid, "getppid"), (__NR_clone3, "clone3")];
        for (nr, expected) in named.into_iter().chain([(__NR_file_setattr, "file_setattr")]) {
            assert_eq!(name(nr.into()), expected);
        }
        assert_eq!((name(400), name(470)), ("400".to_string(), "470".to_string()));
    }

    /// The embedded symbols name the kernel's functions: a probe's
    /// address its own, an address inside a function that function (by
    /// its size), the naked asm of `syscall_entry` too; none below the
    /// kernel or past its last symbol.
    #[test]
    fn the_embedded_symbols_name_functions() {
        assert_eq!(function(HANDLE_SYSCALL), Some("picobox_kernel::handle_syscall"));
        assert_eq!(function(HANDLE_SYSCALL + 1), Some("picobox_kernel::handle_syscall"));
        let entry = "picobox_kernel::arch::syscall_entry";
        let at = KERNEL_SYMBOLS.iter().find(|s| s.name == entry).unwrap().addr;
        assert_eq!(function(at + 4), Some(entry));
        assert_eq!(function(KERNEL_VIRT - 1), None);
        let last = KERNEL_SYMBOLS.last().unwrap();
        assert_eq!(function(last.addr + last.size), None);
    }
}
