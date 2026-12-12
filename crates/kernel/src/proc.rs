//! Processes and threads, scheduled cooperatively: a thread runs until a
//! syscall blocks or it exits. A blocking syscall doesn't wait in the
//! kernel: it rewinds to its syscall instruction, and the thread retries it
//! when it next runs, so one kernel stack serves all.
//!
//! A process is a group of threads sharing an address space and files; its
//! pid is its first thread's tid. A CLONE_VM child (vfork) shares its
//! parent's address space too, until it execs or exits. Each thread holds
//! its address space and files; the running thread's are the ones in use.

pub mod exec;

use crate::arch::{Cpu, TrapFrame};
use crate::{BLOCK, Global, Result, fd, mm, net, sys_exit, time};
use crate::{user_bytes, user_bytes_mut, user_cstr, user_str};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

pub mod signal;
use signal::{Actions, AltStack, sigchld};

#[derive(Clone, Copy, PartialEq)]
enum Wait {
    /// Until a FUTEX_WAKE on this futex, or the timeout (ETIMEDOUT).
    Futex(Futex),
    /// Until the timeout.
    Sleep,
}

/// A futex: one in a shared mapping is its physical address, the same in
/// every process mapping it (glibc's process-shared semaphores, which
/// Python's multiprocessing locks are); another is its process's address,
/// as is one FUTEX_PRIVATE_FLAG says no other process sees.
#[derive(Clone, Copy, PartialEq)]
enum Futex {
    Shared(u64),
    Private(u32, u64),
}

fn futex_at(addr: u64, op: u32) -> Futex {
    let shared = if op & FUTEX_PRIVATE_FLAG != 0 { None } else { crate::mm::shared(addr) };
    shared.map_or(Futex::Private(cur().pid, addr), Futex::Shared)
}

/// Whom a thread acts as: its user and group ids (each real, effective,
/// and saved), and supplementary groups. Root at first.
#[derive(Clone, Default)]
struct Ids {
    uid: [u32; 3],
    gid: [u32; 3],
    groups: Vec<u32>,
}

#[derive(Default)]
struct Thread {
    ids: Ids,
    tid: u32,
    pid: u32,
    ppid: u32,
    /// The process's wait status, once it has exited (its first thread).
    zombie: Option<u32>,
    /// Exited: the first thread lingers until its process exits; others go.
    exited: bool,
    /// Blocked when the event count was this; worth retrying once it moved.
    blocked: Option<u64>,
    /// Waiting: in FUTEX_WAIT, or asleep.
    wait: Option<Wait>,
    /// When the wait ends anyway, in virtual time.
    timeout: Option<u64>,
    /// What the blocked syscall returns when retried, once woken.
    woken: Option<Result<u64>>,
    /// Its frame is at a syscall that blocked, to run again (a handler
    /// that comes first ends it, EINTR, or not: see signal::run).
    retry: bool,
    /// Its process's group (kill(-pgid)).
    pgid: u32,
    /// Gave the CPU away (sched_yield): others go first.
    yielded: bool,
    /// Syscalls since it was switched to (see `SLICE`).
    syscalls: u32,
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
    /// For a SIGCHLD waiting: the child's pid and wait status.
    child: (u32, u32),
    /// For a fault's signal: its siginfo's code and address.
    fault: (u32, u64),
    /// The process's handlers, shared by its threads (Linux's sighand).
    actions: Actions,
    /// The FPU state of each handler it is in, to restore at its return.
    handler_cpus: Vec<Cpu>,
    /// The mask before rt_sigsuspend, for the handler it ends in to restore.
    suspend_mask: Option<u64>,
    /// A vfork parent waits until this child execs or exits.
    vfork_child: Option<u32>,
    /// Its address space and files; none once its process exits.
    mm: Option<mm::SpaceRef>,
    files: Option<fd::FilesRef>,
    frame: TrapFrame,
    cpu: Cpu,
}

