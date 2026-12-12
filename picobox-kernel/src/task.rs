//! Processes and threads (scheduling them is sched.rs's), their limits,
//! usage, and settings, and whom a process acts as.
//!
//! A `Process` is what its threads share: its pid (its first thread's
//! tid), parent, group, handlers, alarm timer, address space, and files,
//! or its exit status. A `Thread` is its own registers, signal mask, and
//! where it is (`Run`): ready, waiting, or exited.
//!
//! Sections, in order:
//! - Processes and threads: `Process`, `Thread`, `TASKS`, and finding them.
//! - Made, replaced, ended, waited for: clone, exec's part, exit, wait.
//! - Ids and groups.
//! - Limits, usage, and settings.
//! - Whom a process acts as: its user and group ids.

use crate::arch::{Context, Regs};
use crate::pty::Pty;
use crate::sched;
use crate::signal::{self, ProcessSignals, ThreadSignals};
use crate::wait::{self, BLOCK, Key, Run, Waits, Wake, futex_key, futex_wake, wake_some};
use crate::{Result, Unchecked, fd, hypercall, mm, paging, time, user};
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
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
    pub(crate) signals: ProcessSignals,
    pub(crate) state: State,
    /// Whom it acts as: its threads' (glibc and musl change every thread's
    /// at once, which Linux keeps per thread).
    pub(crate) cred: Cred,
    /// Its controlling terminal (pty.rs); none if it doesn't upgrade.
    pub(crate) tty: Weak<RefCell<Pty>>,
}

pub(crate) enum State {
    /// Its space (a vfork child shares its parent's; pid 1's is its exec's) and files.
    Live { mm: Option<mm::MmRef>, files: fd::Files },
    /// Its wait status, once it has exited: a zombie until waited for.
    Zombie(u32),
}

type ProcessRef = Rc<Unchecked<Process>>;

pub(crate) struct Thread {
    pub(crate) tid: u32,
    pub(crate) process: ProcessRef,
    pub(crate) run: Run = Run::Ready,
    /// Zeroed and woken at exit (set_tid_address, CLONE_CHILD_CLEARTID).
    clear_child_tid: u64 = 0,
    /// Where to write its tid when it first runs (CLONE_CHILD_SETTID): then
    /// it runs in its own memory, a fork's copy or not.
    pub(crate) set_child_tid: u64 = 0,
    pub(crate) signals: ThreadSignals = ThreadSignals { .. },
    /// What its syscall waits on (sched.rs's).
    pub(crate) waits: Waits = Waits { .. },
    /// Its last wait's number (`wait::enlist`; 0: none yet): its entries
    /// in the waiters' lists with another, or once it waits no more, are
    /// stale. 32 bits, so the thread fits 1,216 bytes (a wrap: `wake_some`).
    pub(crate) wait_id: u32 = 0,
    /// In the run queue (`sched.rs`'s `Sched.queue`).
    pub(crate) queued: bool = false,
    /// Its name (comm), NUL-padded: its creator's, then the basename of the
    /// path exec was given (a script's, not its interpreter's: pgrep finds
    /// it so), or what PR_SET_NAME set (Python's thread names).
    pub(crate) comm: [u8; COMM_LEN],
    pub(crate) context: Context,
}

/// A thread's name's room: Linux's TASK_COMM_LEN, 16, less its NUL,
/// which its readers (/proc, PR_GET_NAME) add as they copy it out.
pub(crate) const COMM_LEN: usize = 15;

// A thread's slot in `Tasks.threads`, copied as the table grows.
const _: () = assert!(size_of::<Thread>() <= 1216);

impl Thread {
    fn new(tid: u32, process: ProcessRef, comm: [u8; COMM_LEN]) -> Thread {
        Thread { tid, process, comm, context: Context::default(), .. }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.process.get().pid
    }

    pub(crate) fn is_live(&self) -> bool {
        !matches!(self.run, Run::Exited)
    }
}

