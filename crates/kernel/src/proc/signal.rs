//! Signals: their actions and masks, sending them (kill, a child's exit,
//! a fault), and running a handler on the program's stack, or ending the
//! process.

use super::*;
use crate::time::SEC;
use crate::user;
use alloc::collections::BTreeMap;

/// A thread's stack for handlers (sigaltstack's stack_t, a word per
/// field, as the program wrote them): none at first (SS_DISABLE).
#[derive(Clone)]
#[repr(C)]
pub(super) struct AltStack {
    sp: u64,
    flags: u64,
    size: u64,
}

impl Default for AltStack {
    fn default() -> Self {
        AltStack { sp: 0, flags: SS_DISABLE as u64, size: 0 }
    }
}

impl AltStack {
    fn words(&self) -> [u64; 3] {
        [self.sp, self.flags, self.size]
    }
}

/// The handlers that aren't functions.
const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

/// A signal's action, as rt_sigaction takes it (struct sigaction): the
/// handler (or SIG_DFL, SIG_IGN), flags, the restorer it returns to, and
/// the mask it runs with.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(super) struct Action {
    handler: u64,
    flags: u64,
    restorer: u64,
    mask: u64,
}

/// Every signal's action (Default isn't derived for arrays over 32, hence
/// the impl).
#[derive(Clone, Copy)]
pub(super) struct SigActions([Action; 64]);
/// A process's actions, shared by its threads.
pub(super) type SigActionsRef = Rc<RefCell<SigActions>>;

impl Default for SigActions {
    fn default() -> Self {
        SigActions([Action::default(); 64])
    }
}

impl SigActions {
    fn get(&self, sig: u32) -> &Action {
        &self.0[sig as usize - 1]
    }

    fn get_mut(&mut self, sig: u32) -> &mut Action {
        &mut self.0[sig as usize - 1]
    }
}

/// A process's handlers after exec: the default, but for ignored signals.
pub(super) fn after_exec(actions: &SigActionsRef) -> SigActionsRef {
    let actions = actions.borrow().0;
    let reset = |a: Action| if a.handler == SIG_IGN { a } else { Action::default() };
    Rc::new(RefCell::new(SigActions(actions.map(reset))))
}

/// `sig`'s handler in `actions`.
fn handler_of(actions: &SigActionsRef, sig: u32) -> u64 {
    actions.borrow().get(sig).handler
}

pub(super) fn bit(sig: u32) -> u64 {
    1 << (sig - 1)
}

/// Signals no mask may block.
pub(super) const UNBLOCKABLE: u64 = 1 << (SIGKILL - 1) | 1 << (SIGSTOP - 1);

pub fn rt_sigaction(sig: u64, new: u64, old: u64) -> Result<u64> {
    let sig = sig as u32;
    if !(1..=64).contains(&sig) || new != 0 && bit(sig) & UNBLOCKABLE != 0 {
        return Err(EINVAL);
    }
    let new = (new != 0).then(|| user::read_struct::<Action>(new));
    if let Some(new) = &new
        && new.flags & (SA_NODEFER | SA_RESETHAND) as u64 != 0
    {
        crate::host::missing(format_args!("SA_NODEFER and SA_RESETHAND (ignored)"));
    }
    let mut actions = cur().actions.borrow_mut();
    let action = actions.get_mut(sig);
    if old != 0 {
        crate::user::write_struct(old, action)?;
    }
    if let Some(new) = new {
        *action = new;
    }
    Ok(0)
}

pub fn rt_sigprocmask(how: u64, set: u64, old: u64) -> Result<u64> {
    let t = cur();
    let mask = t.sigmask;
    if set != 0 {
        let set = crate::user::read_struct::<u64>(set);
        t.sigmask = match how as u32 {
            SIG_BLOCK => mask | set,
            SIG_UNBLOCK => mask & !set,
            SIG_SETMASK => set,
            _ => return Err(EINVAL),
        } & !UNBLOCKABLE;
    }
    crate::user::write_u64s(old, &[mask]);
    Ok(0)
}