impl Thread {
    fn new(tid: u32, pid: u32, ppid: u32, files: fd::FilesRef, frame: TrapFrame, cpu: Cpu) -> Self {
        let files = Some(files);
        Thread { tid, pid, ppid, files, frame, cpu, ..Default::default() }
    }

    fn runnable(&self, events: u64) -> bool {
        !self.exited
            && self.vfork_child.is_none()
            // A signal for it ends its wait, or not (signal::run).
            && (self.pending & !self.sigmask != 0
                || self.wait.is_none() && self.blocked.is_none_or(|b| b < events))
    }
}

struct Procs {
    list: Vec<Thread>,
    current: usize,
    next_tid: u32,
    events: u64,
}

static PROCS: Global<Procs> =
    Global::new(Procs { list: Vec::new(), current: 0, next_tid: 2, events: 0 });

/// The first process, pid 1, is the one running at boot.
/// Its space comes with the program it execs.
pub fn init(files: fd::FilesRef) {
    let mut first = Thread::new(1, 1, 0, files, TrapFrame::default(), Cpu::default());
    first.pgid = 1;
    PROCS.get().list.push(first);
}

fn cur() -> &'static mut Thread {
    let procs = PROCS.get();
    &mut procs.list[procs.current]
}

/// The current process is out of memory: it is killed (SIGKILL, which no
/// one may catch, pid 1 included), as Linux's OOM killer would.
pub fn out_of_memory() {
    cur().pending |= signal::bit(SIGKILL);
}

/// The running thread's address space.
pub fn mm() -> &'static mut Option<mm::SpaceRef> {
    &mut cur().mm
}

/// The running thread's files.
pub fn files() -> &'static mut Option<fd::FilesRef> {
    &mut cur().files
}

/// Something happened that may unblock a thread: a pipe was written or
/// closed, a process exited.
pub fn event() {
    PROCS.get().events += 1;
}

/// The event count: a blocked thread retries once it has moved.
pub fn events() -> u64 {
    PROCS.get().events
}

/// The current process's credentials, as SCM_CREDENTIALS gives them: its
/// pid and effective uid and gid.
pub fn cred() -> [u32; 3] {
    let t = cur();
    [t.pid, t.ids.uid[1], t.ids.gid[1]]
}

/// How many threads the current process has.
pub fn threads() -> usize {
    let pid = cur().pid;
    PROCS.get().list.iter().filter(|t| t.pid == pid && !t.exited).count()
}

pub fn getpid() -> Result<u64> {
    Ok(cur().pid as u64)
}

pub fn gettid() -> Result<u64> {
    Ok(cur().tid as u64)
}

/// getuid and geteuid, getgid and getegid: `which` is 0 for the real id,
/// 1 for the effective one.
pub fn getid(gid: bool, which: usize) -> Result<u64> {
    let ids = &cur().ids;
    Ok(if gid { ids.gid } else { ids.uid }[which] as u64)
}

/// getresuid and getresgid.
pub fn getresid(ptrs: [u64; 3], gid: bool) -> Result<u64> {
    let ids = &cur().ids;
    let ids = if gid { ids.gid } else { ids.uid };
    for (p, id) in ptrs.into_iter().zip(ids) {
        user_bytes_mut(p, 4).copy_from_slice(&id.to_le_bytes());
    }
    Ok(0)
}

/// setresuid and setresgid (-1: unchanged). Only root (effective uid 0)
/// may pick ids it doesn't already have, so a process that dropped all
/// three can't come back (apt checks that).
pub fn setresid(new: [u64; 3], gid: bool) -> Result<u64> {
    let ids = &mut cur().ids;
    let root = ids.uid[1] == 0;
    let ids = if gid { &mut ids.gid } else { &mut ids.uid };
    let new = new.map(|n| n as u32);
    if !root && new.iter().any(|&n| n != u32::MAX && !ids.contains(&n)) {
        return Err(EPERM);
    }
    for (id, n) in ids.iter_mut().zip(new) {
        if n != u32::MAX {
            *id = n;
        }
    }
    Ok(0)
}

