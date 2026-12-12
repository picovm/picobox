//! Signals: their actions and masks, sending them (kill, a child's exit,
//! a fault), and running a handler on the program's stack, or ending the
//! process.

use super::*;
use alloc::collections::BTreeMap;

/// A thread's stack for handlers (sigaltstack's stack_t): none at first
/// (SS_DISABLE).
#[derive(Clone)]
pub(super) struct AltStack([u8; 24]);

impl Default for AltStack {
    fn default() -> Self {
        let mut ss = [0; 24];
        ss[8] = SS_DISABLE as u8;
        AltStack(ss)
    }
}

/// A signal's action, as rt_sigaction takes it: the handler (or SIG_DFL,
/// SIG_IGN), flags, the restorer it returns to, and the mask it runs with.
#[derive(Clone, Copy, Default)]
pub(super) struct Action([u64; 4]);

/// Every signal's action (Default goes only to arrays of 32).
#[derive(Clone, Copy)]
pub(super) struct Table([Action; 64]);
pub(super) type Actions = Rc<RefCell<Table>>;

impl Default for Table {
    fn default() -> Self {
        Table([Action::default(); 64])
    }
}

/// A process's handlers after exec: the default, but for ignored signals.
pub(super) fn after_exec(actions: &Actions) -> Actions {
    let actions = actions.borrow().0;
    Rc::new(RefCell::new(Table(actions.map(|a| match a.0[0] {
        1 => a, // SIG_IGN
        _ => Action::default(),
    }))))
}

/// Little-endian words.
fn u64s(bytes: &[u8]) -> Vec<u64> {
    (bytes.as_chunks::<8>().0.iter()).map(|w| u64::from_le_bytes(*w)).collect()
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
    let words = |addr| u64s(user_bytes(addr, 32));
    let new = (new != 0).then(|| Action(words(new).try_into().unwrap()));
    let actions = &mut cur().actions.borrow_mut().0[sig as usize - 1];
    crate::write_u64s(old, &actions.0);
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
    crate::write_u64s(old, &[mask]);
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

/// A wait that passes a mask (ppoll, pselect6, epoll_pwait: a sigset at
/// `set`, or none): while it would block, a signal the mask lets in ends
/// it, EINTR, and the handler runs, the old mask back after, as for
/// rt_sigsuspend (GNU make lets SIGCHLD in only so, waiting for a job).
pub fn masked(set: u64, ret: Result<u64>) -> Result<u64> {
    if set == 0 || ret != Err(BLOCK) {
        return ret;
    }
    rt_sigsuspend(set)
}

/// Linux's x86-64 ucontext, in words: flags, link, the stack_t, the
/// sigcontext (32 words: the registers, then cs and ss, err, trapno,
/// oldmask, cr2, fpstate, reserved), the mask.
const UC_STACK: usize = 2;
const UC_MCONTEXT: usize = 5;
const MC_SEGMENTS: usize = UC_MCONTEXT + 18;
const MC_OLDMASK: usize = UC_MCONTEXT + 21;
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
    if ready == 0 || t.retry && t.blocked.is_none() {
        return;
    }
    let sig = ready.trailing_zeros() + 1;
    t.pending &= !bit(sig);
    // One that waited blocked, now unblocked: pid 1 is spared its default
    // end, as when sent (`send`); the kernel's SIGKILL (out of memory) not.
    let handler = t.actions.borrow().0[sig as usize - 1].0[0];
    if t.pid == 1 && sig != SIGKILL && handler == 0 && fatal(sig) {
        if let Some(old) = t.suspend_mask.take() {
            t.sigmask = old; // a wait's mask goes, as in `run`
        }
        return;
    }
    run(frame, sig);
}