/// Wait with `mask` (or none: the thread's own, as pause) until a signal
/// comes; its handler runs, and then the old mask is back (busybox sh's
/// `wait` waits for SIGCHLD so).
pub fn rt_sigsuspend(mask: Option<u64>) -> Result<u64> {
    let t = cur();
    let mask = mask.unwrap_or(t.sigmask) & !UNBLOCKABLE;
    if t.pending & !mask == 0 {
        return Err(BLOCK);
    }
    t.suspend_mask = Some(t.sigmask);
    t.sigmask = mask;
    Err(EINTR)
}

/// A wait that passes a sigmask (ppoll, pselect6, epoll_pwait; `set` 0
/// for none): if it would block, it waits as rt_sigsuspend with that mask,
/// so a signal the mask lets in ends it with EINTR and the old mask is
/// back after the handler.
pub fn with_sigmask(set: u64, ret: Result<u64>) -> Result<u64> {
    if set == 0 || ret != Err(BLOCK) {
        return ret;
    }
    rt_sigsuspend(Some(crate::user::read_struct::<u64>(set)))
}

/// Linux's x86-64 ucontext, in words: flags, link, the stack_t, the
/// sigcontext (32 words: the registers, then cs and ss, err, trapno,
/// oldmask, cr2, fpstate, reserved), the mask.
const UC_STACK: usize = 2;
const UC_MCONTEXT: usize = 5;
const MC_SEGMENTS: usize = UC_MCONTEXT + 18;
const MC_ERR: usize = UC_MCONTEXT + 19;
const MC_TRAPNO: usize = UC_MCONTEXT + 20;
const MC_OLDMASK: usize = UC_MCONTEXT + 21;
const MC_CR2: usize = UC_MCONTEXT + 22;
const UC_SIGMASK: usize = UC_MCONTEXT + 32;
const UCONTEXT: u64 = (UC_SIGMASK as u64 + 1) * 8;
/// The signal frame: the return address, the ucontext, a siginfo.
const FRAME: u64 = 8 + UCONTEXT + 128;

/// On the way back to the program: if a signal waits that it doesn't
/// block, run its handler. The frame goes on the program's stack, below its
/// red zone, as Linux lays it out; the FPU state stays here.
pub fn deliver(frame: &mut TrapFrame) {
    let t = cur();
    let ready = t.pending & !t.sigmask;
    // Just switched to, at a syscall that blocked: it runs again first, as
    // Linux checks again before it gives EINTR (a child's exit both ends
    // wait4 and sends SIGCHLD); blocking again, it gets the signal then.
    if ready == 0 || t.retry && t.blocked_at.is_none() {
        return;
    }
    let sig = ready.trailing_zeros() + 1;
    t.pending &= !bit(sig);
    // Blocked when sent, now unblocked: spare pid 1 its default end, as
    // `send` does, except for the kernel's own SIGKILL (out of memory).
    if t.pid == 1 && sig != SIGKILL && handler_of(&t.actions, sig) == SIG_DFL && fatal(sig) {
        // A wait's mask goes, as in `act_on`.
        t.sigmask = t.suspend_mask.take().unwrap_or(t.sigmask);
        return;
    }
    act_on(frame, sig);
}

