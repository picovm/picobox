//! Processes and threads, scheduled cooperatively: a thread runs until a
//! syscall blocks or it exits. A blocking syscall doesn't wait in the
//! kernel: it rewinds to its syscall instruction, and the thread retries it
//! when it next runs, so one kernel stack serves all.
//!
//! A `Process` is what its threads share: its pid (its first thread's
//! tid), parent, group, handlers, alarm timer, address space, and files,
//! and its exit status. A `Thread` is its own registers, signal mask, and
//! where it is (`Run`): ready, blocked, waiting, woken, or exited.

pub mod cred;
pub mod exec;
pub mod sched;
pub mod signal;

pub use exec::execve;
pub use sched::*;

use crate::arch::{FpuState, TrapFrame};
use crate::{BLOCK, Global, Result, fd, mm, net, time, user, vmm};

use alloc::rc::Rc;
use alloc::vec::Vec;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::prctl::*;
use signal::{AltStack, SigActions, sigchld};

/// What a process's threads share (Linux's signal_struct and sighand, and
/// the mm and files its threads point to).
#[derive(Default)]
struct Process {
    pid: u32,
    ppid: u32,
    /// Its group (kill(-pgid)).
    pgid: u32,
    actions: SigActions,
    /// Its real-time timer (setitimer's ITIMER_REAL, alarm): when it fires,
    /// in virtual time, once. A fork's child has none; exec keeps it.
    alarm: Option<u64>,
    /// Its wait status, once it has exited: a zombie until waited for.
    exit: Option<u32>,
    /// Its address space (a vfork child shares its parent's) and files;
    /// None once it exits.
    mm: Option<mm::SpaceRef>,
    files: Option<fd::Files>,
    /// Whom it acts as: its threads' (glibc and musl change every thread's
    /// at once, which Linux keeps per thread).
    ids: cred::Ids,
}

type ProcessRef = Rc<Global<Process>>;

struct Thread {
    tid: u32,
    process: ProcessRef,
    run: Run,
    /// Zeroed and woken at exit (set_tid_address, CLONE_CHILD_CLEARTID).
    clear_tid: u64,
    /// Where to write its tid when it first runs (CLONE_CHILD_SETTID): then
    /// it runs in its own memory, a fork's copy or not.
    set_tid: u64,
    /// Its alternate signal stack (stack_t), kept for when signals come.
    sigaltstack: AltStack,
    /// Signals it blocks, and those waiting for it, a bit per signal.
    sigmask: u64,
    pending: u64,
    /// For a SIGCHLD waiting: the child that exited.
    child: ChildExit,
    /// The mask before rt_sigsuspend, for the handler it ends in to restore.
    suspend_mask: Option<u64>,
    /// What its syscall found not ready, host channels and POLL* events:
    /// while it is blocked, what it waits on (`net::host::wait`). Cleared
    /// as each try of a syscall starts, so it keeps its room.
    awaits: Vec<(u32, u32)>,
    frame: TrapFrame,
    fpu: FpuState,
}

/// A child's exit, for its parent's SIGCHLD.
#[derive(Clone, Copy, Default)]
struct ChildExit {
    pid: u32,
    /// Its wait status.
    status: u32,
}

/// A wait status: the signal that killed the process in its low bits, or
/// else its exit code above them.
const TERMSIG: u32 = 0x7f;
/// A thread's name's size, its NUL included (Linux's).
const TASK_COMM_LEN: usize = 16;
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
            frame: TrapFrame::default(),
            fpu: FpuState::default(),
        }
    }

    fn pid(&self) -> u32 {
        self.process.get().pid
    }

    fn live(&self) -> bool {
        self.run != Run::Exited
    }
}

/// Every thread and process, and the scheduler's state.
struct Tasks {
    threads: Vec<Thread>,
    /// Every process, live or a zombie, in the order they were made.
    processes: Vec<ProcessRef>,
    /// The running thread's index in `threads`.
    current: usize,
    next_tid: u32,
    /// Bumped by anything that may unblock a thread (`notify`).
    events: u64,
    /// The running thread gave the CPU away (sched_yield): others go first.
    yielded: bool,
    /// Syscalls since the running thread was switched to (see `SLICE`).
    syscalls: u32,
    /// No thread's wait ends before this (`wait_as`; u64::MAX: none waits),
    /// so a syscall looks for one only once it has passed.
    soonest: u64,
    /// The earliest process's alarm (`alarms_changed`).
    alarm: Option<u64>,
}

static TASKS: Global<Tasks> = Global::new(Tasks {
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

/// Whether pid 1 is there yet: fs::init's lookups come before it, and an
/// absolute symlink on their way (some images' /dev/shm) is followed from
/// `fd::root_dir`, which then has no process to ask.
pub fn started() -> bool {
    !TASKS.get().threads.is_empty()
}

/// The running thread.
/// The current thread's `awaits`.
pub fn awaits() -> &'static mut Vec<(u32, u32)> {
    &mut cur().awaits
}

fn cur() -> &'static mut Thread {
    let tasks = TASKS.get();
    &mut tasks.threads[tasks.current]
}