/// Every thread and process (the scheduler's own state is sched.rs's).
#[repr(C)] // `current` first: the host's trace reads it (picobox-host/src/profile.rs)
pub(crate) struct Tasks {
    /// The running thread's slot in `threads`.
    pub(crate) current: Cell<usize> = Cell::new(0),
    /// Every thread in a slot it keeps for life, so `current` stays valid;
    /// an exited thread's slot is free for a new one once out of the run
    /// queue (`Thread.queued`).
    pub(crate) threads: Vec<Thread> = Vec::new(),
    /// Every process, live or a zombie, in the order they were made.
    processes: Vec<ProcessRef> = Vec::new(),
    next_tid: u32 = 2,
}

pub(crate) static TASKS: Unchecked<Tasks> = Unchecked::new(Tasks { .. });

/// The first process, pid 1, is the one running at boot.
/// Its space comes with the program it execs.
pub fn init(files: fd::Files) {
    let state = State::Live { mm: None, files };
    let (signals, cred) = (ProcessSignals::default(), Cred::default());
    let first = Process { pid: 1, ppid: 0, pgid: 1, signals, state, cred, tty: Weak::new() };
    let first = Rc::new(Unchecked::new(first));
    let tasks = TASKS.get();
    tasks.processes.push(first.clone());
    tasks.threads.push(Thread::new(1, first, [0; COMM_LEN]));
}

/// The running thread.
pub(crate) fn current() -> &'static mut Thread {
    let tasks = TASKS.get();
    &mut tasks.threads[tasks.current.get()]
}

/// The running thread's process.
pub(crate) fn process() -> &'static mut Process {
    current().process.get()
}

/// The live threads of process `pid`.
pub(crate) fn threads_of(pid: u32) -> impl Iterator<Item = &'static mut Thread> {
    TASKS.get().threads.iter_mut().filter(move |t| t.is_live() && t.pid() == pid)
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

// ## Made, replaced, ended, waited for

/// clone's flags: glibc's clone() takes an int, whose register's upper half
/// the x86-64 ABI leaves undefined (Linux's lower_32_bits); clone3's are 64
/// bits.
pub const CLONE_LEGACY_FLAGS: u64 = u32::MAX as u64;

/// A wait status: the signal that killed the process in its low bits, or
/// else its exit code above them.
const TERMSIG: u32 = 0x7f;
const EXIT_SHIFT: u32 = 8;

/// A child that ended, its real uid (its siginfo's `si_uid`, as Linux's),
/// and its wait status.
#[derive(Clone, Copy, Default)]
pub(crate) struct ChildExit {
    pub(crate) pid: u32,
    pub(crate) uid: u32,
    pub(crate) status: u32,
}

/// Linux's ceiling on pid_max (PID_MAX_LIMIT): every tid is below it.
const PID_MAX: u32 = 4_194_304;
/// Where tids start again past it, as Linux's (RESERVED_PIDS).
const PID_WRAP: u32 = 300;

/// The next tid no one holds: no live thread, no process (a zombie too),
/// and no group. Programs keep a pid as a number below pid_max (Trinity
/// checks its children's), so the count wraps.
fn new_tid(tasks: &mut Tasks) -> u32 {
    loop {
        let tid = tasks.next_tid;
        tasks.next_tid = if tid + 1 == PID_MAX { PID_WRAP } else { tid + 1 };
        let thread_holds = tasks.threads.iter().any(|t| t.is_live() && t.tid == tid);
        let mut processes = tasks.processes.iter().map(|p| p.get());
        let process_holds = processes.any(|p| p.pid == tid || p.pgid == tid);
        if !thread_holds && !process_holds {
            return tid;
        }
    }
}

