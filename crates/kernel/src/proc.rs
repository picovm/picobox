//! Processes and threads (scheduling them is sched.rs's), and whom a
//! process acts as.
//!
//! A `Process` is what its threads share: its pid (its first thread's
//! tid), parent, group, handlers, alarm timer, address space, and files,
//! and its exit status. A `Thread` is its own registers, signal mask, and
//! where it is (`Run`): ready, blocked, waiting, woken, or exited.

use crate::arch::{FpuState, TrapFrame};
use crate::fs::Node;
use crate::sched::{Name, Run, alarms_changed, futex_at, futex_wake, notify, unpark};
use crate::signal::{self, AltStack, ChildExit, SigActions};
use crate::{BLOCK, Global, Result, fd, mm, vmm};
use alloc::rc::Rc;
use alloc::vec::Vec;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::ucred;

/// What a process's threads share (Linux's signal_struct and sighand, and
/// the mm and files its threads point to).
#[derive(Default)]
pub(crate) struct Process {
    pub(crate) pid: u32,
    ppid: u32,
    /// Its group (kill(-pgid)).
    pub(crate) pgid: u32,
    pub(crate) actions: SigActions,
    /// Its real-time timer (setitimer's ITIMER_REAL, alarm): when it fires,
    /// in virtual time, once. A fork's child has none; exec keeps it.
    pub(crate) alarm: Option<u64>,
    /// Its wait status, once it has exited: a zombie until waited for.
    pub(crate) exit: Option<u32>,
    /// Its address space (a vfork child shares its parent's) and files;
    /// None once it exits.
    pub(crate) mm: Option<mm::SpaceRef>,
    files: Option<fd::Files>,
    /// Whom it acts as: its threads' (glibc and musl change every thread's
    /// at once, which Linux keeps per thread).
    pub(crate) ids: Ids,
}

type ProcessRef = Rc<Global<Process>>;

pub(crate) struct Thread {
    pub(crate) tid: u32,
    pub(crate) process: ProcessRef,
    pub(crate) run: Run,
    /// Zeroed and woken at exit (set_tid_address, CLONE_CHILD_CLEARTID).
    clear_tid: u64,
    /// Where to write its tid when it first runs (CLONE_CHILD_SETTID): then
    /// it runs in its own memory, a fork's copy or not.
    pub(crate) set_tid: u64,
    /// Its alternate signal stack (stack_t), kept for when signals come.
    pub(crate) sigaltstack: AltStack,
    /// Signals it blocks, and those waiting for it, a bit per signal.
    pub(crate) sigmask: u64,
    pub(crate) pending: u64,
    /// For a SIGCHLD waiting: the child that exited.
    pub(crate) child: ChildExit,
    /// The mask before rt_sigsuspend, for the handler it ends in to restore.
    pub(crate) suspend_mask: Option<u64>,
    /// What its syscall found not ready, host channels and POLL* events:
    /// while it is blocked, what it waits on (`outbound::wait`). Cleared
    /// as each try of a syscall starts, so it keeps its room.
    pub(crate) awaits: Vec<(u32, u32)>,
    /// The keys of the objects its syscall found not ready (`sched::key`),
    /// cleared with `awaits`: while it is blocked, what it waits on (0:
    /// unknown, anything).
    pub(crate) waits: u64,
    pub(crate) frame: TrapFrame,
    pub(crate) fpu: FpuState,
}

/// A wait status: the signal that killed the process in its low bits, or
/// else its exit code above them.
const TERMSIG: u32 = 0x7f;
const EXIT_SHIFT: u32 = 8;

impl Thread {
    fn new(tid: u32, process: ProcessRef) -> Thread {
        Thread {
            tid,
            process,
            run: Run::Ready,
            clear_tid: 0,
            set_tid: 0,
            sigaltstack: AltStack::default(),
            sigmask: 0,
            pending: 0,
            child: ChildExit::default(),
            suspend_mask: None,
            awaits: Vec::new(),
            waits: 0,
            frame: TrapFrame::default(),
            fpu: FpuState::default(),
        }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.process.get().pid
    }