/// setreuid and setregid: the saved id follows the effective one when the
/// real one changes or the effective one leaves it.
pub fn setreid(real: u64, effective: u64, gid: bool) -> Result<u64> {
    let ids = &cur().ids;
    let old = if gid { ids.gid } else { ids.uid };
    let (r, e) = (real as u32, effective as u32);
    let follows = r != u32::MAX || e != u32::MAX && e != old[0];
    let new_effective = if e == u32::MAX { old[1] as u64 } else { effective };
    let saved = if follows { new_effective } else { u64::MAX };
    setresid([real, effective, saved], gid)
}

/// setuid and setgid: root sets all three ids, others the effective one.
pub fn setid(id: u64, gid: bool) -> Result<u64> {
    let root = cur().ids.uid[1] == 0;
    setresid(if root { [id; 3] } else { [u64::MAX, id, u64::MAX] }, gid)
}

pub fn getgroups(size: u64, list: u64) -> Result<u64> {
    let groups = &cur().ids.groups;
    match size as usize {
        0 => {}
        n if n < groups.len() => return Err(EINVAL),
        _ => {
            let bytes: Vec<u8> = groups.iter().flat_map(|g| g.to_le_bytes()).collect();
            user_bytes_mut(list, bytes.len()).copy_from_slice(&bytes);
        }
    }
    Ok(groups.len() as u64)
}

pub fn setgroups(size: u64, list: u64) -> Result<u64> {
    let ids = &mut cur().ids;
    if ids.uid[1] != 0 {
        return Err(EPERM);
    }
    let bytes = user_bytes(list, size as usize * 4);
    ids.groups = bytes.chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
    Ok(0)
}

/// setpgid: `pid` (0 for this process), itself or a child, into group
/// `pgid` (0 for its own); every thread of it.
pub fn setpgid(pid: u64, pgid: u64) -> Result<u64> {
    let me = cur().pid;
    let pid = if pid == 0 { me } else { pid as u32 };
    let list = &mut PROCS.get().list;
    if (pgid as i64) < 0 {
        return Err(EINVAL);
    }
    if !list.iter().any(|t| t.tid == pid && t.tid == t.pid && (pid == me || t.ppid == me)) {
        return Err(ESRCH);
    }
    let pgid = if pgid == 0 { pid } else { pgid as u32 };
    list.iter_mut().filter(|t| t.pid == pid).for_each(|t| t.pgid = pgid);
    Ok(0)
}

/// getpgid: `pid`'s group (0 for this process's).
pub fn getpgid(pid: u64) -> Result<u64> {
    let pid = if pid == 0 { cur().pid } else { pid as u32 };
    let t = PROCS.get().list.iter().find(|t| t.tid == pid);
    Ok(t.ok_or(ESRCH)?.pgid as u64)
}

/// setsid: a new session, and group, led by this process (one session is
/// kept, so only the group changes).
pub fn setsid() -> Result<u64> {
    let pid = cur().pid;
    setpgid(0, 0)?;
    Ok(pid as u64)
}

pub fn getppid() -> Result<u64> {
    Ok(cur().ppid as u64)
}

pub fn set_tid_address(addr: u64) -> Result<u64> {
    cur().clear_tid = addr;
    gettid()
}

pub fn sched_yield() -> Result<u64> {
    cur().yielded = true;
    Ok(0)
}

/// The current thread's wait ends at `timeout`, if any. A retried wait
/// keeps the deadline it got first: recomputing a relative timeout on every
/// retry would push it later each time.
pub fn set_timeout(timeout: Option<u64>) {
    let t = cur();
    t.timeout = t.timeout.or(timeout);
}