/// The running thread's process.
fn process() -> &'static mut Process {
    cur().process.get()
}

/// The live threads of process `pid`.
fn threads_of(pid: u32) -> impl Iterator<Item = &'static mut Thread> {
    TASKS.get().threads.iter_mut().filter(move |t| t.live() && t.pid() == pid)
}

/// Every process, live or a zombie.
fn processes() -> impl Iterator<Item = &'static mut Process> {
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
    let tasks = TASKS.get();
    let tid = tasks.next_tid;
    tasks.next_tid += 1;
    let me = cur();
    let process = if has(CLONE_THREAD) {
        if !has(CLONE_VM) || !has(CLONE_FILES) {
            vmm::missing(format_args!("a thread without CLONE_VM or CLONE_FILES (shares them)"));
        }
        me.process.clone()
    } else {
        let p = me.process.get();
        let child = Process {
            pid: tid,
            ppid: p.pid,
            pgid: p.pgid,
            actions: p.actions,
            mm: Some(if has(CLONE_VM) { p.mm.clone().unwrap() } else { mm::fork() }),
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
    if has(CLONE_PARENT_SETTID) {
        user::write_struct(ptid, &tid)?;
    }
    if has(CLONE_VFORK) {
        me.run = Run::Vfork(tid);
    }
    tasks.threads.push(t);
    Ok(tid as u64)
}

/// The vfork parent of the current process may go on.
fn release_vfork_parent() {
    let pid = process().pid;
    for t in TASKS.get().threads.iter_mut().filter(|t| t.run == Run::Vfork(pid)) {
        t.run = Run::Ready;
    }
}

/// exit: the thread ends, and its process with its last thread.
pub fn exit(code: u64) -> Result<u64> {
    let me = cur();
    if me.clear_tid != 0 {
        // At a bad address, the tid stays, as on Linux.
        let _ = user::write_struct(me.clear_tid, &0u32);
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
fn end_process(status: u32) -> Result<u64> {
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
    // Off this process's page tables before its space is freed.
    crate::paging::activate(kernook_abi::PAGE_TABLES);
    p.mm = None;
    p.files = None;
    release_vfork_parent();
    p.exit = Some(status);
    for child in processes().filter(|c| c.ppid == p.pid) {
        child.ppid = 1;
    }
    sigchld(p.ppid, p.pid, status);
    notify();
    Ok(0)
}

pub fn wait4(pid: u64, status: u64, options: u64) -> Result<u64> {
    let Some((child, code)) = wait_child(pid as i32, options as u32)? else {
        return Ok(0);
    };
    user::write_unless_null(status, &code)?;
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
        siginfo[1..].copy_from_slice(&signal::child_info(child, status));
    }
    user::write_unless_null(info, &siginfo)?;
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

// The process's limits, usage, and settings, mostly fixed.

/// Limits are fixed: an 8 MiB stack (its VMA's size), 1024 files, the
/// rest unlimited. They can't be changed.
pub fn prlimit64(resource: u64, old: u64) -> Result<u64> {
    let (cur, max) = match resource as u32 {
        RLIMIT_STACK => (mm::STACK_SIZE, u64::MAX),
        RLIMIT_NOFILE => (1024, 1024),
        _ => (u64::MAX, u64::MAX),
    };
    user::write_unless_null(old, &[cur, max])?;
    Ok(0)
}

/// struct rusage: no usage counted (the benchmarks count instructions).
pub fn getrusage(usage: u64) -> Result<u64> {
    user::bytes_mut(usage, size_of::<rusage>())?.fill(0);
    Ok(0)
}

/// prctl: settings that change nothing here (a thread's name, a signal at
/// the parent's exit, no new privileges, ...) succeed, as on Linux for
/// root; what isn't here is EINVAL, as for an option Linux lacks.
pub fn prctl(option: u64, arg: u64) -> Result<u64> {
    match option as u32 {
        PR_SET_PDEATHSIG
        | PR_SET_DUMPABLE
        | PR_SET_NAME
        | PR_SET_CHILD_SUBREAPER
        | PR_SET_NO_NEW_PRIVS => Ok(0),
        PR_GET_PDEATHSIG => {
            user::bytes_mut(arg, 4)?.fill(0); // none
            Ok(0)
        }
        PR_GET_DUMPABLE => Ok(1),
        PR_GET_NAME => {
            // A thread's name isn't kept: the program file's.
            let exe = mm::exe();
            let name = exe.rsplit(|&b| b == b'/').next().unwrap_or(&[]);
            let n = name.len().min(TASK_COMM_LEN - 1); // and a NUL
            let out = user::bytes_mut(arg, TASK_COMM_LEN)?;
            out.fill(0);
            out[..n].copy_from_slice(&name[..n]);
            Ok(0)
        }
        _ => Err(crate::unsupported!(EINVAL, "prctl {option}")),
    }
}