    pub(crate) fn live(&self) -> bool {
        self.run != Run::Exited
    }
}

/// Every thread and process, and the scheduler's state.
pub(crate) struct Tasks {
    pub(crate) threads: Vec<Thread>,
    /// Every process, live or a zombie, in the order they were made.
    processes: Vec<ProcessRef>,
    /// The running thread's index in `threads`.
    pub(crate) current: usize,
    next_tid: u32,
    /// Bumped by anything that may unblock a thread (`notify`).
    pub(crate) events: u64,
    /// The running thread gave the CPU away (sched_yield): others go first.
    pub(crate) yielded: bool,
    /// Syscalls since the running thread was switched to (see `SLICE`).
    pub(crate) syscalls: u32,
    /// No thread's wait ends before this (`wait_as`; u64::MAX: none waits),
    /// so a syscall looks for one only once it has passed.
    pub(crate) soonest: u64,
    /// The earliest process's alarm (`alarms_changed`).
    pub(crate) alarm: Option<u64>,
}

pub(crate) static TASKS: Global<Tasks> = Global::new(Tasks {
    threads: Vec::new(),
    processes: Vec::new(),
    current: 0,
    next_tid: 2,
    events: 0,
    yielded: false,
    syscalls: 0,
    soonest: u64::MAX,
    alarm: None,
});

/// The first process, pid 1, is the one running at boot.
/// Its space comes with the program it execs.
pub fn init(files: fd::Files) {
    let first = Process { pid: 1, pgid: 1, files: Some(files), ..Default::default() };
    let first = Rc::new(Global::new(first));
    let tasks = TASKS.get();
    tasks.processes.push(first.clone());
    tasks.threads.push(Thread::new(1, first));
}

/// Whether pid 1 is there yet: the boot's lookups (fs's, dev's, and
/// procfs's init) come before it, and an absolute symlink on their way
/// (some images' /dev/shm) is followed from `fd::root_dir`, which then has
/// no process to ask.
pub fn started() -> bool {
    !TASKS.get().threads.is_empty()
}

/// The current thread's `awaits`.
pub fn awaits() -> &'static mut Vec<(u32, u32)> {
    &mut cur().awaits
}

/// A new try of the current thread's syscall, which finds anew what isn't
/// ready.
pub fn new_try() {
    let t = cur();
    t.awaits.clear();
    t.waits = 0;
}

/// The running thread.
pub(crate) fn cur() -> &'static mut Thread {
    let tasks = TASKS.get();
    &mut tasks.threads[tasks.current]
}

/// The running thread's process.
pub(crate) fn process() -> &'static mut Process {
    cur().process.get()
}

/// The live threads of process `pid`.
pub(crate) fn threads_of(pid: u32) -> impl Iterator<Item = &'static mut Thread> {
    TASKS.get().threads.iter_mut().filter(move |t| t.live() && t.pid() == pid)
}

/// Every process, live or a zombie.
pub(crate) fn processes() -> impl Iterator<Item = &'static mut Process> {
    TASKS.get().processes.iter().map(|p| p.get())
}

/// Process `pid`, live or a zombie.
fn find(pid: u32) -> Option<&'static mut Process> {
    processes().find(|p| p.pid == pid)
}

/// The running thread's FPU state, with its TLS pointer (`arch::arch_prctl`).
pub fn fpu() -> &'static mut FpuState {
    &mut cur().fpu
}

/// The running process's address space (`mm::space` is the space itself).
pub fn space_slot() -> &'static mut Option<mm::SpaceRef> {
    &mut process().mm
}

/// The running process's files.
pub fn files() -> &'static mut fd::Files {
    process().files.as_mut().unwrap()
}

/// How many threads the current process has.
pub fn threads() -> usize {
    threads_of(process().pid).count()
}