/// fork, vfork, and threads (clone with CLONE_THREAD). A new process gets a
/// copy of the memory (with CLONE_VM, the same) and of the file table,
/// sharing the open files; a thread, its process's.
pub fn clone(regs: &Regs, flags: u64, stack: u64, ptid: u64, ctid: u64, tls: u64) -> Result<u64> {
    if let Some(child) = wait::vfork_answered() {
        return Ok(child);
    }
    let has = |flag: u32| flags as u32 & flag != 0;
    // pid 1 has no parent to give its child, as Linux's: one with none
    // would panic the kernel as it ends (`signal::sigchld`).
    if has(CLONE_PARENT) && process().pid == 1 {
        return Err(EINVAL);
    }
    if has(CLONE_FILES) && !has(CLONE_THREAD) {
        return Err(missing!(EINVAL, "CLONE_FILES for a new process"));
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
    if has(not_here) {
        return Err(missing!(EINVAL, "clone flags {:#x}", flags as u32 & not_here));
    }
    // clone3's (glibc's posix_spawn): the handlers as exec leaves them; a
    // thread's are its process's, so Linux refuses it one.
    let clear = flags & CLONE_CLEAR_SIGHAND != 0;
    if clear && has(CLONE_THREAD) {
        return Err(EINVAL);
    }
    // As arch_prctl's: the switch's wrmsr would fault on a non-canonical base.
    if has(CLONE_SETTLS) && tls >= crate::mm::TASK_SIZE_MAX {
        return Err(EPERM);
    }
    let exit_signal = flags as u32 & CSIGNAL;
    if !has(CLONE_THREAD) && exit_signal != SIGCHLD {
        missing!("a child's exit signal {exit_signal} (SIGCHLD sent)");
    }
    // Before any borrow of the task table: forking the space reaches it
    // (`mm::mm`).
    let forked = if !has(CLONE_THREAD) && !has(CLONE_VM) { Some(mm::fork()) } else { None };
    let tasks = TASKS.get();
    let tid = new_tid(tasks);
    let me = &mut tasks.threads[tasks.current.get()]; // not `current()`: `tasks` is held
    let process = if has(CLONE_THREAD) {
        if !has(CLONE_VM) || !has(CLONE_FILES) {
            missing!("a thread without CLONE_VM or CLONE_FILES (shares them)");
        }
        me.process.clone()
    } else {
        let p = me.process.get();
        let State::Live { mm, files } = &p.state else { unreachable!() };
        let child = Process {
            pid: tid,
            ppid: if has(CLONE_PARENT) { p.ppid } else { p.pid },
            pgid: p.pgid,
            signals: signal::for_new_process(&p.signals, clear),
            state: State::Live { mm: forked.or_else(|| mm.clone()), files: files.clone() },
            cred: p.cred,
            tty: p.tty.clone(),
        };
        let child = Rc::new(Unchecked::new(child));
        tasks.processes.push(child.clone());
        child
    };
    let mut t = Thread::new(tid, process, me.comm);
    me.context.save_fpu();
    t.context = me.context.clone();
    t.context.regs = regs.clone();
    t.context.regs.rax = 0;
    if stack != 0 {
        t.context.regs.rsp = stack;
    }
    if has(CLONE_SETTLS) {
        t.context.fs_base = tls;
    }
    t.clear_child_tid = if has(CLONE_CHILD_CLEARTID) { ctid } else { 0 };
    t.set_child_tid = if has(CLONE_CHILD_SETTID) { ctid } else { 0 };
    let own_stack = has(CLONE_VM) && !has(CLONE_VFORK);
    t.signals = signal::for_new_thread(&me.signals, own_stack);
    if has(CLONE_VFORK) {
        wait::vfork_wait(me, tid);
    }
    // The first exited thread's slot not in the run queue (one there would
    // be queued twice), or a new one.
    let free = tasks.threads.iter().position(|t| !t.is_live() && !t.queued);
    let slot = free.unwrap_or(tasks.threads.len());
    match free {
        Some(_) => tasks.threads[slot] = t,
        None => tasks.threads.push(t),
    }
    sched::make_runnable(slot);
    // After the table's last borrow: a fault writing the program enters it.
    // At a bad address, not written, the child made anyway, as on Linux.
    if has(CLONE_PARENT_SETTID) {
        user::write_if_mapped(ptid, &tid);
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
        return Err(missing!(EINVAL, "clone3 of {size} bytes"));
    }
    // Before the args are read: the vfork child, in the same memory, may
    // have changed them.
    if let Some(child) = wait::vfork_answered() {
        return Ok(child);
    }
    let a: clone_args = user::read_struct(args)?;
    if a.set_tid | a.set_tid_size != 0 {
        return Err(missing!(EINVAL, "clone3's set_tid"));
    }
    if a.flags & !(CLONE_LEGACY_FLAGS | CLONE_CLEAR_SIGHAND) != 0 {
        return Err(missing!(EINVAL, "clone3 flags {:#x}", a.flags));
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
        user::write_if_mapped(me.clear_child_tid, &0u32);
        futex_wake(futex_key(me.clear_child_tid, 0), 1);
        // Its joiner waits on that futex; nothing else waits for it.
    }
    wait::exit(me);
    // Its vfork parent must not wait for good once the thread clone made
    // is gone, though its process lives on (a first thread leaving before
    // the others) or never was its own (a CLONE_THREAD one).
    wake_some(Key::Vfork(me.tid), 1, Wake::Sync);
    if threads_of(me.pid()).next().is_some() {
        return Ok(0);
    }
    end_process(exited_with(code))
}

/// A struct rusage, as wait4, waitid, and getrusage write one: no times or
/// counts kept.
const NO_USAGE: [u8; size_of::<rusage>()] = [0; size_of::<rusage>()];

pub fn wait4(pid: u64, status: u64, options: u64, usage: u64) -> Result<u64> {
    let Some(child) = wait_child(pid as i32, options as u32)? else {
        return Ok(0);
    };
    user::write_unless_null(status, &child.status)?;
    user::write_unless_null(usage, &NO_USAGE)?;
    Ok(child.pid as u64)
}

/// waitid, for a child (P_PID) or any (P_ALL) that exited (WEXITED: no
/// child stops), as asyncio's child watcher waits, with WNOWAIT before it
/// reaps with waitpid. Linux writes only the fields up to si_status, all
/// zeros when WNOHANG finds none; so does this.
pub fn waitid(idtype: u64, id: u64, info: u64, options: u64, usage: u64) -> Result<u64> {
    let pid = match idtype as u32 {
        P_ALL => -1,
        P_PID => id as i32,
        _ => return Err(missing!(EINVAL, "waitid's idtype {idtype}")),
    };
    let mut siginfo = [0u64; 4];
    if let Some(child) = wait_child(pid, options as u32)? {
        siginfo = child_info(child);
        user::write_unless_null(usage, &NO_USAGE)?;
    }
    user::write_unless_null(info, &siginfo)?;
    Ok(0)
}

/// The process's part of execve, once the new program is loaded: its
/// other threads end (it keeps its pid, its thread taking it as its tid),
/// its close-on-exec fds close, its handlers are reset, and the old
/// program's thread state goes with it; its vfork parent may go on.
pub fn begin_new_exec() {
    // First: an fd's `Drop` takes the process, so before `t` and `p` are.
    fd::close_on_exec();
    let t = current();
    let p = process();
    // Its other threads end, their waits stale, their own signals with
    // them (the process's stay).
    for other in threads_of(p.pid).filter(|other| other.tid != t.tid) {
        wait::exit(other);
    }
    // The new program's one thread has the pid as its tid (gettid,
    // tgkill(pid, pid)), whichever thread called exec.
    t.tid = p.pid;
    signal::reset_for_exec(&mut p.signals, &mut t.signals);
    // The old program's tid word is gone with it.
    t.clear_child_tid = 0;
    t.context = Context::default();
    t.context.restore_fpu_and_bases();
    wake_some(Key::Vfork(p.pid), 1, Wake::Sync);
}

/// The wait status of a process that exited with `code`.
pub(crate) fn exited_with(code: u64) -> u32 {
    (code as u32 & 0xff) << EXIT_SHIFT
}

/// The exit code a shell reports for wait `status`: the code, or 128 +
/// the signal that killed it.
pub(crate) fn code_of(status: u32) -> u32 {
    match status & TERMSIG {
        0 => status >> EXIT_SHIFT,
        sig => 128 + sig,
    }
}

/// The current process ends, all its threads, with wait `status`: an exit
/// code, or the signal that killed it. When pid 1 ends, the VM does
/// (`code_of` its status).
pub(crate) fn end_process(status: u32) -> Result<u64> {
    user::put_back(0); // what a syscall absorbed, before its space goes
    let pid = process().pid;
    if pid == 1 {
        hypercall::exit(code_of(status) as u64);
    }
    time::set_alarm(pid, 0);
    threads_of(pid).for_each(wait::exit); // their waits stale
    // Off its page tables first: the last to let go of its space frees them.
    paging::activate(picobox_abi::BOOT_PAGE_TABLES.0);
    // Its fds close first, while it is still live: an fd's `Drop` takes
    // the process (`process()`), so `p` is taken again after.
    fd::close_range(0, u32::MAX);
    let p = process();
    p.state = State::Zombie(status);
    // Before `processes()`, which takes `p` again.
    let own = (p.ppid, child_exit(p).unwrap()); // a zombie now
    wake_some(Key::Vfork(pid), 1, Wake::Sync);
    // Its children go to pid 1, which hears of those ended already, as
    // Linux's reparent_leader tells it (dumb-init reaps only on the SIGCHLD
    // it waits for); then its parent hears of it. Each child is reaped now
    // if its parent ignores SIGCHLD.
    let mut ended = Vec::new(); // allocated only for an ended child
    for c in processes().filter(|c| c.ppid == pid) {
        c.ppid = 1;
        ended.extend(child_exit(c).map(|child| (1, child)));
    }
    for (parent, child) in ended.into_iter().chain([own]) {
        if signal::sigchld(parent, child) {
            TASKS.get().processes.retain(|c| c.get().pid != child.pid);
        }
        wait::wake(Key::Process(parent), wait::Wake::Sync);
    }
    Ok(0)
}

/// A child that has ended (`pid`; any if -1; any in this process's group
/// if 0, in group -`pid` if less), reaped unless WNOWAIT; None if WNOHANG
/// finds none.
pub(crate) fn wait_child(pid: i32, options: u32) -> Result<Option<ChildExit>> {
    let (me, my_group) = (process().pid, process().pgid);
    let table = &mut TASKS.get().processes;
    let wanted = |p: &ProcessRef| {
        let p = p.get();
        let named = match pid {
            -1 => true,
            0 => p.pgid == my_group,
            ..-1 => p.pgid == pid.unsigned_abs(),
            _ => p.pid == pid as u32,
        };
        p.ppid == me && named
    };
    let exit = |(i, p): (usize, &ProcessRef)| Some((i, child_exit(p.get())?));
    let zombie = table.iter().enumerate().filter(|(_, p)| wanted(p)).find_map(exit);
    let Some((i, found)) = zombie else {
        return if !table.iter().any(wanted) {
            Err(ECHILD)
        } else if options & WNOHANG != 0 {
            Ok(None)
        } else {
            wait::wait_on(Key::Process(me)); // a child's end wakes it
            Err(BLOCK)
        };
    };
    if options & WNOWAIT == 0 {
        table.remove(i);
    }
    Ok(Some(found))
}

/// `p`'s end, once it has exited (a zombie).
fn child_exit(p: &Process) -> Option<ChildExit> {
    let State::Zombie(status) = p.state else { return None };
    Some(ChildExit { pid: p.pid, uid: p.cred.ruid, status })
}

/// A child's end as SIGCHLD's siginfo, its first four words (waitid's
/// too): si_signo and si_errno, si_code, then si_pid and si_uid,
/// si_status: the exit code, or the signal that killed it.
pub(crate) fn child_info(ChildExit { pid, uid, status }: ChildExit) -> [u64; 4] {
    let signo = SIGCHLD as u64; // si_errno 0
    let pid_and_uid = signal::sender(pid, uid);
    match status & TERMSIG {
        0 => [signo, CLD_EXITED as u64, pid_and_uid, status as u64 >> EXIT_SHIFT],
        sig => [signo, CLD_KILLED as u64, pid_and_uid, sig as u64],
    }
}

// ## Ids and groups

pub fn set_tid_address(addr: u64) -> Result<u64> {
    current().clear_child_tid = addr;
    Ok(current().tid as u64)
}

/// getpgid: `pid`'s group (0 for this process's). A thread's tid, which
/// names its process on Linux, isn't looked up: no traced program asks.
pub fn getpgid(pid: u64) -> Result<u64> {
    if pid == 0 {
        return Ok(process().pgid as u64);
    }
    // Without the pid, so a run logs it once.
    let missing = || missing!(ESRCH, "getpgid of a pid not a process (or a thread)");
    Ok(find(pid as u32).ok_or_else(missing)?.pgid as u64)
}

/// setpgid: `pid` (0 for this process), itself or a child, into group
/// `pgid` (0 for its own).
pub fn setpgid(pid: u64, pgid: u64) -> Result<u64> {
    let me = process().pid;
    let pid = if pid == 0 { me } else { pid as u32 };
    let p = find(pid).filter(|p| pid == me || p.ppid == me).ok_or(ESRCH)?;
    p.pgid = if pgid == 0 { pid } else { pgid as u32 };
    Ok(0)
}

/// setsid: a new session, and group, led by this process, without a
/// controlling terminal (one session is kept, so only those change); a
/// group's leader can't, as Linux's.
pub fn setsid() -> Result<u64> {
    if process().pgid == process().pid {
        return Err(EPERM);
    }
    setpgid(0, 0)?;
    process().tty = Weak::new();
    Ok(process().pid as u64)
}

/// TIOCSCTTY: `tty` is the calling process's controlling terminal.
pub(crate) fn set_tty(tty: Weak<RefCell<Pty>>) {
    process().tty = tty;
}

// ## Limits, usage, and settings

/// Limits are fixed: an 8 MiB stack (its VMA's size), Docker's 524,288
/// files hard, the rest unlimited; only the soft limit on files (at first
/// Docker's 1,024) can be changed, up to the hard (past it, EPERM); a
/// change to another is dropped, logged as missing.
pub fn prlimit64(resource: u64, new: u64, old: u64) -> Result<u64> {
    let (cur, max) = match resource as u32 {
        RLIMIT_STACK => (mm::STACK_SIZE, u64::MAX),
        RLIMIT_NOFILE => (fd::nofile() as u64, fd::MAX_FDS as u64),
        _ => (u64::MAX, u64::MAX),
    };
    if resource as u32 == RLIMIT_NOFILE && new != 0 {
        let [soft, hard] = user::read_struct::<[u64; 2]>(new)?;
        if soft > hard {
            return Err(EINVAL);
        }
        if hard > fd::MAX_FDS as u64 {
            return Err(EPERM);
        }
        fd::set_nofile(soft as usize);
    } else if new != 0 {
        missing!("prlimit64 setting resource {resource}");
    }
    user::write_unless_null(old, &[cur, max])?;
    Ok(0)
}

/// struct rusage: no usage counted (the benchmarks count instructions).
pub fn getrusage(usage: u64) -> Result<u64> {
    user::write_struct(usage, &NO_USAGE)?;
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
            let name = match user::cstr(arg, COMM_LEN, ENAMETOOLONG) {
                Err(ENAMETOOLONG) => user::read_bytes(arg, COMM_LEN)?,
                name => name?,
            };
            set_comm(name);
            Ok(0)
        }
        PR_SET_PDEATHSIG | PR_SET_DUMPABLE | PR_SET_NO_NEW_PRIVS | PR_SET_KEEPCAPS => Ok(0),
        PR_GET_DUMPABLE => Ok(1),
        PR_GET_NAME => {
            user::write_struct(arg, &current().comm)?;
            user::write_struct(arg + COMM_LEN as u64, &0u8).map(|_| 0)
        }
        _ => Err(missing!(EINVAL, "prctl {option}")),
    }
}

