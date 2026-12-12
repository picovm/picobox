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
pub mod signal;

use crate::arch::{FpuState, TrapFrame};
use crate::{BLOCK, Global, Result, fd, host, mm, net, time, user};

use alloc::rc::Rc;
use alloc::vec::Vec;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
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
    /// Its address space and files: a vfork child shares its parent's
    /// space, a CLONE_FILES one its files. None once it exits.
    mm: Option<mm::SpaceRef>,
    files: Option<fd::FilesRef>,
}

type ProcessRef = Rc<Global<Process>>;

struct Thread {
    tid: u32,
    process: ProcessRef,
    /// Whom it acts as: each thread's own, as in Linux (glibc and musl
    /// change them in every thread).
    ids: cred::Ids,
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
    /// The FPU state of each handler it is in, to restore at its return.
    handler_fpus: Vec<FpuState>,
    /// The mask before rt_sigsuspend, for the handler it ends in to restore.
    suspend_mask: Option<u64>,
    frame: TrapFrame,
    fpu: FpuState,
}

/// Where a thread is: what the scheduler, and whatever wakes a thread,
/// match on.
#[derive(Clone, Copy, PartialEq)]
enum Run {
    /// Running, or ready to.
    Ready,
    /// Its frame is at a syscall that blocked, to run again once the event
    /// count has moved past `since` (none: at once, as when switched to or
    /// its deadline passed). A retried wait keeps its first `deadline`.
    Blocked { since: Option<u64>, deadline: Option<u64> },
    /// In FUTEX_WAIT: until a FUTEX_WAKE on the futex, its deadline
    /// (ETIMEDOUT), or a signal.
    Futex { futex: Futex, deadline: Option<u64> },
    /// Asleep: until its deadline, or a signal.
    Sleep { deadline: u64 },
    /// Woken from a futex or a sleep: its syscall returns this when it runs
    /// again.
    Woken(Result<u64>),
    /// A vfork parent: waits until this child execs or exits.
    Vfork(u32),
    /// Gone from the table at the next switch.
    Exited,
}

