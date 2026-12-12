//! Processes and threads (scheduling them is sched.rs's), their limits,
//! usage, and settings, and whom a process acts as.
//!
//! A `Process` is what its threads share: its pid (its first thread's
//! tid), parent, group, handlers, alarm timer, address space, and files,
//! or its exit status. A `Thread` is its own registers, signal mask, and
//! where it is (`Run`): ready, blocked, parked, or exited.
//!
//! Sections, in order:
//! - Processes and threads: `Process`, `Thread`, `TASKS`, and finding them.
//! - Made, replaced, ended, waited for: clone, exec's part, exit, wait.
//! - Ids and groups.
//! - Limits, usage, and settings.
//! - Whom a process acts as: its user and group ids.

use crate::arch::{Context, Regs};
use crate::fs::Inode;
use crate::pty::Pty;
use crate::sched::{self, Key, Run, futex_key, futex_wake, unpark};
use crate::signal::{self, AltStack, SigActions};
use crate::{BLOCK, Global, Result, fd, hypercall, mm, paging};
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::ucred;
use linux_raw_sys::prctl::*;

// ## Processes and threads

/// What a process's threads share (Linux's signal_struct and sighand, and
/// the mm and files its threads point to).
pub(crate) struct Process {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    /// Its group (kill(-pgid)).
    pub(crate) pgid: u32,
    pub(crate) actions: SigActions,
    /// Its real-time timer (setitimer's ITIMER_REAL, alarm): when it fires,
    /// in virtual time, once. A fork's child has none; exec keeps it.
    pub(crate) alarm: Option<u64>,
    /// For a SIGCHLD waiting: the child that exited last.
    pub(crate) child_exit: ChildExit,
    pub(crate) state: State,
    /// Whom it acts as: its threads' (glibc and musl change every thread's
    /// at once, which Linux keeps per thread).
    pub(crate) cred: Cred,
    /// Its soft RLIMIT_NOFILE: an fd at or past it is EMFILE.
    pub(crate) nofile: usize,
    /// Its controlling terminal (pty.rs); none if it doesn't upgrade.
    pub(crate) tty: Weak<RefCell<Pty>>,
}

pub(crate) enum State {
    /// Its space (a vfork child shares its parent's; pid 1's is its exec's) and files.
    Live { mm: Option<mm::MmRef>, files: fd::Files },
    /// Its wait status, once it has exited: a zombie until waited for.
    Zombie(u32),
}

type ProcessRef = Rc<Global<Process>>;

pub(crate) struct Thread {
    pub(crate) tid: u32,
    pub(crate) process: ProcessRef,
    pub(crate) run: Run,
    /// Zeroed and woken at exit (set_tid_address, CLONE_CHILD_CLEARTID).
    clear_child_tid: u64,
    /// Where to write its tid when it first runs (CLONE_CHILD_SETTID): then
    /// it runs in its own memory, a fork's copy or not.
    pub(crate) set_child_tid: u64,
    /// Its alternate signal stack (stack_t), kept for when signals come.
    pub(crate) sigaltstack: AltStack,
    /// Signals it blocks, and those waiting for it, a bit per signal.
    pub(crate) sigmask: u64,
    pub(crate) pending: u64,
    /// Of those, the ones sent to its process, not to it (`signal::send`):
    /// at its exit they go on to another thread (`exit`); the rest (tkill,
    /// tgkill, a fault) go with it, as Linux's.
    pub(crate) shared: u64,
    /// The mask before rt_sigsuspend, for the handler it ends in to restore.
    pub(crate) saved_sigmask: Option<u64>,
    /// What its syscall found not ready, host channels and POLL* events:
    /// while it is blocked, what it waits on (`net::wait`). Cleared
    /// (`reset_waits`) as it goes back to the program, so it keeps its
    /// room.
    pub(crate) awaits: Vec<crate::net::Await>,
    /// What its syscall's try looked at (`sched::wait_on`) but host
    /// channels, whose keys `awaits` gives; cleared with it: while it is
    /// blocked, what else it waits on.
    pub(crate) keys: Vec<sched::Key>,
    /// Its last wait's number (`sched::enlist`; 0: none yet): its entries
    /// in the waiters' lists with another, or once it waits no more, are
    /// stale. 32 bits, so the thread fits 1,216 bytes: a wrap makes an
    /// older entry look live, which costs a retry, never a wrong wake, as
    /// `unpark` checks the key the thread is parked on.
    pub(crate) wait_id: u32,
    /// In the run queue (`Sched.queue`).
    pub(crate) queued: bool,
    /// Its name (comm), NUL-padded, its NUL left to its readers: its creator's, then the basename of
    /// the path exec was given (a script's, not its interpreter's: pgrep
    /// finds it so), or what PR_SET_NAME set (Python's thread names).
    pub(crate) comm: [u8; COMM_LEN],
    pub(crate) arch: Context,
}