/// arch_prctl's code for gs's base (Linux's asm/prctl.h; linux-raw-sys
/// has only ARCH_SET_FS).
const ARCH_SET_GS: u32 = 0x1001;
const ARCH_GET_GS: u32 = 0x1004;

/// Setting the TLS pointer (fs's base), or gs's base (Thunderbird's
/// wasm2c sandboxes point it at their memory). Kept in the thread's `context`
/// too: with CR4.FSGSBASE off, only this and clone set them, so a switch
/// needn't read them back.
pub fn arch_prctl(arch: &mut Context, code: u64, addr: u64) -> Result<u64> {
    // Wine's exception path reads gs's base back, into `addr`.
    if code as u32 == ARCH_GET_GS {
        user::write_struct(addr, &arch.gs_base)?;
        return Ok(0);
    }
    let base = match code as u32 {
        ARCH_SET_FS => &mut arch.fs_base,
        ARCH_SET_GS => &mut arch.gs_base,
        _ => return Err(missing!(EINVAL, "arch_prctl {code:#x}")),
    };
    // Past the program's half, as Linux refuses it: a non-canonical base
    // would fault our wrmsr.
    if addr >= mm::TASK_SIZE_MAX {
        return Err(EPERM);
    }
    *base = addr;
    arch.write_bases();
    Ok(0)
}