/// Act on `sig` for the current thread: run its handler, or end the
/// process if that is the default.
fn act_on(frame: &mut TrapFrame, sig: u32) {
    let t = cur();
    let Action { handler, flags, restorer, mask } = *t.actions.borrow().get(sig);
    if handler == SIG_DFL && fatal(sig) {
        // Killed: the process ends, and the next thread runs (and maybe
        // gets a signal of its own).
        let _ = end_process(sig);
        reschedule(frame);
        return deliver(frame);
    }
    if handler == SIG_DFL || handler == SIG_IGN {
        // SIG_DFL (one that does nothing) or SIG_IGN; a wait's mask goes.
        t.sigmask = t.suspend_mask.take().unwrap_or(t.sigmask);
        return;
    }
    // Woken from a wait, the thread's syscall ends first; else the handler's
    // first syscall (Go's rt_sigreturn) would end with its result.
    if let Some(ret) = t.woken.take() {
        frame.finish_syscall(ret.unwrap_or_else(|e| -(e as i64) as u64));
        t.retry = false;
    }
    // Blocked in a syscall that would run again: Linux ends it, EINTR,
    // unless the handler asks it restarted (SA_RESTART) and it isn't a wait
    // for a signal, a poll, or a sleep (pause would wait on forever).
    if core::mem::take(&mut t.retry) {
        (t.wait, t.blocked_at) = (None, None);
        let nr = frame.rax as u32;
        let waits = matches!(
            nr,
            __NR_pause
                | __NR_rt_sigsuspend
                | __NR_rt_sigtimedwait
                | __NR_poll
                | __NR_ppoll
                | __NR_select
                | __NR_pselect6
                | __NR_epoll_wait
                | __NR_epoll_pwait
                | __NR_nanosleep
                | __NR_clock_nanosleep
        );
        if flags & SA_RESTART as u64 == 0 || waits {
            t.timeout = None;
            frame.finish_syscall(-(EINTR as i64) as u64);
        }
    }
    let old_mask = t.suspend_mask.take().unwrap_or(t.sigmask);
    t.fpu.save();
    t.handler_fpus.push(t.fpu.clone());
    // On the alternate stack if the handler asks (SA_ONSTACK) and there is
    // one (Go's handlers insist), unless already on it.
    let alt = &t.sigaltstack;
    let on_alt = (alt.sp..alt.sp + alt.size).contains(&frame.rsp);
    let use_alt = flags & SA_ONSTACK as u64 != 0 && alt.flags & SS_DISABLE as u64 == 0;
    let top = if use_alt && !on_alt {
        alt.sp + alt.size
    } else {
        frame.rsp - 128 // below the red zone
    };
    let sp = ((top - FRAME) & !15) - 8;
    let uc = sp + 8;
    let info = uc + UCONTEXT;
    let mut words = [0u64; FRAME as usize / 8];
    words[0] = restorer;
    let ucontext = &mut words[1..];
    ucontext[UC_STACK..][..3].copy_from_slice(&alt.words());
    ucontext[UC_MCONTEXT..][..18].copy_from_slice(&frame.sigcontext());
    // cs, gs, fs, ss, 16 bits each from the low end (gs and fs 0).
    ucontext[MC_SEGMENTS] = crate::arch::USER_DS << 48 | crate::arch::USER_CS;
    ucontext[MC_OLDMASK] = old_mask;
    ucontext[MC_ERR] = t.fault.err;
    ucontext[MC_TRAPNO] = t.fault.trapno;
    ucontext[MC_CR2] = t.fault.addr;
    ucontext[UC_SIGMASK] = old_mask;
    let siginfo = &mut words[1 + UCONTEXT as usize / 8..];
    siginfo[0] = sig as u64; // si_signo, si_errno
    siginfo[1..4].copy_from_slice(&match sig {
        // si_code, then si_pid and si_uid, si_status: the exit code, or
        // the signal that killed it.
        SIGCHLD => match t.child.status & TERMSIG {
            0 => [CLD_EXITED as u64, t.child.pid as u64, t.child.status as u64 >> EXIT_SHIFT],
            sig => [CLD_KILLED as u64, t.child.pid as u64, sig as u64],
        },
        _ => [t.fault.code as u64, t.fault.addr, 0], // si_code, si_addr
    });
    crate::user::write_u64s(sp, &words);
    frame.enter_handler(handler, sp, [sig as u64, info, uc]);
    t.sigmask |= bit(sig) | mask & !UNBLOCKABLE;
}

/// Back from a handler: the program's registers and mask as the frame
/// holds them (a handler may change them), and its FPU state as it was.
pub fn rt_sigreturn(frame: &mut TrapFrame) -> Result<u64> {
    let uc = frame.rsp; // the handler returned: sp is at uc
    let ucontext: [u64; UCONTEXT as usize / 8] = user::read_struct(uc);
    frame.set_sigcontext(ucontext[UC_MCONTEXT..][..18].try_into().unwrap());
    let t = cur();
    t.sigmask = ucontext[UC_SIGMASK] & !UNBLOCKABLE;
    if let Some(fpu) = t.handler_fpus.pop() {
        t.fpu = fpu;
        t.fpu.restore();
    }
    Ok(frame.rax) // the syscall's result becomes rax: keep the restored one
}

pub fn sigaltstack(new: u64, old: u64) -> Result<u64> {
    let t = cur();
    crate::user::write_u64s(old, &t.sigaltstack.words());
    if new != 0 {
        t.sigaltstack = user::read_struct(new);
    }
    Ok(0)
}