/// The current thread's syscall ended (not to run again): no wait.
pub fn clear_timeout() {
    let t = cur();
    (t.timeout, t.retry) = (None, false);
}

/// Whether the current thread's poll timed out: its retry looks once
/// more, without waiting (see `time_out`).
pub fn timed_out() -> bool {
    cur().timeout.is_some_and(|when| when <= time::now())
}

/// The result for a syscall being retried after its thread was woken.
pub fn woken() -> Option<Result<u64>> {
    cur().woken.take()
}

/// The current thread's syscall must wait; it runs again later.
pub fn block(frame: &mut TrapFrame) {
    frame.restart_syscall();
    let t = cur();
    (t.blocked, t.retry) = (Some(PROCS.get().events), true);
}

/// A thread that never blocks lets the others run after this many
/// syscalls, as Linux would preempt it (tox's output readers spin on a
/// `select` that returns at once).
const SLICE: u32 = 1000;

/// After a syscall: if the current thread can't go on (or yielded), switch
/// to the next one that can, round robin. If none can, wait for the host
/// sockets programs wait on, up to the earliest timeout (time passes as
/// long as that took), or else jump to that timeout; with no timeout
/// either, kill the stuck processes. A thread that yielded with nothing
/// else runnable waits like this too, so spinning on sched_yield lets a
/// sleeper wake.
pub fn reschedule(frame: &mut TrapFrame) {
    let procs = PROCS.get();
    signal::fire_timers();
    for t in procs.list.iter_mut().filter(|t| t.timeout.is_some_and(|w| w <= time::now())) {
        time_out(t);
    }
    let (n, cur, events_before) = (procs.list.len(), procs.current, procs.events);
    let me = &mut procs.list[cur];
    let yielded = core::mem::take(&mut me.yielded);
    if me.runnable(events_before) && !yielded {
        me.syscalls += 1;
        if me.syscalls < SLICE {
            return;
        }
        me.syscalls = 0;
        let mut others = (1..n).map(|i| (cur + i) % n);
        if let Some(i) = others.find(|&i| procs.list[i].runnable(events_before)) {
            switch(frame, i);
        }
        return;
    }
    let next = loop {
        let mut others = (1..n).map(|i| (cur + i) % n);
        if let Some(i) = others.find(|&i| procs.list[i].runnable(procs.events)) {
            break i;
        }
        // This thread goes on if it can (woken by a ready socket, say), but
        // one that yielded only once something has happened since.
        let me = &procs.list[cur];
        if me.runnable(procs.events) && !(yielded && procs.events == events_before) {
            break cur;
        }
        // Not a killed process's threads.
        let live = procs.list.iter().enumerate().filter(|(_, t)| !t.exited);
        let earliest = live.filter_map(|(i, t)| Some((t.timeout?, i))).min();
        let timer = signal::next_timer();
        let soonest = [earliest.map(|(when, _)| when), timer].into_iter().flatten().min();
        let left = soonest.map(|when| when.saturating_sub(time::now()));
        // A yielding thread only looks: it may be waiting on no socket.
        let wait = if yielded { Some(0) } else { left };
        let before_wait = procs.events;
        if let Some(passed) = net::wait(wait) {
            time::jump_to(time::now() + passed);
            if procs.events != before_wait {
                continue; // a socket is ready
            }
        }
        // A timer first: time jumps to it, and its signal may wake someone.
        if let Some(when) = timer.filter(|&t| earliest.is_none_or(|(w, _)| t <= w)) {
            time::jump_to(when);
            signal::fire_timers();
            continue;
        }
        let Some((when, i)) = earliest else {
            if yielded {
                break cur;
            }
            // Every thread blocked for good: nothing (no timeout, socket,
            // or stdin) will wake them. Their processes are killed, as a
            // harness's timeout would kill them, so a live environment's
            // shell (pid 1) reports the command's end and lives on; with
            // pid 1 the one stuck, the run ends, as killed. Any thread
            // counts, not only the first, which may have exited before the
            // others (pthread_exit).
            let stuck = procs.list.iter().filter(|t| !t.exited && t.pid != 1);
            let stuck: alloc::collections::BTreeSet<u32> = stuck.map(|t| t.pid).collect();
            if stuck.is_empty() {
                crate::log!("every thread is blocked for good: the run ends, killed");
                crate::sys_exit(128 + SIGKILL as u64);
            }
            for pid in stuck {
                let _ = signal::kill(pid as u64, SIGKILL as u64);
            }
            continue;
        };
        time::jump_to(when);
        time_out(&mut procs.list[i]);
        break i;
    };
    switch(frame, next);
}