/// A thread's name's room: Linux's TASK_COMM_LEN, 16, less its NUL,
/// which its readers (/proc, PR_GET_NAME) add as they copy it out.
pub(crate) const COMM_LEN: usize = 15;

impl Thread {
    /// Take `sig` from what is pending: the only way a pending bit is
    /// cleared, so `shared` (which of them were sent to the process) stays
    /// within `pending`.
    pub(crate) fn take(&mut self, sig: u32) {
        let bit = 1 << (sig - 1);
        self.pending &= !bit;
        self.shared &= !bit;
    }

    /// What its syscall's try found not ready, forgotten as it goes back to
    /// the program (its syscall ended, or it runs again: the next try finds
    /// anew), not while it waits.
    pub(crate) fn reset_waits(&mut self) {
        self.awaits.clear();
        self.keys.clear();
    }

    fn new(tid: u32, process: ProcessRef, comm: [u8; COMM_LEN]) -> Thread {
        Thread {
            tid,
            process,
            run: Run::Ready,
            clear_child_tid: 0,
            set_child_tid: 0,
            sigaltstack: AltStack::default(),
            sigmask: 0,
            pending: 0,
            shared: 0,
            saved_sigmask: None,
            awaits: Vec::new(),
            keys: Vec::new(),
            wait_id: 0,
            queued: false,
            comm,
            arch: Context::default(),
        }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.process.get().pid
    }

    pub(crate) fn live(&self) -> bool {
        !matches!(self.run, Run::Exited)
    }
}

/// Every thread and process (the scheduler's own state is sched.rs's).
#[repr(C)] // `current` first: the host's trace reads it (host/src/trace.rs)
pub(crate) struct Tasks {
    /// The running thread's slot in `threads`.
    pub(crate) current: usize,
    /// Every thread in a slot it keeps for life, so `current` stays valid;
    /// an exited thread's slot is free for a new one once out of the run
    /// queue (`Thread.queued`).
    pub(crate) threads: Vec<Thread>,
    /// Every process, live or a zombie, in the order they were made.
    processes: Vec<ProcessRef>,
    next_tid: u32,
}

pub(crate) static TASKS: Global<Tasks> =
    Global::new(Tasks { threads: Vec::new(), processes: Vec::new(), current: 0, next_tid: 2 });

/// The first process, pid 1, is the one running at boot.
/// Its space comes with the program it execs.
pub fn init(files: fd::Files) {
    let state = State::Live { mm: None, files };
    let (actions, cred) = (SigActions::default(), Cred::default());
    let first = Process {
        pid: 1,
        ppid: 0,
        pgid: 1,
        actions,
        alarm: None,
        child_exit: ChildExit::default(),
        state,
        cred,
        nofile: fd::SOFT_FDS,
        tty: Weak::new(),
    };
    let first = Rc::new(Global::new(first));
    let tasks = TASKS.get();
    tasks.processes.push(first.clone());
    tasks.threads.push(Thread::new(1, first, [0; COMM_LEN]));
}

/// The running thread.
pub(crate) fn current() -> &'static mut Thread {
    let tasks = TASKS.get();
    &mut tasks.threads[tasks.current]
}

/// The running thread's process.
pub(crate) fn process() -> &'static mut Process {
    current().process.get()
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
pub(crate) fn find(pid: u32) -> Option<&'static mut Process> {
    processes().find(|p| p.pid == pid)
}