/// A fault in the program: its handler runs if it has one and doesn't
/// block the signal; otherwise the process ends, killed by it (Linux
/// forces the default action so).
pub fn fault(sig: u32, fault: Fault, frame: &mut TrapFrame) {
    let t = cur();
    let mut actions = t.actions.borrow_mut();
    let action = actions.get_mut(sig);
    if action.handler == SIG_DFL || action.handler == SIG_IGN || t.sigmask & bit(sig) != 0 {
        *action = Action::default();
    }
    drop(actions);
    t.fault = fault;
    act_on(frame, sig);
}

/// Whether a signal's default action ends the process (the rest's ignore
/// it, or would stop it, which nothing here does).
fn fatal(sig: u32) -> bool {
    !matches!(sig, SIGCHLD | SIGCONT | SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU | SIGURG | SIGWINCH)
}

/// Send `sig` to process `pid`: to `tid` if given, else the current thread
/// if it is in `pid` and doesn't block it, else any thread that doesn't,
/// else the first. Returns that thread's index, or None if the signal is
/// dropped: unblocked, and ignored (explicitly or by default) or, for pid
/// 1, fatal by default (Linux spares a namespace's init).
fn send(pid: u32, sig: u32, tid: Option<u32>) -> Option<usize> {
    let threads = THREADS.get();
    let list = &mut threads.all;
    let live = |t: &Thread| t.pid == pid && !t.exited && tid.is_none_or(|tid| t.tid == tid);
    let first = list.iter().position(live)?;
    // rt_sigaction leaves SIGKILL's action the default. An ignored signal
    // is dropped, but a blocked one waits: its handler may change before it
    // is unblocked (sigtimedwait takes it so).
    let handler = handler_of(&list[first].actions, sig);
    let blocked = list[first].sigmask & bit(sig) != 0;
    if !blocked && (handler == SIG_IGN || handler == SIG_DFL && (!fatal(sig) || pid == 1)) {
        return None;
    }
    let open = |t: &Thread| live(t) && t.sigmask & bit(sig) == 0;
    let i = if open(&list[threads.current]) {
        threads.current
    } else {
        list.iter().position(open).unwrap_or(first)
    };
    let wakes = open(&list[i]);
    let t = &mut list[i];
    t.pending |= bit(sig);
    // A futex wait or sleep ends for the handler: the syscall gives EINTR
    // or restarts (`act_on`) with its deadline kept. A blocked thread looks
    // again.
    if wakes && t.wait.take().is_some() {
        t.blocked_at = None;
    }
    notify();
    Some(i)
}

/// SIGCHLD for `parent`, if it handles it: by default it is ignored.
pub(super) fn sigchld(parent: u32, child: u32, status: u32) {
    if let Some(i) = send(parent, SIGCHLD, None) {
        THREADS.get().all[i].child = ChildExit { pid: child, status };
    }
}

/// A write's result: EPIPE (no reader left) also sends SIGPIPE to the
/// writing thread, as Linux does, which by default ends it (`... | head`).
pub fn sigpipe(ret: Result<u64>) -> Result<u64> {
    if ret == Err(EPIPE) {
        let t = cur();
        send(t.pid, SIGPIPE, Some(t.tid));
    }
    ret
}

/// Each process's real-time timer (setitimer's ITIMER_REAL, alarm), by
/// pid: when it fires, in virtual time, once. A fork's child has none;
/// exec keeps it, as on Linux.
static TIMERS: Global<BTreeMap<u32, u64>> = Global::new(BTreeMap::new());

/// What is left of the current process's timer.
fn timer() -> u64 {
    TIMERS.get().get(&cur().pid).map_or(0, |when| when.saturating_sub(time::now()))
}

fn arm(value: u64) {
    if value == 0 {
        TIMERS.get().remove(&cur().pid);
    } else {
        TIMERS.get().insert(cur().pid, time::now().saturating_add(value));
    }
}

/// setitimer(ITIMER_REAL): SIGALRM in virtual time, once (a repeating timer
/// is logged as missing). The timers of CPU time are EINVAL: it isn't
/// counted.
pub fn setitimer(which: u64, new: u64, old: u64) -> Result<u64> {
    if which != ITIMER_REAL as u64 {
        return Err(EINVAL);
    }
    // struct itimerval: the interval, then the value, as timevals.
    let left = timer();
    crate::user::write_u64s(old, &[0, 0, left / SEC, left % SEC / 1000]);
    if new != 0 {
        let [is, ius, vs, vus]: [u64; 4] = user::read_struct(new);
        if is != 0 || ius != 0 {
            crate::host::missing(format_args!("setitimer's interval (fires once)"));
        }
        arm(vs.saturating_mul(SEC).saturating_add(vus.saturating_mul(1000)));
    }
    Ok(0)
}