fn time_out(t: &mut Thread) {
    match t.wait {
        Some(Wait::Futex(_)) => wake(t, Err(ETIMEDOUT)),
        Some(Wait::Sleep) => wake(t, Ok(0)),
        // A poll: it reports what is ready by now (select also empties its
        // sets), so it runs again, its deadline past.
        None => t.blocked = None,
    }
}

/// End `t`'s wait: its syscall returns `result` when retried.
fn wake(t: &mut Thread, result: Result<u64>) {
    (t.wait, t.timeout, t.blocked) = (None, None, None);
    t.woken = Some(result);
}

fn switch(frame: &mut TrapFrame, next: usize) {
    let procs = PROCS.get();
    if next != procs.current {
        let me = &mut procs.list[procs.current];
        if !me.exited {
            me.frame = frame.clone();
            me.cpu.save();
        }
        let old = me.mm.clone();
        let t = &mut procs.list[next];
        let new = t.mm.as_ref().unwrap();
        if !old.is_some_and(|old| Rc::ptr_eq(&old, new)) {
            new.get().activate();
        }
        // Current from here: a fault writing its memory is in its space.
        procs.current = next;
        t.syscalls = 0;
        if t.set_tid != 0 {
            user_bytes_mut(core::mem::take(&mut t.set_tid), 4)
                .copy_from_slice(&t.tid.to_le_bytes());
        }
        t.cpu.restore();
        *frame = t.frame.clone();
    }
    procs.list[next].blocked = None;
    let tid = procs.list[next].tid;
    // Exited threads go, but a process's first thread stays as its zombie.
    procs.list.retain(|t| !t.exited || t.tid == t.pid);
    procs.current = procs.list.iter().position(|t| t.tid == tid).unwrap();
}

/// fork, vfork, and threads (clone with CLONE_THREAD). The child gets a
/// copy of the memory (with CLONE_VM, the same) and of the file table (with
/// CLONE_FILES, the same), sharing the open files.
pub fn clone(
    frame: &TrapFrame,
    flags: u64,
    stack: u64,
    ptid: u64,
    ctid: u64,
    tls: u64,
) -> Result<u64> {
    let has = |flag: u32| flags as u32 & flag != 0;
    let procs = PROCS.get();
    let tid = procs.next_tid;
    procs.next_tid += 1;
    let mut child = frame.clone();
    child.rax = 0;
    if stack != 0 {
        child.rsp = stack;
    }
    let mut cpu = Cpu::default();
    cpu.save();
    if has(CLONE_SETTLS) {
        cpu.fs_base = tls;
    }
    let me = cur();
    let files = if has(CLONE_FILES) { me.files.clone().unwrap() } else { fd::fork() };
    let (pid, ppid) = if has(CLONE_THREAD) { (me.pid, me.ppid) } else { (tid, me.pid) };
    let mut t = Thread::new(tid, pid, ppid, files, child, cpu);
    t.pgid = me.pgid;
    t.mm = Some(if has(CLONE_VM) { me.mm.clone().unwrap() } else { mm::fork() });
    t.clear_tid = if has(CLONE_CHILD_CLEARTID) { ctid } else { 0 };
    t.set_tid = if has(CLONE_CHILD_SETTID) { ctid } else { 0 };
    t.ids = me.ids.clone();
    t.sigmask = me.sigmask;
    t.actions = if has(CLONE_THREAD) {
        me.actions.clone()
    } else {
        Rc::new(RefCell::new(*me.actions.borrow()))
    };
    if has(CLONE_PARENT_SETTID) {
        user_bytes_mut(ptid, 4).copy_from_slice(&tid.to_le_bytes());
    }
    if has(CLONE_VFORK) {
        me.vfork_child = Some(tid);
    }
    procs.list.push(t);
    Ok(tid as u64)
}