/// A futex: one in a shared mapping is its physical address, the same in
/// every process mapping it (glibc's process-shared semaphores, which
/// Python's multiprocessing locks are); another is its process's address,
/// as is one FUTEX_PRIVATE_FLAG says no other process sees.
#[derive(Clone, Copy, PartialEq)]
enum Futex {
    Shared(u64),
    Private { pid: u32, addr: u64 },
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
const EXIT_SHIFT: u32 = 8;

impl Thread {
    fn new(tid: u32, process: ProcessRef) -> Thread {
        Thread {
            tid,
            process,
            ids: cred::Ids::default(),
            run: Run::Ready,
            clear_tid: 0,
            set_tid: 0,
            sigaltstack: AltStack::default(),
            sigmask: 0,
            pending: 0,
            child: ChildExit::default(),
            handler_fpus: Vec::new(),
            suspend_mask: None,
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

    /// Whether it can run, `events` being the event count now.
    fn runnable(&self, events: u64) -> bool {
        // A signal it doesn't block ends any wait but a vfork parent's;
        // signal::act_on then ends the syscall, EINTR, or restarts it.
        let signal = self.pending & !self.sigmask != 0;
        match self.run {
            Run::Ready | Run::Woken(_) => true,
            Run::Blocked { since, .. } => signal || since.is_none_or(|s| s < events),
            Run::Futex { .. } | Run::Sleep { .. } => signal,
            Run::Vfork(_) | Run::Exited => false,
        }
    }

    /// When its wait ends anyway, in virtual time.
    fn deadline(&self) -> Option<u64> {
        match self.run {
            Run::Blocked { deadline, .. } | Run::Futex { deadline, .. } => deadline,
            Run::Sleep { deadline } => Some(deadline),
            _ => None,
        }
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
}

static TASKS: Global<Tasks> = Global::new(Tasks {
    threads: Vec::new(),
    processes: Vec::new(),
    current: 0,
    next_tid: 2,
    events: 0,
    yielded: false,
    syscalls: 0,
});

/// The first process, pid 1, is the one running at boot.
/// Its space comes with the program it execs.
pub fn init(files: fd::FilesRef) {
    let first = Process { pid: 1, pgid: 1, files: Some(files), ..Default::default() };
    let first = Rc::new(Global::new(first));
    let tasks = TASKS.get();
    tasks.processes.push(first.clone());
    tasks.threads.push(Thread::new(1, first));
}

/// Whether pid 1 is there yet: fs::init's lookups come before it, and an
/// absolute symlink on their way (some images' /dev/shm) is followed from
/// `fd::root`, which then has no process to ask.
pub fn started() -> bool {
    !TASKS.get().threads.is_empty()
}

/// The running thread.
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

/// The running process's files (`fd::files` is the table itself).
pub fn files_slot() -> &'static mut Option<fd::FilesRef> {
    &mut process().files
}

/// The current process is out of memory: it is killed (SIGKILL, which no
/// one may catch, pid 1 included), as Linux's OOM killer would.
pub fn out_of_memory() {
    cur().pending |= signal::bit(SIGKILL);
}

/// How many threads the current process has.
pub fn threads() -> usize {
    threads_of(process().pid).count()
}

/// `tid` is a live thread of this process.
pub fn is_thread(tid: u32) -> bool {
    threads_of(process().pid).any(|t| t.tid == tid)
}

// Blocking. A syscall that must wait returns BLOCK; `block` rewinds it and
// marks the thread, and the scheduler runs it again when it may get further.

/// Something happened that may unblock a thread: a pipe was written or
/// closed, a process exited.
pub fn notify() {
    TASKS.get().events += 1;
}

/// The event count: a blocked thread retries once it has moved.
pub fn event_count() -> u64 {
    TASKS.get().events
}

/// The current thread's syscall must wait; it runs again later.
pub fn block(frame: &mut TrapFrame) {
    frame.restart_syscall();
    let since = Some(TASKS.get().events);
    match &mut cur().run {
        Run::Blocked { since: s, .. } => *s = since,
        Run::Futex { .. } | Run::Sleep { .. } => {} // until woken
        run => *run = Run::Blocked { since, deadline: None },
    }
}

/// The result for a syscall being retried after its thread was woken.
pub fn woken() -> Option<Result<u64>> {
    let t = cur();
    let Run::Woken(ret) = t.run else { return None };
    t.run = Run::Ready;
    Some(ret)
}

/// The current thread's syscall ended (not to run again).
pub fn syscall_done() {
    let t = cur();
    if let Run::Blocked { .. } = t.run {
        t.run = Run::Ready;
    }
}

/// A wait (poll's, sigtimedwait's) of at most `timeout` ns (none: no
/// limit): `Err(BLOCK)` to wait, or `Ok` once the deadline has passed (at
/// once for 0), and the caller gives up (`time_out` makes the blocked
/// thread retry once it passes). A retried wait keeps
/// the deadline it got first: recomputing a relative timeout on every retry
/// would push it later each time.
pub fn wait_until(timeout: Option<u64>) -> Result<()> {
    let t = cur();
    let first = t.deadline();
    if timeout == Some(0) || first.is_some_and(|when| when <= time::now()) {
        return Ok(());
    }
    let deadline = first.or(timeout.map(|ns| time::deadline(ns, false, CLOCK_MONOTONIC)));
    t.run = Run::Blocked { since: None, deadline };
    Err(BLOCK)
}

/// `t`'s deadline has passed.
fn time_out(t: &mut Thread) {
    match &mut t.run {
        Run::Futex { .. } => t.run = Run::Woken(Err(ETIMEDOUT)),
        Run::Sleep { .. } => t.run = Run::Woken(Ok(0)),
        // A poll: it reports what is ready by now (select also empties its
        // sets), so it runs again, its deadline past.
        Run::Blocked { since, .. } => *since = None,
        _ => {}
    }
}

pub fn sched_yield() -> Result<u64> {
    TASKS.get().yielded = true;
    Ok(0)
}

// Scheduling.

/// A thread that never blocks lets the others run after this many
/// syscalls, as Linux would preempt it (tox's output readers spin on a
/// `select` that returns at once).
const SLICE: u32 = 1000;

/// After a syscall: if the current thread can't go on (or yielded), switch
/// to the next one that can, round robin; if none can, wait (`idle`) until
/// one can. A thread that yielded with nothing else runnable waits like
/// this too, so spinning on sched_yield lets a sleeper wake.
pub fn reschedule(frame: &mut TrapFrame) {
    let tasks = TASKS.get();
    signal::fire_timers();
    for t in tasks.threads.iter_mut().filter(|t| t.deadline().is_some_and(|w| w <= time::now())) {
        time_out(t);
    }
    let events_before = tasks.events;
    let yielded = core::mem::take(&mut tasks.yielded);
    if cur().runnable(events_before) && !yielded {
        tasks.syscalls += 1;
        if tasks.syscalls < SLICE {
            return;
        }
        tasks.syscalls = 0;
        if let Some(i) = next_runnable(events_before) {
            switch(frame, i);
        }
        return;
    }
    let next = loop {
        if let Some(i) = next_runnable(tasks.events) {
            break i;
        }
        // This thread goes on if it can (woken by a ready socket, say), but
        // one that yielded only once something has happened since.
        if cur().runnable(tasks.events) && !(yielded && tasks.events == events_before) {
            break tasks.current;
        }
        if let Some(i) = idle(yielded) {
            break i;
        }
    };
    switch(frame, next);
}

/// The next thread after the current one, round robin, that can run.
fn next_runnable(events: u64) -> Option<usize> {
    let tasks = TASKS.get();
    let n = tasks.threads.len();
    let mut others = (1..n).map(|i| (tasks.current + i) % n);
    others.find(|&i| tasks.threads[i].runnable(events))
}

/// No thread can run: wait for the host sockets programs wait on, up to the
/// earliest timeout (time passes as long as that took), or else jump to
/// that timeout, and return the thread whose wait it ended; or None, to
/// look again. A yielding thread only looks at the sockets (it may be
/// waiting on none) and goes on. With no timeout, the stuck processes are
/// killed.
fn idle(yielded: bool) -> Option<usize> {
    let tasks = TASKS.get();
    let threads = tasks.threads.iter().enumerate();
    let earliest = threads.filter_map(|(i, t)| Some((t.deadline()?, i))).min();
    let timer = signal::next_timer();
    let soonest = [earliest.map(|(when, _)| when), timer].into_iter().flatten().min();
    let left = soonest.map(|when| when.saturating_sub(time::now()));
    // A yielding thread may wait on no socket: look, but don't wait.
    let wait = if yielded { Some(0) } else { left };
    let before_wait = tasks.events;
    if let Some(passed) = net::host::wait(wait) {
        time::jump_to(time::now() + passed);
        if tasks.events != before_wait {
            return None; // a socket is ready
        }
    }
    // A timer first: time jumps to it, and its signal may wake someone.
    if let Some(when) = timer.filter(|&t| earliest.is_none_or(|(w, _)| t <= w)) {
        time::jump_to(when);
        signal::fire_timers();
        return None;
    }
    if let Some((when, i)) = earliest {
        time::jump_to(when);
        time_out(&mut tasks.threads[i]);
        return Some(i);
    }
    if yielded {
        return Some(tasks.current);
    }
    kill_stuck();
    None
}

/// Every thread is blocked for good: nothing (no timeout, socket, or stdin)
/// will wake them. Their processes are killed, as a harness's timeout would
/// kill them, so a live environment's shell (pid 1) reports the command's
/// end and lives on; with pid 1 the one stuck, the run ends, as killed.
fn kill_stuck() {
    let stuck = processes().filter(|p| p.exit.is_none() && p.pid != 1);
    let stuck: Vec<u32> = stuck.map(|p| p.pid).collect();
    if stuck.is_empty() {
        crate::log!("every thread is blocked for good: the run ends, killed");
        host::exit(128 + SIGKILL as u64);
    }
    for pid in stuck {
        let _ = signal::kill(pid as u64, SIGKILL as u64);
    }
}

/// Run thread `next`: save the current one's registers, load `next`'s, and
/// its page tables if its space is another; then drop exited threads from
/// the table (the current one may have been one).
fn switch(frame: &mut TrapFrame, next: usize) {
    let tasks = TASKS.get();
    if next != tasks.current {
        let me = &mut tasks.threads[tasks.current];
        if me.live() {
            me.frame = frame.clone();
            me.fpu.save();
        }
        let old = me.process.get().mm.clone();
        let t = &mut tasks.threads[next];
        let new = t.process.get().mm.as_ref().unwrap();
        if !old.is_some_and(|old| Rc::ptr_eq(&old, new)) {
            new.get().activate();
        }
        // Current from here: a fault writing its memory is in its space.
        tasks.current = next;
        tasks.syscalls = 0;
        if t.set_tid != 0 {
            user::write_struct(core::mem::take(&mut t.set_tid), &t.tid);
        }
        t.fpu.restore();
        *frame = t.frame.clone();
    }
    // Switched to at a syscall that blocked: it runs it again.
    if let Run::Blocked { since, .. } = &mut tasks.threads[next].run {
        *since = None;
    }
    let tid = tasks.threads[next].tid;
    tasks.threads.retain(Thread::live);
    tasks.current = tasks.threads.iter().position(|t| t.tid == tid).unwrap();
}

// Processes: made, replaced, ended, waited for.

/// fork, vfork, and threads (clone with CLONE_THREAD). A new process gets a
/// copy of the memory (with CLONE_VM, the same) and of the file table (with
/// CLONE_FILES, the same), sharing the open files; a thread, its process's.
pub fn clone(
    frame: &TrapFrame,
    flags: u64,
    stack: u64,
    ptid: u64,
    ctid: u64,
    tls: u64,
) -> Result<u64> {
    let has = |flag: u32| flags as u32 & flag != 0;
    let tasks = TASKS.get();
    let tid = tasks.next_tid;
    tasks.next_tid += 1;
    let me = cur();
    let process = if has(CLONE_THREAD) {
        if !has(CLONE_VM) || !has(CLONE_FILES) {
            host::missing(format_args!("a thread without CLONE_VM or CLONE_FILES (shares them)"));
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
            files: Some(if has(CLONE_FILES) { p.files.clone().unwrap() } else { fd::fork() }),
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
    t.ids = me.ids.clone();
    t.sigmask = me.sigmask;
    if has(CLONE_PARENT_SETTID) {
        user::write_struct(ptid, &tid);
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

pub fn execve(frame: &mut TrapFrame, path: u64, argv: u64, envp: u64) -> Result<u64> {
    let argv = user_strings(argv)?;
    let envp = user_strings(envp)?;
    let (entry, sp) = exec::exec(user::path(path)?, argv, envp, false)?;
    let t = cur();
    let p = process();
    // The process's other threads end (it keeps its pid).
    threads_of(p.pid).filter(|other| other.tid != t.tid).for_each(|other| other.run = Run::Exited);
    fd::unshare();
    fd::close_on_exec();
    p.actions = signal::after_exec(&p.actions);
    t.handler_fpus = Vec::new();
    t.suspend_mask = None;
    // The old program's alternate stack and tid word are gone with it.
    t.sigaltstack = AltStack::default();
    t.clear_tid = 0;
    t.fpu = FpuState::default();
    t.fpu.restore();
    *frame = TrapFrame::new(entry, sp);
    release_vfork_parent();
    Ok(0)
}

/// A NULL-terminated array of strings from the program (argv, envp), or
/// none if NULL.
fn user_strings(mut ptr: u64) -> Result<Vec<Vec<u8>>> {
    let mut strings = Vec::new();
    while ptr != 0 {
        let s = user::read_struct::<u64>(ptr);
        if s == 0 {
            break;
        }
        // Linux's MAX_ARG_STRLEN: an agent's command can be a whole file.
        strings.push(user::cstr(s, 32 * 4096, E2BIG)?.to_vec());
        ptr += 8;
    }
    Ok(strings)
}

/// exit: the thread ends, and its process with its last thread.
pub fn exit(code: u64) -> Result<u64> {
    let me = cur();
    // Taken first: at a bad address the write faults, and exit runs again.
    let clear_tid = core::mem::take(&mut me.clear_tid);
    if clear_tid != 0 {
        user::bytes_mut(clear_tid, 4).fill(0);
        futex_wake(futex_at(clear_tid, 0), 1);
    }
    me.run = Run::Exited;
    let others_live = threads() > 0;
    if others_live {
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
        host::exit(match status & TERMSIG {
            0 => status >> EXIT_SHIFT,
            sig => 128 + sig,
        } as u64);
    }
    p.alarm = None;
    threads_of(p.pid).for_each(|t| t.run = Run::Exited);
    // Off this process's page tables before its space is freed.
    crate::arch::activate(worldline_abi::PAGE_TABLES);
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
    if status != 0 {
        user::write_struct(status, &code);
    }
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
        _ => {
            host::missing(format_args!("waitid's idtype {idtype}"));
            return Err(EINVAL);
        }
    };
    let mut siginfo = [0u64; 4];
    if let Some((child, status)) = wait_child(pid, options as u32)? {
        siginfo[0] = SIGCHLD as u64; // si_signo, si_errno
        siginfo[1..].copy_from_slice(&signal::child_info(child, status));
    }
    if info != 0 {
        user::write_u64s(info, &siginfo);
    }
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

// Futexes and sleeps.

fn futex_at(addr: u64, op: u32) -> Futex {
    if op & FUTEX_PRIVATE_FLAG == 0
        && let Some(physical) = mm::futex_key(addr)
    {
        return Futex::Shared(physical);
    }
    Futex::Private { pid: process().pid, addr }
}

/// FUTEX_WAIT sleeps until a FUTEX_WAKE on the same futex (`Futex`), its
/// timeout, or a signal; FUTEX_WAKE wakes up to `val` of its waiters.
pub fn futex(addr: u64, op: u64, val: u64, timeout: u64) -> Result<u64> {
    let op = op as u32;
    let cmd = op & FUTEX_CMD_MASK as u32;
    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let word = user::read_struct::<u32>(addr);
            if word != val as u32 {
                return Err(EAGAIN);
            }
            // FUTEX_WAIT's timeout is relative; FUTEX_WAIT_BITSET's is a
            // time on the monotonic clock, or with FUTEX_CLOCK_REALTIME on
            // the wall clock.
            let realtime = op & FUTEX_CLOCK_REALTIME != 0;
            let clock = if realtime { CLOCK_REALTIME } else { CLOCK_MONOTONIC };
            let deadline =
                time::timeout(timeout).map(|ns| time::deadline(ns, cmd != FUTEX_WAIT, clock));
            cur().run = Run::Futex { futex: futex_at(addr, op), deadline };
            Err(BLOCK)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => Ok(futex_wake(futex_at(addr, op), val)),
        _ => Err(ENOSYS),
    }
}

/// Wake up to `n` threads waiting on `futex`.
fn futex_wake(futex: Futex, n: u64) -> u64 {
    let mut woken = 0;
    for t in TASKS.get().threads.iter_mut() {
        if woken == n {
            break;
        }
        if matches!(t.run, Run::Futex { futex: f, .. } if f == futex) {
            t.run = Run::Woken(Ok(0));
            woken += 1;
        }
    }
    // The woken go first, as with Linux's wakeup preemption: a waker that
    // computes without syscalls would otherwise starve them (V8's compiler
    // threads).
    TASKS.get().yielded |= woken > 0;
    woken
}

/// Sleeping waits until its time comes; other threads run meanwhile, and
/// if none can, time jumps there.
pub fn clock_nanosleep(clock: u64, flags: u64, req: u64) -> Result<u64> {
    let absolute = flags as u32 & TIMER_ABSTIME != 0;
    let deadline = time::deadline(time::timespec(req), absolute, clock as u32);
    cur().run = Run::Sleep { deadline };
    Err(BLOCK)
}