/// Act on `sig` for the current thread: run its handler, or end the
/// process if that is the default.
fn run(frame: &mut TrapFrame, sig: u32) {
    let t = cur();
    let Action([handler, flags, restorer, mask]) = t.actions.borrow().0[sig as usize - 1];
    if handler == 0 && fatal(sig) {
        // Killed: the process ends, and the next thread runs (and maybe
        // gets a signal of its own).
        let _ = end_process(sig);
        reschedule(frame);
        return deliver(frame);
    }
    if handler <= 1 {
        // SIG_DFL (one that does nothing) or SIG_IGN; a wait's mask goes.
        if let Some(old) = t.suspend_mask.take() {
            t.sigmask = old;
        }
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
        (t.wait, t.blocked) = (None, None);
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
            // A sleep tells what was left (nanosleep's rem; clock_nanosleep's
            // for a relative time).
            let [_, flags, _, rem, ..] = frame.args();
            let rem = match nr {
                __NR_nanosleep => flags,
                __NR_clock_nanosleep if flags as u32 & TIMER_ABSTIME == 0 => rem,
                _ => 0,
            };
            if let Some(when) = t.timeout.take() {
                let left = when.saturating_sub(time::now());
                crate::write_u64s(rem, &[left / 1_000_000_000, left % 1_000_000_000]);
            }
            frame.finish_syscall(-(EINTR as i64) as u64);
        }
    }
    let old_mask = t.suspend_mask.take().unwrap_or(t.sigmask);
    let mut cpu = Cpu::default();
    cpu.save();
    t.handler_cpus.push(cpu);
    // On the alternate stack if the handler asks (SA_ONSTACK) and there is
    // one (Go's handlers insist), unless already on it.
    let alt = u64s(&t.sigaltstack.0);
    let (alt_sp, alt_size) = (alt[0], alt[2]);
    let on_alt = (alt_sp..alt_sp + alt_size).contains(&frame.rsp);
    let use_alt = flags & SA_ONSTACK as u64 != 0 && alt[1] & SS_DISABLE as u64 == 0;
    let top = if use_alt && !on_alt {
        alt_sp + alt_size
    } else {
        frame.rsp - 128 // below the red zone
    };
    let sp = ((top - FRAME) & !15) - 8;
    let uc = sp + 8;
    let info = uc + UCONTEXT;
    let mut words = [0u64; FRAME as usize / 8];
    words[0] = restorer;
    let ucontext = &mut words[1..];
    ucontext[UC_STACK..][..3].copy_from_slice(&alt);
    ucontext[UC_MCONTEXT..][..18].copy_from_slice(&frame.sigcontext());
    // cs, gs, fs, ss, 16 bits each from the low end (gs and fs 0).
    ucontext[MC_SEGMENTS] = crate::arch::USER_DS << 48 | crate::arch::USER_CS;
    ucontext[MC_OLDMASK] = old_mask;
    ucontext[UC_SIGMASK] = old_mask;
    let siginfo = &mut words[1 + UCONTEXT as usize / 8..];
    siginfo[0] = sig as u64; // si_signo, si_errno
    siginfo[1..4].copy_from_slice(&match sig {
        // si_code, then si_pid and si_uid, si_status: the exit code, or
        // the signal that killed it.
        SIGCHLD => match t.child.1 & 0x7f {
            0 => [CLD_EXITED as u64, t.child.0 as u64, t.child.1 as u64 >> 8],
            sig => [CLD_KILLED as u64, t.child.0 as u64, sig as u64],
        },
        _ => [t.fault.0 as u64, t.fault.1, 0], // si_code, si_addr
    });
    crate::write_u64s(sp, &words);
    frame.enter_handler(handler, sp, [sig as u64, info, uc]);
    if flags & SA_NODEFER as u64 == 0 {
        t.sigmask |= bit(sig);
    }
    t.sigmask |= mask & !UNBLOCKABLE;
    if flags & SA_RESETHAND as u64 != 0 {
        t.actions.borrow_mut().0[sig as usize - 1] = Action::default();
    }
}

/// Back from a handler: the program's registers and mask as the frame
/// holds them (a handler may change them), and its FPU state as it was.
pub fn rt_sigreturn(frame: &mut TrapFrame) -> Result<u64> {
    let uc = frame.rsp; // the handler returned: sp is at uc
    let ucontext = u64s(user_bytes(uc, UCONTEXT as usize));
    frame.set_sigcontext(ucontext[UC_MCONTEXT..][..18].try_into().unwrap());
    let t = cur();
    t.sigmask = ucontext[UC_SIGMASK] & !UNBLOCKABLE;
    if let Some(cpu) = t.handler_cpus.pop() {
        cpu.restore();
    }
    Ok(frame.rax) // the syscall's result becomes rax: keep the restored one
}