/// `tid` is a live thread of this process.
pub fn is_thread(tid: u32) -> bool {
    threads_of(process().pid).any(|t| t.tid == tid)
}

// Processes: made, replaced, ended, waited for.

/// clone's flags: glibc's clone() takes an int, whose register's upper half
/// the x86-64 ABI leaves undefined (Linux's lower_32_bits); clone3's are 64
/// bits.
pub const CLONE_FLAGS: u64 = u32::MAX as u64;

/// fork, vfork, and threads (clone with CLONE_THREAD). A new process gets a
/// copy of the memory (with CLONE_VM, the same) and of the file table,
/// sharing the open files; a thread, its process's.
pub fn clone(
    frame: &TrapFrame,
    flags: u64,
    stack: u64,
    ptid: u64,
    ctid: u64,
    tls: u64,
) -> Result<u64> {
    let has = |flag: u32| flags as u32 & flag != 0;
    if has(CLONE_FILES) && !has(CLONE_THREAD) {
        return Err(crate::unsupported!(EINVAL, "CLONE_FILES for a new process"));
    }
    // No namespaces, nor pidfds: EINVAL, as for CLONE_FILES.
    let not_here = CLONE_PIDFD
        | CLONE_NEWNS
        | CLONE_NEWCGROUP
        | CLONE_NEWUTS
        | CLONE_NEWIPC
        | CLONE_NEWUSER
        | CLONE_NEWPID
        | CLONE_NEWNET;
    if flags as u32 & not_here != 0 {
        return Err(crate::unsupported!(EINVAL, "clone flags {:#x}", flags as u32 & not_here));
    }
    // clone3's (glibc's posix_spawn): the handlers as exec leaves them; a
    // thread's are its process's, so Linux refuses it one.
    let clear = flags & CLONE_CLEAR_SIGHAND != 0;
    if clear && has(CLONE_THREAD) {
        return Err(EINVAL);
    }
    let exit_signal = flags as u32 & CSIGNAL;
    if !has(CLONE_THREAD) && exit_signal != SIGCHLD {
        crate::missing!("a child's exit signal {exit_signal} (SIGCHLD sent)");
    }
    // Before any borrow of the task table: forking the space reaches it
    // (`mm::space`).
    let space = (!has(CLONE_THREAD) && !has(CLONE_VM)).then(mm::fork);
    let tasks = TASKS.get();
    let tid = tasks.next_tid;
    tasks.next_tid += 1;
    let me = cur();
    let process = if has(CLONE_THREAD) {
        if !has(CLONE_VM) || !has(CLONE_FILES) {
            crate::missing!("a thread without CLONE_VM or CLONE_FILES (shares them)");
        }
        me.process.clone()
    } else {
        let p = me.process.get();
        let child = Process {
            pid: tid,
            ppid: p.pid,
            pgid: p.pgid,
            actions: if clear { signal::after_exec(&p.actions) } else { p.actions },
            mm: Some(space.unwrap_or_else(|| p.mm.clone().unwrap())),
            files: p.files.clone(),
            ids: p.ids,
            ..Default::default()
        };
        let child = Rc::new(Global::new(child));
        tasks.processes.push(child.clone());
        child
    };
    let mut t = Thread::new(tid, process);
    t.frame = frame.clone();
    t.frame.rax = 0;
    if stack != 0 {
        t.frame.rsp = stack;
    }
    me.fpu.save();
    t.fpu = me.fpu.clone();
    if has(CLONE_SETTLS) {
        t.fpu.fs_base = tls;
    }
    t.clear_tid = if has(CLONE_CHILD_CLEARTID) { ctid } else { 0 };
    t.set_tid = if has(CLONE_CHILD_SETTID) { ctid } else { 0 };
    t.sigmask = me.sigmask;
    // A vfork parent waits for its child's exec or exit, which unparks it
    // with the child's pid.
    if has(CLONE_VFORK) {
        me.run = Run::Parked { on: Name::Child(tid), deadline: None };
    }
    tasks.threads.push(t);
    // After the table's last borrow: a fault writing the program enters it.
    // At a bad address, not written, the child made anyway, as on Linux.
    if has(CLONE_PARENT_SETTID) {
        let _ = mm::write_struct(ptid, &tid);
    }
    if has(CLONE_VFORK) { Err(BLOCK) } else { Ok(tid as u64) }
}