/// The running process's address space (`mm::mm` is the space itself).
pub fn mm_slot() -> &'static mut Option<mm::MmRef> {
    let State::Live { mm, .. } = &mut process().state else { unreachable!() };
    mm
}

/// The running process's files.
pub fn files() -> &'static mut fd::Files {
    let State::Live { files, .. } = &mut process().state else { unreachable!() };
    files
}

/// How many threads the current process has.
pub fn thread_count() -> usize {
    threads_of(process().pid).count()
}

/// `tid` is a live thread of this process.
pub fn is_thread(tid: u32) -> bool {
    threads_of(process().pid).any(|t| t.tid == tid)
}

// ## Made, replaced, ended, waited for

/// clone's flags: glibc's clone() takes an int, whose register's upper half
/// the x86-64 ABI leaves undefined (Linux's lower_32_bits); clone3's are 64
/// bits.
pub const CLONE_LEGACY_FLAGS: u64 = u32::MAX as u64;

/// A wait status: the signal that killed the process in its low bits, or
/// else its exit code above them.
const TERMSIG: u32 = 0x7f;
const EXIT_SHIFT: u32 = 8;

/// A child that ended, and its wait status.
#[derive(Clone, Copy, Default)]
pub(crate) struct ChildExit {
    pub(crate) pid: u32,
    pub(crate) status: u32,
}

/// fork, vfork, and threads (clone with CLONE_THREAD). A new process gets a
/// copy of the memory (with CLONE_VM, the same) and of the file table,
/// sharing the open files; a thread, its process's.
pub fn clone(regs: &Regs, flags: u64, stack: u64, ptid: u64, ctid: u64, tls: u64) -> Result<u64> {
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
    // As arch_prctl's: the switch's wrmsr would fault on a non-canonical base.
    if has(CLONE_SETTLS) && tls >= crate::arch::TASK_SIZE_MAX {
        return Err(EPERM);
    }
    let exit_signal = flags as u32 & CSIGNAL;
    if !has(CLONE_THREAD) && exit_signal != SIGCHLD {
        crate::missing!("a child's exit signal {exit_signal} (SIGCHLD sent)");
    }
    // Before any borrow of the task table: forking the space reaches it
    // (`mm::mm`).
    let forked = if !has(CLONE_THREAD) && !has(CLONE_VM) { Some(mm::fork()) } else { None };
    let tasks = TASKS.get();
    let tid = tasks.next_tid;
    tasks.next_tid += 1;
    let me = current();
    let process = if has(CLONE_THREAD) {
        if !has(CLONE_VM) || !has(CLONE_FILES) {
            crate::missing!("a thread without CLONE_VM or CLONE_FILES (shares them)");
        }
        me.process.clone()
    } else {
        let p = me.process.get();
        let State::Live { mm, files } = &p.state else { unreachable!() };
        let child = Process {
            pid: tid,
            ppid: p.pid,
            pgid: p.pgid,
            actions: if clear { signal::after_exec(&p.actions) } else { p.actions },
            alarm: None,
            child_exit: ChildExit::default(),
            state: State::Live { mm: forked.or_else(|| mm.clone()), files: files.clone() },
            cred: p.cred,
            nofile: p.nofile,
            tty: p.tty.clone(),
        };
        let child = Rc::new(Global::new(child));
        tasks.processes.push(child.clone());
        child
    };
    let mut t = Thread::new(tid, process, me.comm);
    me.arch.save();
    t.arch = me.arch.clone();
    t.arch.regs = regs.clone();
    t.arch.regs.rax = 0;
    if stack != 0 {
        t.arch.regs.rsp = stack;
    }
    if has(CLONE_SETTLS) {
        t.arch.fs_base = tls;
    }
    t.clear_child_tid = if has(CLONE_CHILD_CLEARTID) { ctid } else { 0 };
    t.set_child_tid = if has(CLONE_CHILD_SETTID) { ctid } else { 0 };
    t.sigmask = me.sigmask;
    // The alternate stack is the parent's, but a thread's (a new stack in
    // the same memory) is its own to set, as Linux's.
    if !has(CLONE_VM) || has(CLONE_VFORK) {
        t.sigaltstack = me.sigaltstack.clone();
    }
    if has(CLONE_VFORK) {
        me.run = Run::Parked { on: Key::Vfork { child: tid }, deadline: None };
    }
    // The first exited thread's slot not in the run queue (one there would
    // be queued twice), or a new one.
    let free = tasks.threads.iter().position(|t| !t.live() && !t.queued);
    let slot = free.unwrap_or(tasks.threads.len());
    match free {
        Some(_) => tasks.threads[slot] = t,
        None => tasks.threads.push(t),
    }
    sched::enqueue(slot);
    // After the table's last borrow: a fault writing the program enters it.
    // At a bad address, not written, the child made anyway, as on Linux.
    if has(CLONE_PARENT_SETTID) {
        mm::write_if_mapped(ptid, &tid);
    }
    if has(CLONE_VFORK) { Err(BLOCK) } else { Ok(tid as u64) }
}