/// A container's root's capabilities, Docker's defaults but CAP_NET_RAW
/// (a raw socket is missing), effective and permitted, and the bounding
/// set (/proc/<pid>/status's CapBnd).
pub const CAPABILITIES: u32 = 0xa80405fb;

/// capget: libcap's (iputils' ping asks before its ping socket), version
/// 3's, two words a set; another version is EINVAL, the header then saying
/// version 3 (with no data, 0: libcap asks the version so). Every process
/// has the same.
pub fn capget(header: u64, data: u64) -> Result<u64> {
    let version: u32 = user::read_struct(header)?;
    if version != _LINUX_CAPABILITY_VERSION_3 {
        user::write_struct(header, &_LINUX_CAPABILITY_VERSION_3)?;
        return if data == 0 { Ok(0) } else { Err(EINVAL) };
    }
    // Effective, permitted, inheritable: the low words, then the high.
    user::write_unless_null(data, &[CAPABILITIES, CAPABILITIES, 0, 0, 0, 0])?;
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
    /// After an exec: a set-user-ID program's owner (`setuid`) is the
    /// effective uid, and the saved uid the effective one, as POSIX's exec
    /// has it.
    pub fn exec(&mut self, setuid: Option<u32>) {
        if let Some(uid) = setuid {
            self.euid = uid;
        }
        self.suid = self.euid;
    }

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
        user::write_struct(p, &value)?;
    }
    Ok(0)
}