pub fn sigaltstack(new: u64, old: u64) -> Result<u64> {
    let t = cur();
    crate::write_u64s(old, &u64s(&t.sigaltstack.0));
    if new != 0 {
        t.sigaltstack.0.copy_from_slice(user_bytes(new, 24));
    }
    Ok(0)
}

/// A fault in the program: its handler runs if it has one and doesn't
/// block the signal; otherwise the process ends, killed by it (Linux
/// forces the default action so).
pub fn fault(sig: u32, code: u32, addr: u64, frame: &mut TrapFrame) {
    let t = cur();
    let mut actions = t.actions.borrow_mut();
    let action = &mut actions.0[sig as usize - 1];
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
    !matches!(sig, SIGCHLD | SIGCONT | SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU | SIGURG | SIGWINCH)
}

/// `sig` for process `pid` (to thread `tid` if given, else to the current
/// thread if it is one of its and doesn't block it, else to one that
/// doesn't, else to any), unless the process ignores it, or it is pid 1
/// and would end (as Linux spares a namespace's init), and doesn't block
/// it; that thread's index.
fn send(pid: u32, sig: u32, tid: Option<u32>) -> Option<usize> {
    let procs = PROCS.get();
    let list = &mut procs.list;
    let live = |t: &Thread| t.pid == pid && !t.exited && tid.is_none_or(|tid| t.tid == tid);
    let first = list.iter().position(live)?;
    // rt_sigaction leaves SIGKILL's action the default. An ignored signal
    // is dropped, but a blocked one waits: its handler may change before it
    // is unblocked (sigtimedwait takes it so).
    let handler = list[first].actions.borrow().0[sig as usize - 1].0[0];
    let blocked = list[first].sigmask & bit(sig) != 0;
    if !blocked && (handler == 1 || handler == 0 && (!fatal(sig) || pid == 1)) {
        return None;
    }
    let open = |t: &Thread| live(t) && t.sigmask & bit(sig) == 0;
    let i = if open(&list[procs.current]) {
        procs.current
    } else {
        list.iter().position(open).unwrap_or(first)
    };
    let wakes = open(&list[i]);
    let t = &mut list[i];
    t.pending |= bit(sig);
    // A thread waiting in a futex (tokio's, for its self-pipe's reader) or
    // asleep stops waiting, for the handler (or its end): its syscall ends
    // EINTR or runs again (`run`), keeping its deadline; one blocked looks
    // again.
    if wakes && t.wait.take().is_some() {
        t.blocked = None;
    }
    event();
    Some(i)
}