/// clone3 (glibc's pthread_create and posix_spawn call it first): clone's
/// arguments in a struct clone_args, the stack a range, and one flag
/// more, CLONE_CLEAR_SIGHAND. A child's tid asked for (`set_tid`) and a
/// cgroup aren't there; the exit signal goes to clone with the flags.
pub fn clone3(regs: &Regs, args: u64, size: u64) -> Result<u64> {
    // glibc's size, the whole struct; Linux takes an older, smaller one too
    // (but none under 64 bytes).
    if size != size_of::<clone_args>() as u64 {
        return Err(crate::unsupported!(EINVAL, "clone3 of {size} bytes"));
    }
    let a: clone_args = mm::read_struct(args)?;
    if a.set_tid | a.set_tid_size != 0 {
        return Err(crate::unsupported!(EINVAL, "clone3's set_tid"));
    }
    if a.flags & !(CLONE_LEGACY_FLAGS | CLONE_CLEAR_SIGHAND) != 0 {
        return Err(crate::unsupported!(EINVAL, "clone3 flags {:#x}", a.flags));
    }
    if (a.stack == 0) != (a.stack_size == 0) {
        return Err(EINVAL);
    }
    // clone's stack is where the stack pointer starts: the range's top.
    let flags = a.flags | a.exit_signal & CSIGNAL as u64;
    clone(regs, flags, a.stack.wrapping_add(a.stack_size), a.parent_tid, a.child_tid, a.tls)
}

/// exit: the thread ends, and its process with its last thread.
pub fn exit(code: u64) -> Result<u64> {
    let me = current();
    if me.clear_child_tid != 0 {
        // At a bad address, the tid stays, as on Linux.
        mm::write_if_mapped(me.clear_child_tid, &0u32);
        futex_wake(futex_key(me.clear_child_tid, 0), 1);
        // Its joiner waits on that futex; nothing else waits for it.
    }
    me.run = Run::Exited;
    let (pid, shared) = (me.pid(), core::mem::take(&mut me.shared));
    if threads_of(pid).next().is_some() {
        // Its process's signals go on, each to a thread as `send` picks
        // one: one that doesn't block it if there is, queued to see it (a
        // signal it doesn't block ends its wait).
        signal::signals(shared).for_each(|sig| signal::send(pid, sig, None));
        return Ok(0);
    }
    end_process(exited_with(code))
}

pub fn wait4(pid: u64, status: u64, options: u64) -> Result<u64> {
    let Some(child) = wait_child(pid as i32, options as u32)? else {
        return Ok(0);
    };
    mm::write_unless_null(status, &child.status)?;
    Ok(child.pid as u64)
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
    if let Some(child) = wait_child(pid, options as u32)? {
        siginfo[0] = SIGCHLD as u64; // si_signo, si_errno
        siginfo[1..].copy_from_slice(&child_info(child));
    }
    mm::write_unless_null(info, &siginfo)?;
    Ok(0)
}