/// The vfork parent of the current process may go on.
fn release_vfork_parent() {
    let pid = cur().pid; // its last thread may not be its first
    for t in &mut PROCS.get().list {
        if t.vfork_child == Some(pid) {
            t.vfork_child = None;
        }
    }
}

pub fn execve(frame: &mut TrapFrame, path: u64, argv: u64, envp: u64) -> Result<u64> {
    let (argv, envp) = (user_strings(argv)?, user_strings(envp)?);
    let (entry, sp) = exec::exec(user_cstr(path)?, argv, envp, false)?;
    // The process's other threads end (it keeps its pid), letting go of
    // the old space, now that the new one is active.
    let (me, pid) = (cur().tid, cur().pid);
    end_threads(|t| t.pid == pid && t.tid != me);
    fd::unshare();
    fd::close_on_exec();
    let t = cur();
    t.actions = signal::after_exec(&t.actions);
    t.handler_cpus = Vec::new();
    t.suspend_mask = None;
    // The old program's alternate stack and tid word are gone with it.
    t.sigaltstack = AltStack::default();
    t.clear_tid = 0;
    Cpu::default().restore();
    *frame = TrapFrame::new(entry, sp);
    release_vfork_parent();
    Ok(0)
}

/// A NULL-terminated array of strings from the program (argv, envp), or
/// none if NULL.
fn user_strings(mut ptr: u64) -> Result<Vec<Vec<u8>>> {
    let mut strings = Vec::new();
    while ptr != 0 {
        let s = crate::user_u64(ptr);
        if s == 0 {
            break;
        }
        // Linux's MAX_ARG_STRLEN: an agent's command can be a whole file.
        strings.push(user_str(s, 32 * 4096, E2BIG)?.to_vec());
        ptr += 8;
    }
    Ok(strings)
}

/// exit: the thread ends, and its process with its last thread. When pid 1
/// ends, the VM does, as a container does with its main process.
pub fn exit(code: u64) -> Result<u64> {
    let me = cur();
    if me.clear_tid != 0 {
        user_bytes_mut(me.clear_tid, 4).fill(0);
        futex_wake(futex_at(me.clear_tid, 0), 1);
    }
    me.exited = true;
    let pid = me.pid;
    if PROCS.get().list.iter().any(|t| t.pid == pid && !t.exited) {
        event();
        return Ok(0);
    }
    end_process((code as u32 & 0xff) << 8)
}

/// exit_group: every thread of the process ends.
pub fn exit_group(code: u64) -> Result<u64> {
    end_process((code as u32 & 0xff) << 8)
}

/// The threads `which` picks end, letting go of their memory and files,
/// dropped after the loop over them (dropping files may call event()).
fn end_threads(which: impl Fn(&Thread) -> bool) {
    let mut gone = Vec::new();
    for t in PROCS.get().list.iter_mut().filter(|t| which(t)) {
        t.exited = true;
        gone.push((t.mm.take(), t.files.take()));
    }
    drop(gone);
}