/// SIGCHLD for `parent`, if it handles it: by default it is ignored.
pub(super) fn sigchld(parent: u32, child: u32, status: u32) {
    if let Some(i) = send(parent, SIGCHLD, None) {
        PROCS.get().list[i].child = (child, status);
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
/// pid: when it next fires, in virtual time, and its interval. A fork's
/// child has none; exec keeps it, as on Linux.
static TIMERS: Global<BTreeMap<u32, (u64, u64)>> = Global::new(BTreeMap::new());

/// What is left of the current process's timer, and its interval.
fn timer() -> (u64, u64) {
    let left = |(when, interval): &(u64, u64)| (when.saturating_sub(time::now()), *interval);
    TIMERS.get().get(&cur().pid).map_or((0, 0), left)
}

fn arm(value: u64, interval: u64) {
    match value {
        0 => _ = TIMERS.get().remove(&cur().pid),
        _ => _ = TIMERS.get().insert(cur().pid, (time::now().saturating_add(value), interval)),
    }
}

/// struct itimerval: the interval, then the value, as timevals.
fn itimerval(addr: u64, (left, interval): (u64, u64)) {
    let tv = |ns: u64| [ns / 1_000_000_000, ns % 1_000_000_000 / 1000];
    crate::write_u64s(addr, &[tv(interval), tv(left)].concat());
}

/// ITIMER_REAL's SIGALRM comes in virtual time; ITIMER_VIRTUAL's and
/// ITIMER_PROF's never do, as CPU time isn't counted.
pub fn setitimer(which: u64, new: u64, old: u64) -> Result<u64> {
    if which > 2 {
        return Err(EINVAL);
    }
    itimerval(old, if which == 0 { timer() } else { (0, 0) });
    if which == 0 && new != 0 {
        let [is, ius, vs, vus] = u64s(user_bytes(new, 32))[..] else { unreachable!() };
        if ius >= 1_000_000 || vus >= 1_000_000 {
            return Err(EINVAL);
        }
        let ns = |s: u64, us: u64| s.saturating_mul(1_000_000_000).saturating_add(us * 1000);
        arm(ns(vs, vus), ns(is, ius));
    }
    Ok(0)
}

/// alarm: the seconds left of the timer before, rounded up.
pub fn alarm(secs: u64) -> Result<u64> {
    let (left, _) = timer();
    arm(secs as u32 as u64 * 1_000_000_000, 0);
    Ok(left.div_ceil(1_000_000_000))
}

/// rt_sigtimedwait (sigwait; OCaml's Thread.wait_signal): a signal of
/// `set` that waits, taken, its number back; or a wait for one, until the
/// timeout if any (EAGAIN).
pub fn sigtimedwait(set: u64, info: u64, timeout: u64) -> Result<u64> {
    let set = u64::from_le_bytes(user_bytes(set, 8).try_into().unwrap()) & !UNBLOCKABLE;
    // On any thread of the process: one blocking it may have it (OCaml's
    // waits on a thread of its own, the others blocking it too).
    let pid = cur().pid;
    let mine = |t: &&mut Thread| t.pid == pid && !t.exited && t.pending & set != 0;
    if let Some(t) = PROCS.get().list.iter_mut().find(mine) {
        let sig = (t.pending & set).trailing_zeros() + 1;
        t.pending &= !bit(sig);
        crate::write_u64s(info, &[sig as u64, 0, 0, 0]); // si_signo; si_code SI_USER
        return Ok(sig as u64);
    }
    let wait = (timeout != 0).then(|| time::timespec(timeout));
    if wait == Some(0) || timed_out() {
        return Err(EAGAIN);
    }
    set_timeout(wait.map(|ns| time::deadline(ns, false, CLOCK_MONOTONIC)));
    Err(BLOCK)
}

/// Wait until a signal comes (pause).
pub fn pause() -> Result<u64> {
    let t = cur();
    if t.pending & !t.sigmask == 0 { Err(BLOCK) } else { Err(EINTR) }
}

/// SIGALRM for each timer due; it fires again after its interval, if any.
pub(super) fn fire_timers() {
    let now = time::now();
    if next_timer().is_none_or(|when| when > now) {
        return; // on every syscall: mostly no timer at all
    }
    let due: Vec<u32> =
        TIMERS.get().iter().filter(|(_, t)| t.0 <= now).map(|(&pid, _)| pid).collect();
    for pid in due {
        // One no thread takes (ignored, or pid 1's default) fires no more.
        let taken = send(pid, SIGALRM, None).is_some();
        let timers = TIMERS.get();
        match timers.get_mut(&pid) {
            Some((when, interval)) if taken && *interval > 0 => *when += *interval,
            _ => _ = timers.remove(&pid),
        }
    }
}

/// A process's timer goes with it.
pub(super) fn drop_timer(pid: u32) {
    TIMERS.get().remove(&pid);
}

/// When the next timer fires.
pub(super) fn next_timer() -> Option<u64> {
    TIMERS.get().values().map(|t| t.0).min()
}

/// kill: a signal for a process (pid > 0), the caller's group (0), every
/// process but the caller and pid 1 (-1), or group -pid. Signal 0 only
/// checks the target is there (a zombie still is, as a process).
pub fn kill(pid: u64, sig: u64) -> Result<u64> {
    let (pid, me) = (pid as i32, cur());
    if sig > 64 {
        return Err(EINVAL);
    }
    let leaders = PROCS.get().list.iter().filter(|t| t.tid == t.pid);
    let pids: Vec<u32> = match pid {
        1.. => leaders.filter(|t| t.pid as i32 == pid).map(|t| t.pid).collect(),
        _ => {
            let group = match pid {
                0 => Some(me.pgid),
                -1 => None,
                g => Some(g.unsigned_abs()),
            };
            let take = |t: &&Thread| t.zombie.is_none() && group.is_none_or(|g| t.pgid == g);
            let others = |t: &&Thread| group.is_some() || t.pid != me.pid && t.pid != 1;
            leaders.filter(take).filter(others).map(|t| t.pid).collect()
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
    let t = PROCS.get().list.iter().find(|t| t.tid == tid as u32 && !t.exited);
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