/// clone3 (glibc's pthread_create and posix_spawn call it first): clone's
/// arguments in a struct clone_args, the stack a range, and one flag
/// more, CLONE_CLEAR_SIGHAND. A child's tid asked for (`set_tid`) and a
/// cgroup aren't there; the exit signal goes to clone with the flags.
pub fn clone3(frame: &TrapFrame, args: u64, size: u64) -> Result<u64> {
    // glibc's size, the whole struct; Linux takes an older, smaller one too
    // (but none under 64 bytes).
    if size != size_of::<clone_args>() as u64 {
        return Err(crate::unsupported!(EINVAL, "clone3 of {size} bytes"));
    }
    let a: clone_args = mm::read_struct(args)?;
    if a.set_tid | a.set_tid_size != 0 {
        return Err(crate::unsupported!(EINVAL, "clone3's set_tid"));
    }
    if a.flags & !(CLONE_FLAGS | CLONE_CLEAR_SIGHAND) != 0 {
        return Err(crate::unsupported!(EINVAL, "clone3 flags {:#x}", a.flags));
    }
    if (a.stack == 0) != (a.stack_size == 0) {
        return Err(EINVAL);
    }
    // clone's stack is where the stack pointer starts: the range's top.
    let flags = a.flags | a.exit_signal & CSIGNAL as u64;
    clone(frame, flags, a.stack.wrapping_add(a.stack_size), a.parent_tid, a.child_tid, a.tls)
}

/// The vfork parent of the current process may go on.
fn release_vfork_parent() {
    let pid = process().pid;
    unpark(Name::Child(pid), 1, Ok(pid as u64));
}

/// The process's part of execve, once the new program is loaded: its
/// other threads end (it keeps its pid), its close-on-exec fds close, its
/// handlers are reset, and the old program's thread state goes with it;
/// its vfork parent may go on.
pub fn exec() {
    let t = cur();
    let p = process();
    threads_of(p.pid).filter(|other| other.tid != t.tid).for_each(|other| other.run = Run::Exited);
    fd::close_on_exec();
    p.actions = signal::after_exec(&p.actions);
    t.suspend_mask = None;
    // The old program's alternate stack and tid word are gone with it.
    t.sigaltstack = AltStack::default();
    t.clear_tid = 0;
    t.fpu = FpuState::default();
    t.fpu.restore();
    release_vfork_parent();
}

/// exit: the thread ends, and its process with its last thread.
pub fn exit(code: u64) -> Result<u64> {
    let me = cur();
    if me.clear_tid != 0 {
        // At a bad address, the tid stays, as on Linux.
        let _ = mm::write_struct(me.clear_tid, &0u32);
        futex_wake(futex_at(me.clear_tid, 0), 1);
    }
    me.run = Run::Exited;
    if threads() > 0 {
        notify();
        return Ok(0);
    }
    end_process(exited_with(code))
}

/// exit_group: every thread of the process ends.
pub fn exit_group(code: u64) -> Result<u64> {
    end_process(exited_with(code))
}

/// The wait status of a process that exited with `code`.
fn exited_with(code: u64) -> u32 {
    (code as u32 & 0xff) << EXIT_SHIFT
}