/// The process's part of execve, once the new program is loaded: its
/// other threads end (it keeps its pid), its close-on-exec fds close, its
/// handlers are reset, and the old program's thread state goes with it;
/// its vfork parent may go on.
pub fn begin_new_exec() {
    let t = current();
    let p = process();
    // Its other threads end, their waits stale, their process's signals
    // pending on this one.
    for other in threads_of(p.pid).filter(|other| other.tid != t.tid) {
        t.pending |= other.shared;
        t.shared |= core::mem::take(&mut other.shared);
        other.run = Run::Exited;
    }
    fd::close_on_exec();
    p.actions = signal::after_exec(&p.actions);
    t.saved_sigmask = None;
    // The old program's alternate stack and tid word are gone with it.
    t.sigaltstack = AltStack::default();
    t.clear_child_tid = 0;
    t.arch = Context::default();
    t.arch.restore();
    unpark(Key::Vfork { child: p.pid }, 1, Ok(p.pid as u64));
}

/// The wait status of a process that exited with `code`.
pub(crate) fn exited_with(code: u64) -> u32 {
    (code as u32 & 0xff) << EXIT_SHIFT
}

/// The current process ends, all its threads, with wait `status`: an exit
/// code, or the signal that killed it. When pid 1 ends, the VM does (128 +
/// the signal, as a shell reports it).
pub(crate) fn end_process(status: u32) -> Result<u64> {
    mm::put_all_back(); // what a syscall absorbed, before its space goes
    let p = process();
    if p.pid == 1 {
        let code = match status & TERMSIG {
            0 => status >> EXIT_SHIFT,
            sig => 128 + sig,
        };
        hypercall::exit(code as u64);
    }
    sched::set_alarm(0);
    threads_of(p.pid).for_each(|t| t.run = Run::Exited); // their waits stale
    // Off its page tables first: the last to let go of its space frees them.
    paging::activate(kernook_abi::BOOT_PAGE_TABLES);
    p.state = State::Zombie(status);
    unpark(Key::Vfork { child: p.pid }, 1, Ok(p.pid as u64));
    // Its children go to pid 1, which hears of those ended already, as
    // Linux's reparent_leader tells it (dumb-init reaps only on the SIGCHLD
    // it waits for); then its parent hears of it. Each child is reaped now
    // if its parent ignores SIGCHLD.
    let mut ended = Vec::new(); // allocated only for an ended child
    for c in processes().filter(|c| c.ppid == p.pid) {
        c.ppid = 1;
        if let State::Zombie(status) = c.state {
            ended.push((1, c.pid, status));
        }
    }
    let own = (p.ppid, p.pid, status);
    for (parent, child, status) in ended.into_iter().chain([own]) {
        if signal::sigchld(parent, child, status) {
            TASKS.get().processes.retain(|c| c.get().pid != child);
        }
        sched::wake(Key::Process(parent));
    }
    Ok(0)
}

/// A child that has ended (`pid`, or any if it is 0 or less), reaped
/// unless WNOWAIT; None if WNOHANG finds none.
fn wait_child(pid: i32, options: u32) -> Result<Option<ChildExit>> {
    let me = process().pid;
    let table = &mut TASKS.get().processes;
    let wanted = |p: &ProcessRef| {
        let p = p.get();
        p.ppid == me && (pid <= 0 || p.pid == pid as u32)
    };
    let zombie = table.iter().position(|p| wanted(p) && matches!(p.get().state, State::Zombie(_)));
    let Some(i) = zombie else {
        return if !table.iter().any(wanted) {
            Err(ECHILD)
        } else if options & WNOHANG != 0 {
            Ok(None)
        } else {
            sched::wait_on(Key::Process(me)); // a child's end wakes it
            Err(BLOCK)
        };
    };
    let child = table[i].get();
    let State::Zombie(status) = child.state else { unreachable!() };
    let found = ChildExit { pid: child.pid, status };
    if options & WNOWAIT == 0 {
        table.remove(i);
    }
    Ok(Some(found))
}

