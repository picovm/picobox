//! Processes and threads, scheduled cooperatively: a thread runs until a
//! syscall blocks or it exits. A blocking syscall doesn't wait in the
//! kernel: it rewinds to its syscall instruction, and the thread retries it
//! when it next runs, so one kernel stack serves all.
//!
//! A process is a group of threads sharing an address space and files; its
//! pid is its first thread's tid. A CLONE_VM child (vfork) shares its
//! parent's address space too, until it execs or exits. Each thread holds
//! its address space and files; the running thread's are the ones in use.

use crate::arch::{Cpu, TrapFrame};
use crate::{BLOCK, Global, Result, exec, fd, mm, net, sys_exit, time};
use crate::{user_bytes, user_bytes_mut, user_cstr};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

#[derive(Clone, Copy, PartialEq)]
enum Wait {
    /// Until a FUTEX_WAKE on this address, or the timeout (ETIMEDOUT).
    Futex(u64),
    /// Until the timeout.
    Sleep,
}

/// Whom a thread acts as: its user and group ids (each real, effective,
/// and saved), and supplementary groups. Root at first.
#[derive(Clone, Default)]
struct Ids {
    uid: [u32; 3],
    gid: [u32; 3],
    groups: Vec<u32>,
}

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
    /// A poll's timeout passed: its retry looks once more, without waiting.
    timed_out: bool,
    /// Gave the CPU away (sched_yield): others go first.
    yielded: bool,
    /// Zeroed and woken at exit (set_tid_address, CLONE_CHILD_CLEARTID).
    clear_tid: u64,
    /// Where to write its tid when it first runs (CLONE_CHILD_SETTID): then
    /// it runs in its own memory, a fork's copy or not.
    set_tid: u64,
    /// Its alternate signal stack (stack_t), kept for when signals come.
    sigaltstack: [u8; 24],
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
        Thread {
            ids: Ids::default(),
            tid,
            pid,
            ppid,
            zombie: None,
            exited: false,
            blocked: None,
            wait: None,
            timeout: None,
            woken: None,
            timed_out: false,
            yielded: false,
            clear_tid: 0,
            set_tid: 0,
            sigaltstack: SS_NONE,
            sigmask: 0,
            pending: 0,
            child: (0, 0),
            fault: (0, 0),
            actions: Rc::new(RefCell::new([Action::default(); 64])),
            handler_cpus: Vec::new(),
            suspend_mask: None,
            vfork_child: None,
            mm: None,
            files: Some(files),
            frame,
            cpu,
        }
    }

    fn runnable(&self, events: u64) -> bool {
        !self.exited
            && self.vfork_child.is_none()
            && self.wait.is_none()
            && self.blocked.is_none_or(|b| b < events)
    }
}

struct Procs {
    list: Vec<Thread>,
    current: usize,
    next_tid: u32,
    events: u64,
}

static PROCS: Global<Procs> = Global::new(Procs {
    list: Vec::new(),
    current: 0,
    next_tid: 2,
    events: 0,
});

/// The first process, pid 1, is the one running at boot.
/// Its space comes with the program it execs.
pub fn init(files: fd::FilesRef) {
    let first = Thread::new(1, 1, 0, files, TrapFrame::default(), Cpu::default());
    PROCS.get().list.push(first);
}

fn cur() -> &'static mut Thread {
    let procs = PROCS.get();
    &mut procs.list[procs.current]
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

/// How many events there have been: what has happened since a count.
pub fn events() -> u64 {
    PROCS.get().events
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
    let saved = match r != u32::MAX || e != u32::MAX && e != old[0] {
        true if e == u32::MAX => old[1] as u64,
        true => effective,
        false => u64::MAX,
    };
    setresid([real, effective, saved], gid)
}