/// The current process ends, all its threads, with wait `status`: an exit
/// code, or the signal that killed it. When pid 1 ends, the VM does (128 +
/// the signal, as a shell reports it).
pub(crate) fn end_process(status: u32) -> Result<u64> {
    let p = process();
    if p.pid == 1 {
        vmm::exit(match status & TERMSIG {
            0 => status >> EXIT_SHIFT,
            sig => 128 + sig,
        } as u64);
    }
    p.alarm = None;
    alarms_changed();
    threads_of(p.pid).for_each(|t| t.run = Run::Exited);
    mm::drop_space(&mut p.mm);
    p.files = None;
    release_vfork_parent();
    p.exit = Some(status);
    for child in processes().filter(|c| c.ppid == p.pid) {
        child.ppid = 1;
    }
    signal::sigchld(p.ppid, p.pid, status);
    notify();
    Ok(0)
}

pub fn wait4(pid: u64, status: u64, options: u64) -> Result<u64> {
    let Some((child, code)) = wait_child(pid as i32, options as u32)? else {
        return Ok(0);
    };
    mm::write_unless_null(status, &code)?;
    Ok(child as u64)
}

/// waitid, for a child (P_PID) or any (P_ALL) that exited (WEXITED: no
/// child stops), as asyncio's child watcher waits, with WNOWAIT before it
/// reaps with waitpid. Linux writes only the fields up to si_status, all
/// zeros when WNOHANG finds none; so does this.
pub fn waitid(idtype: u64, id: u64, info: u64, options: u64) -> Result<u64> {
    let pid = match idtype as u32 {
        P_ALL => -1,
        P_PID => id as i32,
        _ => return Err(crate::unsupported!(EINVAL, "waitid's idtype {idtype}")),
    };
    let mut siginfo = [0u64; 4];
    if let Some((child, status)) = wait_child(pid, options as u32)? {
        siginfo[0] = SIGCHLD as u64; // si_signo, si_errno
        siginfo[1..].copy_from_slice(&child_info(child, status));
    }
    mm::write_unless_null(info, &siginfo)?;
    Ok(0)
}

/// A child that has ended (`pid`, or any if it is 0 or less) and its wait
/// status, reaped unless WNOWAIT; None if WNOHANG finds none.
fn wait_child(pid: i32, options: u32) -> Result<Option<(u32, u32)>> {
    let me = process().pid;
    let table = &mut TASKS.get().processes;
    let wanted = |p: &ProcessRef| {
        let p = p.get();
        p.ppid == me && (pid <= 0 || p.pid == pid as u32)
    };
    let zombie = table.iter().position(|p| wanted(p) && p.get().exit.is_some());
    let Some(i) = zombie else {
        return if !table.iter().any(wanted) {
            Err(ECHILD)
        } else if options & WNOHANG != 0 {
            Ok(None)
        } else {
            Err(BLOCK)
        };
    };
    let child = table[i].get();
    let found = (child.pid, child.exit.unwrap());
    if options & WNOWAIT == 0 {
        table.remove(i);
    }
    Ok(Some(found))
}

/// A child's end as SIGCHLD's siginfo words after si_signo (and waitid's):
/// si_code, then si_pid and si_uid, si_status: the exit code, or the signal
/// that killed it.
pub(crate) fn child_info(pid: u32, status: u32) -> [u64; 3] {
    match status & TERMSIG {
        0 => [CLD_EXITED as u64, pid as u64, status as u64 >> EXIT_SHIFT],
        sig => [CLD_KILLED as u64, pid as u64, sig as u64],
    }
}

// Ids and groups.

pub fn getpid() -> Result<u64> {
    Ok(process().pid as u64)
}

pub fn gettid() -> Result<u64> {
    Ok(cur().tid as u64)
}

pub fn getppid() -> Result<u64> {
    Ok(process().ppid as u64)
}

pub fn set_tid_address(addr: u64) -> Result<u64> {
    cur().clear_tid = addr;
    gettid()
}

/// setpgid: `pid` (0 for this process), itself or a child, into group
/// `pgid` (0 for its own).
pub fn setpgid(pid: u64, pgid: u64) -> Result<u64> {
    let me = process().pid;
    let pid = if pid == 0 { me } else { pid as u32 };
    if (pgid as i64) < 0 {
        return Err(EINVAL);
    }
    let p = find(pid).filter(|p| pid == me || p.ppid == me).ok_or(ESRCH)?;
    p.pgid = if pgid == 0 { pid } else { pgid as u32 };
    Ok(0)
}