/// The current process ends, all its threads, with wait `status`: an exit
/// code, or the signal that killed it. When pid 1 ends, the VM does (128 + the signal,
/// as a shell reports it).
fn end_process(status: u32) -> Result<u64> {
    let pid = cur().pid;
    signal::drop_timer(pid);
    if pid == 1 {
        sys_exit(match status & 0x7f {
            0 => status >> 8,
            sig => 128 + sig,
        } as u64);
    }
    // Off this process's page tables before its space is freed.
    crate::arch::activate(worldline_abi::PAGE_TABLES);
    end_threads(|t| t.pid == pid);
    release_vfork_parent();
    let parent = cur().ppid;
    for t in &mut PROCS.get().list {
        if t.tid == pid {
            t.zombie = Some(status);
        }
        if t.ppid == pid {
            t.ppid = 1;
        }
    }
    sigchld(parent, pid, status);
    event();
    Ok(0)
}

pub fn wait4(pid: u64, status: u64, options: u64) -> Result<u64> {
    let procs = PROCS.get();
    let me = procs.list[procs.current].pid;
    let wanted =
        |t: &Thread| t.tid == t.pid && t.ppid == me && (pid as i32 <= 0 || t.pid == pid as u32);
    let found = procs.list.iter().position(|t| wanted(t) && t.zombie.is_some());
    let Some(i) = found else {
        return if !procs.list.iter().any(wanted) {
            Err(ECHILD)
        } else if options as u32 & WNOHANG != 0 {
            Ok(0)
        } else {
            Err(BLOCK)
        };
    };
    let child = procs.list.remove(i);
    if i < procs.current {
        procs.current -= 1;
    }
    if status != 0 {
        user_bytes_mut(status, 4).copy_from_slice(&child.zombie.unwrap().to_le_bytes());
    }
    Ok(child.pid as u64)
}

/// FUTEX_WAIT sleeps until a FUTEX_WAKE on the same address in the same
/// process, or its timeout.
pub fn futex(addr: u64, op: u64, val: u64, timeout: u64) -> Result<u64> {
    let op = op as u32;
    let cmd = op & FUTEX_CMD_MASK as u32;
    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let word = u32::from_le_bytes(user_bytes(addr, 4).try_into().unwrap());
            if word != val as u32 {
                return Err(EAGAIN);
            }
            let t = cur();
            t.wait = Some(Wait::Futex(futex_at(addr, op)));
            // FUTEX_WAIT's timeout is relative; FUTEX_WAIT_BITSET's is a
            // time on the monotonic clock, or with FUTEX_CLOCK_REALTIME on
            // the wall clock.
            let realtime = op & FUTEX_CLOCK_REALTIME != 0;
            let clock = if realtime { CLOCK_REALTIME } else { CLOCK_MONOTONIC };
            t.timeout =
                time::timeout(timeout).map(|ns| time::deadline(ns, cmd != FUTEX_WAIT, clock));
            Err(BLOCK)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => Ok(futex_wake(futex_at(addr, op), val)),
        _ => Err(ENOSYS),
    }
}

/// Wake up to `n` threads waiting on `futex`.
fn futex_wake(futex: Futex, n: u64) -> u64 {
    let waiting = PROCS.get().list.iter_mut();
    let waiting = waiting.filter(|t| t.wait == Some(Wait::Futex(futex)));
    let woken = waiting.take(n as usize).map(|t| wake(t, Ok(0))).count() as u64;
    // The woken go first, as with Linux's wakeup preemption: a waker that
    // computes without syscalls would otherwise starve them (V8's compiler
    // threads).
    cur().yielded |= woken > 0;
    woken
}

/// Sleeping waits until its time comes; other threads run meanwhile, and
/// if none can, time jumps there.
pub fn clock_nanosleep(clock: u64, flags: u64, req: u64) -> Result<u64> {
    let absolute = flags as u32 & TIMER_ABSTIME != 0;
    let t = cur();
    t.wait = Some(Wait::Sleep);
    t.timeout = Some(time::deadline(time::timespec(req), absolute, clock as u32));
    Err(BLOCK)
}