/// setuid and setgid: root sets all three ids, others the effective one.
pub fn setid(id: u64, gid: bool) -> Result<u64> {
    match cur().ids.uid[1] {
        0 => setresid([id; 3], gid),
        _ => setresid([u64::MAX, id, u64::MAX], gid),
    }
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
    ids.groups = bytes
        .chunks(4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        .collect();
    Ok(0)
}

pub fn getppid() -> Result<u64> {
    Ok(cur().ppid as u64)
}

pub fn set_tid_address(addr: u64) -> Result<u64> {
    cur().clear_tid = addr;
    gettid()
}

/// stack_t with ss_flags = SS_DISABLE.
const SS_NONE: [u8; 24] = {
    let mut ss = [0; 24];
    ss[8] = linux_raw_sys::general::SS_DISABLE as u8;
    ss
};

/// A signal's action, as rt_sigaction takes it: the handler (or SIG_DFL,
/// SIG_IGN), flags, the restorer it returns to, and the mask it runs with.
#[derive(Clone, Copy, Default)]
struct Action([u64; 4]);
type Actions = Rc<RefCell<[Action; 64]>>;

/// Little-endian words.
fn u64s(bytes: &[u8]) -> Vec<u64> {
    (bytes.as_chunks::<8>().0.iter())
        .map(|w| u64::from_le_bytes(*w))
        .collect()
}

fn bit(sig: u32) -> u64 {
    1 << (sig - 1)
}

/// Signals no mask may block.
const UNBLOCKABLE: u64 = 1 << (SIGKILL - 1) | 1 << (SIGSTOP - 1);

pub fn rt_sigaction(sig: u64, new: u64, old: u64) -> Result<u64> {
    let sig = sig as u32;
    if !(1..=64).contains(&sig) || new != 0 && bit(sig) & UNBLOCKABLE != 0 {
        return Err(EINVAL);
    }
    let words = |addr| u64s(user_bytes(addr, 32));
    let new = (new != 0).then(|| Action(words(new).try_into().unwrap()));
    let actions = &mut cur().actions.borrow_mut()[sig as usize - 1];
    if old != 0 {
        let out = user_bytes_mut(old, 32);
        for (o, w) in out.chunks_mut(8).zip(actions.0) {
            o.copy_from_slice(&w.to_le_bytes());
        }
    }
    if let Some(new) = new {
        *actions = new;
    }
    Ok(0)
}

pub fn rt_sigprocmask(how: u64, set: u64, old: u64) -> Result<u64> {
    let t = cur();
    let mask = t.sigmask;
    if set != 0 {
        let set = u64::from_le_bytes(user_bytes(set, 8).try_into().unwrap());
        t.sigmask = match how as u32 {
            SIG_BLOCK => mask | set,
            SIG_UNBLOCK => mask & !set,
            SIG_SETMASK => set,
            _ => return Err(EINVAL),
        } & !UNBLOCKABLE;
    }
    if old != 0 {
        user_bytes_mut(old, 8).copy_from_slice(&mask.to_le_bytes());
    }
    Ok(0)
}

/// Wait with `mask` until a signal comes; its handler runs, and then the
/// old mask is back (busybox sh's `wait` waits for SIGCHLD so).
pub fn rt_sigsuspend(mask: u64) -> Result<u64> {
    let mask = u64::from_le_bytes(user_bytes(mask, 8).try_into().unwrap()) & !UNBLOCKABLE;
    let t = cur();
    if t.pending & !mask == 0 {
        return Err(BLOCK);
    }
    t.suspend_mask = Some(t.sigmask);
    t.sigmask = mask;
    Err(EINTR)
}

/// The size of Linux's x86-64 signal frame: the return address, a ucontext
/// (flags, link, stack_t, the sigcontext's 32 words, the mask), a siginfo.
const UCONTEXT: u64 = 8 + 8 + 24 + 32 * 8 + 8;
const FRAME: u64 = 8 + UCONTEXT + 128;

/// On the way back to the program: if a signal waits that it doesn't
/// block, run its handler. The frame goes on the program's stack, below its
/// red zone, as Linux lays it out; the FPU state stays here.
pub fn deliver(frame: &mut TrapFrame) {
    let t = cur();
    let ready = t.pending & !t.sigmask;
    if ready == 0 {
        return;
    }
    let sig = ready.trailing_zeros() + 1;
    t.pending &= !bit(sig);
    run(frame, sig);
}

/// Act on `sig` for the current thread: run its handler, or end the
/// process if that is the default.
fn run(frame: &mut TrapFrame, sig: u32) {
    let t = cur();
    let Action([handler, flags, restorer, mask]) = t.actions.borrow()[sig as usize - 1];
    if handler == 0 && fatal(sig) {
        // Killed: the process ends, and the next thread runs (and maybe
        // gets a signal of its own).
        let pid = t.pid;
        for t in PROCS.get().list.iter_mut().filter(|t| t.pid == pid) {
            t.exited = true;
        }
        let _ = end_process(sig);
        reschedule(frame);
        return deliver(frame);
    }
    if handler <= 1 {
        return; // SIG_DFL (one that does nothing) or SIG_IGN
    }
    // Woken from a wait, the thread's syscall ends first; else the handler's
    // first syscall (Go's rt_sigreturn) would end with its result.
    if let Some(ret) = t.woken.take() {
        frame.finish_syscall(ret.unwrap_or_else(|e| -(e as i64) as u64));
    }
    let old_mask = t.suspend_mask.take().unwrap_or(t.sigmask);
    let mut cpu = Cpu::default();
    cpu.save();
    t.handler_cpus.push(cpu);
    let regs = frame.sigcontext();
    // On the alternate stack if the handler asks (SA_ONSTACK) and there is
    // one (Go's handlers insist), unless already on it.
    let alt = u64s(&t.sigaltstack);
    let (alt_sp, alt_size) = (alt[0], alt[2]);
    let on_alt = (alt_sp..alt_sp + alt_size).contains(&regs[15]);
    let top = match flags & SA_ONSTACK as u64 != 0 && alt[1] & SS_DISABLE as u64 == 0 {
        true if !on_alt => alt_sp + alt_size,
        _ => regs[15] - 128, // below the red zone
    };
    let sp = ((top - FRAME) & !15) - 8;
    let (uc, info) = (sp + 8, sp + 8 + UCONTEXT);
    let mut words = [0u64; FRAME as usize / 8];
    words[0] = restorer;
    words[1 + 2..][..3].copy_from_slice(&alt); // uc_stack: the stack_t
    words[1 + 5..][..18].copy_from_slice(&regs); // after flags, link, stack_t
    words[1 + 5 + 18] = 0x2b << 48 | 0x33; // cs, gs, fs, ss
    words[1 + 5 + 21] = old_mask; // oldmask
    words[1 + UCONTEXT as usize / 8 - 1] = old_mask; // uc_sigmask
    let i = (info - sp) as usize / 8;
    words[i] = sig as u64; // si_signo, si_errno
    words[i + 1..][..3].copy_from_slice(&match sig {
        // si_code, then si_pid and si_uid, si_status
        SIGCHLD => [CLD_EXITED as u64, t.child.0 as u64, t.child.1 as u64 >> 8],
        _ => [t.fault.0 as u64, t.fault.1, 0], // si_code, si_addr
    });
    let out = user_bytes_mut(sp, FRAME as usize);
    for (o, w) in out.chunks_mut(8).zip(words) {
        o.copy_from_slice(&w.to_le_bytes());
    }
    frame.enter_handler(handler, sp, [sig as u64, info, uc]);
    if flags & SA_NODEFER as u64 == 0 {
        t.sigmask |= bit(sig);
    }
    t.sigmask |= mask & !UNBLOCKABLE;
    if flags & SA_RESETHAND as u64 != 0 {
        t.actions.borrow_mut()[sig as usize - 1] = Action::default();
    }
}

/// Back from a handler: the program's registers and mask as the frame
/// holds them (a handler may change them), and its FPU state as it was.
pub fn rt_sigreturn(frame: &mut TrapFrame) -> Result<u64> {
    let uc = frame.sigcontext()[15]; // the handler returned: sp is at uc
    let words = u64s(user_bytes(uc, UCONTEXT as usize));
    let regs: [u64; 18] = words[5..23].try_into().unwrap();
    frame.set_sigcontext(regs);
    let t = cur();
    t.sigmask = words[words.len() - 1] & !UNBLOCKABLE;
    if let Some(cpu) = t.handler_cpus.pop() {
        cpu.restore();
    }
    Ok(regs[13]) // rax, which the return from this syscall sets
}

pub fn sigaltstack(new: u64, old: u64) -> Result<u64> {
    let t = cur();
    if old != 0 {
        user_bytes_mut(old, 24).copy_from_slice(&t.sigaltstack);
    }
    if new != 0 {
        t.sigaltstack.copy_from_slice(user_bytes(new, 24));
    }
    Ok(0)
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

/// The current thread's syscall is done: no wait to end.
pub fn clear_timeout() {
    (cur().timeout, cur().timed_out) = (None, false);
}

/// Whether the current thread's poll timed out (see `time_out`).
pub fn timed_out() -> bool {
    cur().timed_out
}

/// The result for a syscall being retried after its thread was woken.
pub fn woken() -> Option<Result<u64>> {
    cur().woken.take()
}

/// The current thread's syscall must wait; it runs again later.
pub fn block(frame: &mut TrapFrame) {
    frame.restart_syscall();
    cur().blocked = Some(PROCS.get().events);
}

/// After a syscall: if the current thread can't go on (or yielded), switch
/// to the next one that can, round robin. With none, we wait for the
/// sockets programs wait on, if any, up to the earliest timeout, and time
/// passes as long as that took; otherwise time jumps to the earliest
/// timeout; with no timeout either, it is a deadlock. A thread that yielded
/// with no other able to run is as if it waited, until something happens
/// (time jumps to the earliest timeout, so that spinning on sched_yield
/// lets a sleeper wake).
pub fn reschedule(frame: &mut TrapFrame) {
    let procs = PROCS.get();
    for t in procs
        .list
        .iter_mut()
        .filter(|t| t.timeout.is_some_and(|w| w <= time::now()))
    {
        time_out(t);
    }
    let (n, cur, events) = (procs.list.len(), procs.current, procs.events);
    let me = &mut procs.list[cur];
    let yielded = core::mem::take(&mut me.yielded);
    if me.runnable(events) && !yielded {
        return;
    }
    let next = loop {
        let mut others = (1..n).map(|i| (cur + i) % n);
        if let Some(i) = others.find(|&i| procs.list[i].runnable(procs.events)) {
            break i;
        }
        // Woken (by a ready socket, say), or yielding with nothing new.
        let me = &procs.list[cur];
        if me.runnable(procs.events) && !(yielded && procs.events == events) {
            break cur;
        }
        let waiting = procs.list.iter().enumerate();
        let waiting = waiting.filter(|(_, t)| !t.exited); // a killed process's
        let earliest = waiting.filter_map(|(i, t)| Some((t.timeout?, i))).min();
        // A yielding thread only looks: it may be waiting on no socket.
        let left = earliest.map(|(when, _)| when.saturating_sub(time::now()));
        let (before, wait) = (procs.events, if yielded { Some(0) } else { left });
        if let Some(passed) = net::wait(wait) {
            time::jump_to(time::now() + passed);
            if procs.events != before {
                continue; // a socket is ready
            }
        }
        let Some((when, i)) = earliest else {
            assert!(yielded, "deadlock: every thread is blocked");
            break cur;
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
        // sets), so it runs again.
        None => (t.timeout, t.blocked, t.timed_out) = (None, None, true),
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
    let flags = flags as u32;
    let (thread, share_vm) = (flags & CLONE_THREAD != 0, flags & CLONE_VM != 0);
    let procs = PROCS.get();
    let tid = procs.next_tid;
    procs.next_tid += 1;
    let mut child = frame.clone();
    child.set_ret(0);
    if stack != 0 {
        child.set_stack(stack);
    }
    let mut cpu = Cpu::default();
    cpu.save();
    if flags & CLONE_SETTLS != 0 {
        cpu.set_tls(tls);
    }
    let me = cur();
    let files = match flags & CLONE_FILES != 0 {
        true => me.files.clone().unwrap(),
        false => fd::fork(),
    };
    let mut t = match thread {
        true => Thread::new(tid, me.pid, me.ppid, files, child, cpu),
        false => Thread::new(tid, tid, me.pid, files, child, cpu),
    };
    t.mm = Some(match share_vm {
        true => me.mm.clone().unwrap(),
        false => mm::fork(),
    });
    if flags & CLONE_CHILD_CLEARTID != 0 {
        t.clear_tid = ctid;
    }
    t.ids = me.ids.clone();
    t.sigmask = me.sigmask;
    t.actions = match thread {
        true => me.actions.clone(),
        false => Rc::new(RefCell::new(*me.actions.borrow())),
    };
    if flags & CLONE_PARENT_SETTID != 0 {
        user_bytes_mut(ptid, 4).copy_from_slice(&tid.to_le_bytes());
    }
    if flags & CLONE_CHILD_SETTID != 0 {
        t.set_tid = ctid;
    }
    if flags & CLONE_VFORK != 0 {
        me.vfork_child = Some(tid);
    }
    procs.list.push(t);
    Ok(tid as u64)
}

/// The vfork parent of the current process may go on.
fn release_vfork_parent() {
    let tid = cur().tid;
    for t in &mut PROCS.get().list {
        if t.vfork_child == Some(tid) {
            t.vfork_child = None;
        }
    }
}

pub fn execve(frame: &mut TrapFrame, path: u64, argv: u64, envp: u64) -> Result<u64> {
    let strings = |mut ptr: u64| -> Result<Vec<Vec<u8>>> {
        let mut list = Vec::new();
        while ptr != 0 {
            let s = u64::from_le_bytes(user_bytes(ptr, 8).try_into().unwrap());
            if s == 0 {
                break;
            }
            list.push(user_cstr(s)?.to_vec());
            ptr += 8;
        }
        Ok(list)
    };
    let (argv, envp) = (strings(argv)?, strings(envp)?);
    let (entry, sp) = exec::exec(user_cstr(path)?, argv, envp, false)?;
    // The process's other threads end (it keeps its pid), letting go of
    // the old space, now that the new one is active.
    let (me, pid) = (cur().tid, cur().pid);
    let mut gone = Vec::new();
    for t in PROCS.get().list.iter_mut() {
        if t.pid == pid && t.tid != me {
            t.exited = true;
            gone.push((t.mm.take(), t.files.take()));
        }
    }
    drop(gone); // out of the loop: dropping files may call event()
    fd::unshare();
    fd::close_on_exec();
    let t = cur();
    let actions = *t.actions.borrow();
    t.actions = Rc::new(RefCell::new(actions.map(|a| match a.0[0] {
        1 => a, // SIG_IGN
        _ => Action::default(),
    })));
    (t.handler_cpus, t.suspend_mask) = (Vec::new(), None);
    Cpu::default().restore();
    *frame = TrapFrame::new(entry, sp);
    release_vfork_parent();
    Ok(0)
}

/// exit: the thread ends, and its process with its last thread. When pid 1
/// ends, the VM does, as a container does with its main process.
pub fn exit(code: u64) -> Result<u64> {
    let me = cur();
    if me.clear_tid != 0 {
        user_bytes_mut(me.clear_tid, 4).fill(0);
        futex_wake(me.clear_tid, 1);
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
    let pid = cur().pid;
    for t in PROCS.get().list.iter_mut().filter(|t| t.pid == pid) {
        t.exited = true;
    }
    end_process((code as u32 & 0xff) << 8)
}

/// The current process ends with wait `status`: an exit code, or the
/// signal that killed it. When pid 1 ends, the VM does (128 + the signal,
/// as a shell reports it).
fn end_process(status: u32) -> Result<u64> {
    let pid = cur().pid;
    if pid == 1 {
        sys_exit(match status & 0x7f {
            0 => status >> 8,
            sig => 128 + sig,
        } as u64);
    }
    // Its memory and files go now, the zombie's too, once off its page
    // tables, and out of the loop: dropping files may call event().
    crate::arch::activate(worldline_abi::PAGE_TABLES);
    let gone: Vec<_> = (PROCS.get().list.iter_mut())
        .filter(|t| t.pid == pid)
        .map(|t| (t.mm.take(), t.files.take()))
        .collect();
    drop(gone);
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

/// A fault in the program: its handler runs if it has one and doesn't
/// block the signal; otherwise the process ends, killed by it (Linux
/// forces the default action so).
pub fn fault(sig: u32, code: u32, addr: u64, frame: &mut TrapFrame) {
    let t = cur();
    let mut actions = t.actions.borrow_mut();
    let action = &mut actions[sig as usize - 1];
    if action.0[0] <= 1 || t.sigmask & bit(sig) != 0 {
        *action = Action::default();
    }
    drop(actions);
    t.fault = (code, addr);
    run(frame, sig);
}

/// Whether a signal's default action ends the process (the rest's ignore
/// it, or would stop it, which nothing here does).
fn fatal(sig: u32) -> bool {
    !matches!(
        sig,
        SIGCHLD | SIGCONT | SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU | SIGURG | SIGWINCH
    )
}

/// `sig` for process `pid` (to thread `tid` if given, else to the current
/// thread if it is one of its and doesn't block it, else to one that
/// doesn't, else to any), unless the process ignores it, or it is pid 1
/// and would end (as Linux spares a namespace's init); that thread's index.
fn send(pid: u32, sig: u32, tid: Option<u32>) -> Option<usize> {
    let procs = PROCS.get();
    let list = &mut procs.list;
    let live = |t: &Thread| t.pid == pid && !t.exited && tid.is_none_or(|tid| t.tid == tid);
    let first = list.iter().position(live)?;
    // rt_sigaction leaves SIGKILL's action the default.
    let handler = list[first].actions.borrow()[sig as usize - 1].0[0];
    if handler == 1 || handler == 0 && (!fatal(sig) || pid == 1) {
        return None;
    }
    let open = |t: &Thread| live(t) && t.sigmask & bit(sig) == 0;
    let i = match open(&list[procs.current]) {
        true => procs.current,
        false => list.iter().position(open).unwrap_or(first),
    };
    let t = &mut list[i];
    t.pending |= bit(sig);
    // A thread waiting in a futex (tokio's, for its self-pipe's reader) or
    // asleep runs the handler (or ends), then the syscall again, from the
    // start; one blocked looks again.
    if t.wait.take().is_some() {
        (t.timeout, t.blocked) = (None, None);
    }
    event();
    Some(i)
}

/// SIGCHLD for `parent`, if it handles it: by default it is ignored.
fn sigchld(parent: u32, child: u32, status: u32) {
    if let Some(i) = send(parent, SIGCHLD, None) {
        PROCS.get().list[i].child = (child, status);
    }
}

/// kill: a signal for a process (pid > 0: process groups aren't kept, and
/// one holding every process would take in pid 1 and the harness's shell,
/// so a group is ESRCH). Signal 0 only checks it is there (a zombie still
/// is).
pub fn kill(pid: u64, sig: u64) -> Result<u64> {
    let (pid, sig) = (pid as i32, sig as u32);
    if sig > 64 {
        return Err(EINVAL);
    }
    let procs = PROCS.get();
    let there = procs
        .list
        .iter()
        .any(|t| t.tid == t.pid && t.pid as i32 == pid);
    if pid <= 0 || !there {
        return Err(ESRCH);
    }
    if sig != 0 {
        send(pid as u32, sig, None);
    }
    Ok(0)
}

/// tgkill and tkill: a signal for one thread (glibc's raise and abort).
pub fn tkill(tid: u64, sig: u64) -> Result<u64> {
    let sig = sig as u32;
    if sig > 64 {
        return Err(EINVAL);
    }
    let t = PROCS
        .get()
        .list
        .iter()
        .find(|t| t.tid == tid as u32 && !t.exited);
    let pid = t.ok_or(ESRCH)?.pid;
    if sig != 0 {
        send(pid, sig, Some(tid as u32));
    }
    Ok(0)
}

pub fn wait4(pid: u64, status: u64, options: u64) -> Result<u64> {
    let procs = PROCS.get();
    let me = procs.list[procs.current].pid;
    let wanted =
        |t: &Thread| t.tid == t.pid && t.ppid == me && (pid as i32 <= 0 || t.pid == pid as u32);
    let found = procs
        .list
        .iter()
        .position(|t| wanted(t) && t.zombie.is_some());
    let Some(i) = found else {
        return match procs.list.iter().any(wanted) {
            false => Err(ECHILD),
            true if options as u32 & WNOHANG != 0 => Ok(0),
            true => Err(BLOCK),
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
            t.wait = Some(Wait::Futex(addr));
            // FUTEX_WAIT's timeout is relative; FUTEX_WAIT_BITSET's is a
            // time on the monotonic clock, or with FUTEX_CLOCK_REALTIME on
            // the wall clock.
            let clock = match op & FUTEX_CLOCK_REALTIME {
                0 => CLOCK_MONOTONIC,
                _ => CLOCK_REALTIME,
            };
            t.timeout = (timeout != 0)
                .then(|| time::deadline(time::timespec(timeout), cmd != FUTEX_WAIT, clock));
            Err(BLOCK)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => Ok(futex_wake(addr, val)),
        _ => Err(ENOSYS),
    }
}

/// Wake up to `n` threads of this process waiting on `addr`.
fn futex_wake(addr: u64, n: u64) -> u64 {
    let pid = cur().pid;
    let mut woken = 0;
    for t in PROCS.get().list.iter_mut() {
        if woken < n && t.pid == pid && t.wait == Some(Wait::Futex(addr)) {
            wake(t, Ok(0));
            woken += 1;
        }
    }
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