/// setuid and setgid: root sets all three ids, others the effective one.
pub fn setid(kind: IdKind, value: u64) -> Result<u64> {
    let id = id_arg(value);
    let new = if process().cred.euid == 0 { [id; 3] } else { [None, id, None] };
    set_ids(kind, new)
}

/// setresuid and setresgid (-1: unchanged).
pub fn setresid(kind: IdKind, new: [u64; 3]) -> Result<u64> {
    set_ids(kind, new.map(id_arg))
}

/// An id argument, an int: -1 leaves the id unchanged.
fn id_arg(id: u64) -> Option<u32> {
    let id = id as u32;
    (id != u32::MAX).then_some(id)
}

/// The real, effective, and saved ids of `kind` set to those `new` has.
/// Only root (effective uid 0) may pick ids it doesn't already have, so a
/// process that dropped all three can't come back (apt checks that).
fn set_ids(kind: IdKind, new: [Option<u32>; 3]) -> Result<u64> {
    let cred = &mut process().cred;
    let root = cred.euid == 0;
    let ids = cred.triple(kind);
    let had = |n: u32| ids.iter().any(|id| **id == n);
    if !root && new.iter().flatten().any(|&n| !had(n)) {
        return Err(EPERM);
    }
    for (old, n) in ids.into_iter().zip(new) {
        *old = n.unwrap_or(*old);
    }
    Ok(0)
}

/// The current process's credentials, as SCM_CREDENTIALS gives them: its
/// pid and effective uid and gid.
pub fn ucred() -> ucred {
    let p = process();
    ucred { pid: p.pid, uid: p.cred.euid, gid: p.cred.egid }
}