/// alarm: the seconds left of the timer before, rounded up.
pub fn alarm(secs: u64) -> Result<u64> {
    let left = timer();
    arm(secs as u32 as u64 * SEC);
    Ok(left.div_ceil(SEC))
}

/// rt_sigtimedwait: take a pending signal in `set` and return its number,
/// or wait for one until the timeout (EAGAIN).
pub fn sigtimedwait(set: u64, info: u64, timeout: u64) -> Result<u64> {
    let set = user::read_struct::<u64>(set) & !UNBLOCKABLE;
    // On any thread of the process: one blocking it may have it (OCaml's
    // waits on a thread of its own, the others blocking it too).
    let pid = cur().pid;
    let mine = |t: &&mut Thread| t.pid == pid && !t.exited && t.pending & set != 0;
    if let Some(t) = THREADS.get().all.iter_mut().find(mine) {
        let sig = (t.pending & set).trailing_zeros() + 1;
        t.pending &= !bit(sig);
        crate::user::write_u64s(info, &[sig as u64, 0, 0, 0]); // si_signo; si_code SI_USER
        return Ok(sig as u64);
    }
    let wait = time::timeout(timeout);
    if wait == Some(0) || timed_out() {
        return Err(EAGAIN);
    }
    set_timeout(wait.map(|ns| time::deadline(ns, false, CLOCK_MONOTONIC)));
    Err(BLOCK)
}

/// SIGALRM for each timer due.
pub(super) fn fire_timers() {
    let now = time::now();
    if next_timer().is_none_or(|when| when > now) {
        return; // on every syscall: mostly no timer at all
    }
    let due: Vec<u32> =
        TIMERS.get().iter().filter(|(_, when)| **when <= now).map(|(&pid, _)| pid).collect();
    for pid in due {
        TIMERS.get().remove(&pid);
        send(pid, SIGALRM, None);
    }
}

/// A process's timer goes with it.
pub(super) fn drop_timer(pid: u32) {
    TIMERS.get().remove(&pid);
}

/// When the next timer fires.
pub(super) fn next_timer() -> Option<u64> {
    TIMERS.get().values().copied().min()
}

/// kill: a signal for a process (pid > 0), the caller's group (0), or group
/// -pid; every process (-1) is logged as missing. Signal 0 only
/// checks the target is there (a zombie still is, as a process).
pub fn kill(pid: u64, sig: u64) -> Result<u64> {
    let (pid, me) = (pid as i32, cur());
    if sig > 64 {
        return Err(EINVAL);
    }
    let leaders = THREADS.get().all.iter().filter(|t| t.tid == t.pid);
    let pids: Vec<u32> = match pid {
        1.. => leaders.filter(|t| t.pid as i32 == pid).map(|t| t.pid).collect(),
        -1 => {
            crate::host::missing(format_args!("kill(-1) (ESRCH)"));
            Vec::new()
        }
        _ => {
            let group = if pid == 0 { me.pgid } else { pid.unsigned_abs() };
            leaders.filter(|t| t.zombie.is_none() && t.pgid == group).map(|t| t.pid).collect()
        }
    };
    if pids.is_empty() {
        return Err(ESRCH);
    }
    for pid in pids {
        signal_to(pid, sig, None)?;
    }
    Ok(0)
}

/// tgkill and tkill: a signal for one thread (glibc's raise and abort).
pub fn tkill(tid: u64, sig: u64) -> Result<u64> {
    let t = THREADS.get().all.iter().find(|t| t.tid == tid as u32 && !t.exited);
    signal_to(t.ok_or(ESRCH)?.pid, sig, Some(tid as u32))
}

/// Signal 0 only checks the target is there; one past 64 is EINVAL.
fn signal_to(pid: u32, sig: u64, tid: Option<u32>) -> Result<u64> {
    match sig {
        65.. => Err(EINVAL),
        0 => Ok(0),
        _ => {
            send(pid, sig as u32, tid);
            Ok(0)
        }
    }
}