/// getpgid: `pid`'s group (0 for this process's); a thread's tid names its
/// process too.
pub fn getpgid(pid: u64) -> Result<u64> {
    if pid == 0 {
        return Ok(process().pgid as u64);
    }
    let thread = TASKS.get().threads.iter().find(|t| t.tid == pid as u32);
    let p = thread.map(|t| t.process.get()).or_else(|| find(pid as u32));
    Ok(p.ok_or(ESRCH)?.pgid as u64)
}

/// setsid: a new session, and group, led by this process (one session is
/// kept, so only the group changes).
pub fn setsid() -> Result<u64> {
    setpgid(0, 0)?;
    getpid()
}

// Whom a process acts as: its user and group ids (real, effective, and
// saved), and the syscalls that read and change them. Root at first; apt
// drops to its own user and checks it can't come back.

/// Root at first.
#[derive(Clone, Copy, Default)]
pub struct Ids {
    pub ruid: u32,
    pub euid: u32,
    pub suid: u32,
    pub rgid: u32,
    pub egid: u32,
    pub sgid: u32,
}

/// Which ids a syscall takes: the user's or the group's.
pub enum Kind {
    User,
    Group,
}

impl Ids {
    /// The user's three ids (real, effective, saved); `Group`, the group's.
    fn triple(&mut self, kind: Kind) -> [&mut u32; 3] {
        match kind {
            Kind::User => [&mut self.ruid, &mut self.euid, &mut self.suid],
            Kind::Group => [&mut self.rgid, &mut self.egid, &mut self.sgid],
        }
    }
}

/// The current process's credentials, as SCM_CREDENTIALS gives them: its
/// pid and effective uid and gid.
pub fn credentials() -> ucred {
    let p = process();
    ucred { pid: p.pid, uid: p.ids.euid, gid: p.ids.egid }
}

/// getresuid and getresgid.
pub fn getresid(kind: Kind, ptrs: [u64; 3]) -> Result<u64> {
    let ids = process().ids.triple(kind).map(|id| *id);
    for (p, value) in ptrs.into_iter().zip(ids) {
        mm::write_struct(p, &value)?;
    }
    Ok(0)
}

/// setresuid and setresgid (-1: unchanged). Only root (effective uid 0)
/// may pick ids it doesn't already have, so a process that dropped all
/// three can't come back (apt checks that).
pub fn setresid(kind: Kind, new: [u64; 3]) -> Result<u64> {
    let ids = &mut process().ids;
    let root = ids.euid == 0;
    let ids = ids.triple(kind);
    let new = new.map(|n| n as u32);
    let had = |n: u32| ids.iter().any(|id| **id == n);
    if !root && new.iter().any(|&n| n != u32::MAX && !had(n)) {
        return Err(EPERM);
    }
    for (old, n) in ids.into_iter().zip(new).filter(|(_, n)| *n != u32::MAX) {
        *old = n;
    }
    Ok(0)
}

/// After execve of `file`: a set-user-ID program runs as the file's owner
/// (sudo checks it is root), and the saved uid is the effective one, as
/// POSIX's exec has it. A set-group-ID program's group isn't taken.
pub fn exec_ids(file: &Node) {
    if file.inode.mode & (S_ISGID | S_IXGRP) == S_ISGID | S_IXGRP {
        crate::missing!("set-group-ID exec (not taken)");
    }
    let ids = &mut process().ids;
    if file.inode.mode & S_ISUID != 0 {
        ids.euid = file.inode.uid;
    }
    ids.suid = ids.euid;
}

/// setuid and setgid: root sets all three ids, others the effective one.
pub fn setid(kind: Kind, value: u64) -> Result<u64> {
    let new = if process().ids.euid == 0 { [value; 3] } else { [u64::MAX, value, u64::MAX] };
    setresid(kind, new)
}