/// A child's end as SIGCHLD's siginfo words after si_signo (and waitid's):
/// si_code, then si_pid and si_uid, si_status: the exit code, or the signal
/// that killed it.
pub(crate) fn child_info(ChildExit { pid, status }: ChildExit) -> [u64; 3] {
    match status & TERMSIG {
        0 => [CLD_EXITED as u64, pid as u64, status as u64 >> EXIT_SHIFT],
        sig => [CLD_KILLED as u64, pid as u64, sig as u64],
    }
}

// ## Ids and groups

pub fn set_tid_address(addr: u64) -> Result<u64> {
    current().clear_child_tid = addr;
    gettid()
}

pub fn getpid() -> Result<u64> {
    Ok(process().pid as u64)
}

pub fn gettid() -> Result<u64> {
    Ok(current().tid as u64)
}

pub fn getppid() -> Result<u64> {
    Ok(process().ppid as u64)
}

/// getpgid: `pid`'s group (0 for this process's). A thread's tid, which
/// names its process on Linux, isn't looked up: no traced program asks.
pub fn getpgid(pid: u64) -> Result<u64> {
    if pid == 0 {
        return Ok(process().pgid as u64);
    }
    // Without the pid, so a run logs it once.
    let missing = || crate::unsupported!(ESRCH, "getpgid of a pid not a process (or a thread)");
    Ok(find(pid as u32).ok_or_else(missing)?.pgid as u64)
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

/// setsid: a new session, and group, led by this process, without a
/// controlling terminal (one session is kept, so only those change).
pub fn setsid() -> Result<u64> {
    setpgid(0, 0)?;
    process().tty = Weak::new();
    getpid()
}

// ## Limits, usage, and settings

/// Limits are fixed: an 8 MiB stack (its VMA's size), Docker's 524,288
/// files hard, the rest unlimited; only the soft limit on files (at first
/// Docker's 1,024) can be changed, up to the hard (past it, EPERM).
pub fn prlimit64(resource: u64, new: u64, old: u64) -> Result<u64> {
    let (cur, max) = match resource as u32 {
        RLIMIT_STACK => (mm::STACK_SIZE, u64::MAX),
        RLIMIT_NOFILE => (process().nofile as u64, fd::MAX_FDS as u64),
        _ => (u64::MAX, u64::MAX),
    };
    if resource as u32 == RLIMIT_NOFILE && new != 0 {
        let [soft, hard] = mm::read_struct::<[u64; 2]>(new)?;
        let refused = if soft > hard { EINVAL } else { EPERM };
        if soft > hard || hard > fd::MAX_FDS as u64 {
            return Err(refused);
        }
        process().nofile = soft as usize;
    }
    mm::write_unless_null(old, &[cur, max])?;
    Ok(0)
}

/// struct rusage: no usage counted (the benchmarks count instructions).
pub fn getrusage(usage: u64) -> Result<u64> {
    mm::bytes_mut(usage, size_of::<rusage>())?.fill(0);
    Ok(0)
}

/// prctl: a thread's name is kept; other settings change nothing here (a
/// signal at the parent's exit, no new privileges, ...) and succeed, as
/// on Linux for root; what isn't here is EINVAL, as for an option Linux
/// lacks.
pub fn prctl(option: u64, arg: u64) -> Result<u64> {
    match option as u32 {
        PR_SET_NAME => {
            // Its first 15 bytes if it is longer, as Linux's strncpy_from_user.
            let name = match mm::cstr(arg, COMM_LEN, ENAMETOOLONG) {
                Err(ENAMETOOLONG) => mm::read_bytes(arg, COMM_LEN)?,
                name => name?,
            };
            set_comm(name);
            Ok(0)
        }
        PR_SET_PDEATHSIG | PR_SET_DUMPABLE | PR_SET_NO_NEW_PRIVS | PR_SET_KEEPCAPS => Ok(0),
        PR_GET_DUMPABLE => Ok(1),
        PR_GET_NAME => {
            mm::write_struct(arg, &current().comm)?;
            mm::write_struct(arg + COMM_LEN as u64, &0u8).map(|_| 0)
        }
        _ => Err(crate::unsupported!(EINVAL, "prctl {option}")),
    }
}

/// A container's root's capabilities, Docker's defaults but CAP_NET_RAW
/// (a raw socket is missing), effective and permitted.
const CAPABILITIES: u32 = 0xa80405fb;

/// capget: libcap's (iputils' ping asks before its ping socket), version
/// 3's, two words a set; another version is EINVAL, the header then saying
/// version 3 (with no data, 0: libcap asks the version so). Every process
/// has the same.
pub fn capget(header: u64, data: u64) -> Result<u64> {
    let version: u32 = mm::read_struct(header)?;
    if version != _LINUX_CAPABILITY_VERSION_3 {
        mm::write_struct(header, &_LINUX_CAPABILITY_VERSION_3)?;
        return if data == 0 { Ok(0) } else { Err(EINVAL) };
    }
    // Effective, permitted, inheritable: the low words, then the high.
    mm::write_unless_null(data, &[CAPABILITIES, CAPABILITIES, 0, 0, 0, 0])?;
    Ok(0)
}

/// Name the running thread `name`, cut to fit `comm`.
pub(crate) fn set_comm(name: &[u8]) {
    let n = name.len().min(COMM_LEN);
    let comm = &mut current().comm;
    *comm = [0; COMM_LEN];
    comm[..n].copy_from_slice(&name[..n]);
}

// ## Whom a process acts as
//
// Whom a process acts as: its user and group ids (real, effective, and
// saved), and the syscalls that read and change them. Root at first; apt
// drops to its own user and checks it can't come back.

/// Root at first.
#[derive(Clone, Copy, Default)]
pub struct Cred {
    pub ruid: u32,
    pub euid: u32,
    pub suid: u32,
    pub rgid: u32,
    pub egid: u32,
    pub sgid: u32,
}

/// Which ids a syscall takes: the user's or the group's.
pub enum IdKind {
    User,
    Group,
}

impl Cred {
    /// The user's three ids (real, effective, saved); `Group`, the group's.
    fn triple(&mut self, kind: IdKind) -> [&mut u32; 3] {
        match kind {
            IdKind::User => [&mut self.ruid, &mut self.euid, &mut self.suid],
            IdKind::Group => [&mut self.rgid, &mut self.egid, &mut self.sgid],
        }
    }
}

/// getresuid and getresgid.
pub fn getresid(kind: IdKind, ptrs: [u64; 3]) -> Result<u64> {
    let ids = process().cred.triple(kind).map(|id| *id);
    for (p, value) in ptrs.into_iter().zip(ids) {
        mm::write_struct(p, &value)?;
    }
    Ok(0)
}

/// setuid and setgid: root sets all three ids, others the effective one.
pub fn setid(kind: IdKind, value: u64) -> Result<u64> {
    let new = if process().cred.euid == 0 { [value; 3] } else { [u64::MAX, value, u64::MAX] };
    setresid(kind, new)
}

/// setresuid and setresgid (-1: unchanged). Only root (effective uid 0)
/// may pick ids it doesn't already have, so a process that dropped all
/// three can't come back (apt checks that).
pub fn setresid(kind: IdKind, new: [u64; 3]) -> Result<u64> {
    let cred = &mut process().cred;
    let root = cred.euid == 0;
    let ids = cred.triple(kind);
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

/// The current process's credentials, as SCM_CREDENTIALS gives them: its
/// pid and effective uid and gid.
pub fn ucred() -> ucred {
    let p = process();
    ucred { pid: p.pid, uid: p.cred.euid, gid: p.cred.egid }
}

/// After execve of `inode`: a set-user-ID program runs as the file's owner
/// (sudo checks it is root), and the saved uid is the effective one, as
/// POSIX's exec has it. A set-group-ID program's group isn't taken.
pub fn exec_ids(inode: &Inode) {
    let perm = inode.perm();
    if perm.mode & (S_ISGID | S_IXGRP) == (S_ISGID | S_IXGRP) {
        crate::missing!("set-group-ID exec (not taken)");
    }
    let cred = &mut process().cred;
    if perm.mode & S_ISUID != 0 {
        cred.euid = perm.uid;
    }
    cred.suid = cred.euid;
}
