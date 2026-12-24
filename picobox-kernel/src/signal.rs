//! Signals: their actions and masks, sending them (kill, a child's exit,
//! a fault), and running a handler on the program's stack, or ending the
//! process.

use crate::arch::{Context, Regs, XSTATE_BV};
use crate::sched::reschedule;
use crate::task::{ChildExit, find};
use crate::task::{State, TASKS, Thread, child_info, current, end_process, process, processes};
use crate::wait::{Interrupted, Key, end_for_signal, wait_on, wait_until, wake};
use crate::{Result, time, uaccess};
use alloc::vec::Vec;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::*;

// ## Actions and masks: `rt_sigaction`, `rt_sigprocmask`, and waiting for a signal

/// The handlers that aren't functions.
const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

/// A signal's action, as rt_sigaction takes it (struct sigaction): the
/// handler (or SIG_DFL, SIG_IGN), flags, the restorer it returns to, and
/// the mask it runs with.
#[derive(Clone, Copy)]
#[repr(C)]
struct Action {
    handler: u64 = SIG_DFL,
    flags: u64 = 0,
    restorer: u64 = 0,
    mask: u64 = 0,
}

/// A process's signal state: its handlers, the signals pending on it, and,
/// for a waiting SIGCHLD, the child that exited last.
#[derive(Default)]
pub(crate) struct ProcessSignals {
    /// Every signal's action, for signals 1 to _NSIG (`action`). Default
    /// isn't derived for arrays over 32, so the field gives its default.
    actions: [Action; _NSIG as usize] = [Action { .. }; _NSIG as usize],
    /// The signals sent to the process (kill, a child's SIGCHLD, an alarm),
    /// a bit per signal; any of its threads that doesn't block a signal
    /// takes it.
    pending: u64,
    /// Who sent each signal pending on just one of its threads (`Sender`);
    /// a signal to the process names no sender, unlike Linux. Kept here, not
    /// in the small `Thread`, so two threads with one signal pending from
    /// two senders both show the last.
    thread_from: [Sender; 64] = [0; 64],
    child_exit: ChildExit,
}

impl ProcessSignals {
    fn action(&mut self, sig: u32) -> &mut Action {
        &mut self.actions[sig as usize - 1]
    }
}

/// A pending signal's sender, as the si_pid and si_uid of its siginfo: a
/// pid and a real uid, or 0 if the kernel sent it (SIGCHLD's siginfo
/// describes the child; an alarm's and SIGPIPE's are SI_USER from no one).
type Sender = u64;

pub(crate) fn sender(pid: u32, uid: u32) -> Sender {
    pid as u64 | (uid as u64) << 32
}

/// A thread's signal state: the signals it blocks (`mask`), and those sent
/// to it alone (tkill, tgkill, SIGPIPE), a bit per signal, which stay with
/// the thread.
pub(crate) struct ThreadSignals {
    pub(crate) mask: u64 = 0,
    pub(crate) pending: u64 = 0,
    /// The mask before rt_sigsuspend, for the handler it ends in to restore.
    pub(crate) saved_mask: Option<u64> = None,
    /// Its alternate signal stack (stack_t), kept for when signals come.
    pub(crate) altstack: AltStack = AltStack { .. },
}

/// Signals no mask may block.
const UNBLOCKABLE: u64 = bit(SIGKILL) | bit(SIGSTOP);

pub fn rt_sigaction(sig: u64, new: u64, old: u64) -> Result<u64> {
    let sig = sig as u32;
    if !(1..=_NSIG).contains(&sig) || (new != 0 && bit(sig) & UNBLOCKABLE != 0) {
        return Err(EINVAL);
    }
    let new = if new == 0 { None } else { Some(uaccess::read_struct::<Action>(new)?) };
    let previous = *process().signals.action(sig);
    uaccess::write_unless_null(old, &previous)?;
    if let Some(new) = new {
        if new.flags & (SA_NODEFER | SA_RESETHAND) as u64 != 0 {
            missing!("SA_NODEFER and SA_RESETHAND (ignored)");
        }
        *process().signals.action(sig) = new;
    }
    Ok(0)
}

pub fn rt_sigprocmask(how: u64, set: u64, old: u64) -> Result<u64> {
    let mask = current().signals.mask;
    if set != 0 {
        let set = uaccess::read_struct::<u64>(set)?;
        let new = match how as u32 {
            SIG_BLOCK => mask | set,
            SIG_UNBLOCK => mask & !set,
            SIG_SETMASK => set,
            _ => return Err(EINVAL),
        };
        current().signals.mask = new & !UNBLOCKABLE;
    }
    uaccess::write_unless_null(old, &mask).map(|_| 0)
}

/// Wait with `mask` until a signal comes; its handler runs, and then the
/// old mask is back (busybox sh's `wait` waits for SIGCHLD this way). The
/// mask is the thread's while it waits, so a signal it blocks doesn't end
/// the wait; a poll's wait that ends some other way puts the old mask back
/// (`restore_mask`).
pub fn rt_sigsuspend(mask: u64) -> Result<u64> {
    let t = current();
    let mask = mask & !UNBLOCKABLE;
    t.signals.saved_mask.get_or_insert(t.signals.mask); // a wait run again keeps the first
    t.signals.mask = mask;
    if t.deliverable_signals() == 0 {
        wait_until(None)?; // no deadline (a poll's has not passed), so it waits
    }
    Err(EINTR)
}

/// rt_sigtimedwait: take a pending signal in `set` and return its number,
/// or wait for one until the timeout (EAGAIN).
pub fn rt_sigtimedwait(set: u64, info: u64, timeout: u64) -> Result<u64> {
    let set = uaccess::read_struct::<u64>(set)? & !UNBLOCKABLE;
    // It takes its own signals and its process's, as on Linux, because
    // OCaml's signal thread waits this way while every thread blocks them.
    let t = current();
    let ready = t.pending() & set;
    if ready != 0 {
        let sig = ready.trailing_zeros() + 1;
        let (code, from) = t.take(sig);
        uaccess::write_unless_null(info, &siginfo(sig, code, from))?;
        return Ok(sig as u64);
    }
    wait_on(Key::Process(process().pid)); // a signal sent to it wakes it
    wait_until(time::deadline(time::timeout(timeout)?, false, CLOCK_MONOTONIC)?)?;
    Err(EAGAIN)
}

/// The thread's own mask back after a wait with a mask (`rt_sigsuspend`).
pub fn restore_mask() {
    let t = current();
    t.signals.mask = t.take_mask_to_save();
}

/// A process's handlers after exec: the default, except for ignored signals.
fn after_exec(actions: &[Action; _NSIG as usize]) -> [Action; _NSIG as usize] {
    let reset = |a: Action| if a.handler == SIG_IGN { a } else { Action { .. } };
    actions.map(reset)
}

/// A new process's signal state: its parent's handlers, or those exec
/// would leave (`clear`: clone3's CLONE_CLEAR_SIGHAND, glibc's
/// posix_spawn); nothing pending.
pub(crate) fn for_new_process(parent: &ProcessSignals, clear: bool) -> ProcessSignals {
    let actions = if clear { after_exec(&parent.actions) } else { parent.actions };
    ProcessSignals { actions, ..Default::default() }
}

/// A new thread's signal state: its maker's mask, and its maker's
/// alternate stack, except for a thread in the same memory (`own_stack`),
/// which starts with none.
pub(crate) fn for_new_thread(maker: &ThreadSignals, own_stack: bool) -> ThreadSignals {
    let altstack = if own_stack { AltStack::default() } else { maker.altstack.clone() };
    ThreadSignals { mask: maker.mask, altstack, .. }
}

/// Exec's reset: the process's handlers are reset, except the ignored ones;
/// the thread's mask from before a wait, and its alternate stack, go with
/// the old program.
pub(crate) fn reset_for_exec(p: &mut ProcessSignals, t: &mut ThreadSignals) {
    p.actions = after_exec(&p.actions);
    t.saved_mask = None;
    t.altstack = AltStack::default();
}

const fn bit(sig: u32) -> u64 {
    1 << (sig - 1)
}

impl Thread {
    /// Thread and process signals, including masked ones for rt_sigtimedwait.
    fn pending(&self) -> u64 {
        self.signals.pending | self.process.get().signals.pending
    }

    pub(crate) fn deliverable_signals(&self) -> u64 {
        self.pending() & !self.signals.mask
    }

    /// Take `sig`: the thread's own if it is pending there, else its
    /// process's. Returns the si_code and sender for its siginfo: SI_TKILL
    /// for a signal a program sent to the thread alone (glibc's
    /// pthread_cancel checks it).
    fn take(&mut self, sig: u32) -> (u32, Sender) {
        if self.signals.pending & bit(sig) != 0 {
            self.signals.pending &= !bit(sig);
            let from = self.process.get().signals.thread_from[sig as usize - 1];
            let code = if from == 0 { SI_USER } else { SI_TKILL as u32 };
            (code, from)
        } else {
            self.process.get().signals.pending &= !bit(sig);
            (SI_USER, 0)
        }
    }

    /// The mask that a handler's return brings back (Linux's
    /// sigmask_to_save): the one from before a wait's mask
    /// (rt_sigsuspend's), which is cleared, or else the thread's own.
    fn take_mask_to_save(&mut self) -> u64 {
        self.signals.saved_mask.take().unwrap_or(self.signals.mask)
    }
}

// ## Sending: `kill`, `tkill`, a child's exit, a broken pipe

/// kill: a signal for a process (pid > 0), the caller's group (0), or group
/// -pid; every process (-1) is logged as missing. Signal 0 only checks that
/// the target exists (a zombie still counts, as a process); a signal past
/// 64 is EINVAL once a target is found (Linux's checks the signal first).
pub fn kill(pid: u64, sig: u64) -> Result<u64> {
    match pid as i32 {
        pid @ 1.. => {
            find(pid as u32).ok_or(ESRCH)?;
            signal_to(pid as u32, sig, None)
        }
        -1 => Err(missing!(ESRCH, "kill(-1)")),
        0 => kill_group(process().pgid, sig),
        pid => kill_group(pid.unsigned_abs(), sig),
    }
}

/// Send a signal to each live process in `group`, for kill and for a
/// terminal's ^C (group 1 too, which kill would name as -1, meaning every
/// process).
pub fn kill_group(group: u32, sig: u64) -> Result<u64> {
    let live = processes().filter(|p| matches!(p.state, State::Live { .. }) && p.pgid == group);
    // Their pids first: `signal_to` takes `TASKS` again, so no iterator
    // over it is held across.
    let pids: Vec<u32> = live.map(|p| p.pid).collect();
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
    let t = TASKS.get().threads.iter().find(|t| t.tid == tid as u32 && t.is_live());
    signal_to(t.ok_or(ESRCH)?.pid(), sig, Some(tid as u32))
}

/// Send `sig` to process `pid`, or only to its thread `tid`, from `from`
/// (`thread`; a signal to the process keeps no sender).
/// It is dropped if unblocked and ignored (explicitly or by default), or,
/// for pid 1, if unblocked, left at its default, and fatal by default
/// (`is_killed_by_default`).
pub(crate) fn send(pid: u32, sig: u32, thread: Option<(u32, Sender)>) {
    let tasks = TASKS.get();
    let list = &mut tasks.threads;
    let to = |t: &Thread| thread.is_none_or(|(tid, _)| t.tid == tid);
    let live = |t: &Thread| t.is_live() && t.pid() == pid && to(t);
    let Some(first) = list.iter().position(live) else { return };
    // rt_sigaction leaves SIGKILL's action the default. An ignored signal
    // is dropped, but a blocked one waits, because its handler may change
    // before it is unblocked (sigtimedwait takes blocked signals this way).
    let handler = list[first].process.get().signals.action(sig).handler;
    let blocked = list[first].signals.mask & bit(sig) != 0;
    if !blocked && (handler == SIG_IGN || (handler == SIG_DFL && !is_killed_by_default(pid, sig))) {
        return;
    }
    match thread {
        Some((_, from)) => {
            list[first].signals.pending |= bit(sig);
            list[first].process.get().signals.thread_from[sig as usize - 1] = from;
        }
        None => list[first].process.get().signals.pending |= bit(sig),
    }
    // Prefer the running thread. Otherwise queue every candidate so that
    // if the first restores a blocking ppoll mask, another can take it.
    let accepts = |t: &Thread| live(t) && t.signals.mask & bit(sig) == 0;
    let me = &list[tasks.current];
    if !me.is_ready() || !accepts(me) {
        for i in 0..list.len() {
            if accepts(&tasks.threads[i]) {
                tasks.enqueue(i);
            }
        }
    }
    wake(Key::Process(pid));
}

/// Send SIGCHLD to `parent`, if it handles it (by default it is ignored).
/// Returns whether the child is to be reaped now, as Linux does when the
/// parent ignores SIGCHLD (SIG_IGN) or set SA_NOCLDWAIT, because no wait4
/// will reap it.
pub(crate) fn notify_parent_of_exit(parent: u32, child: ChildExit) -> bool {
    let p = find(parent).unwrap();
    p.signals.child_exit = child;
    let action = *p.signals.action(SIGCHLD);
    send(parent, SIGCHLD, None);
    action.handler == SIG_IGN || action.flags & SA_NOCLDWAIT as u64 != 0
}

/// A write's result: EPIPE (no reader left) also sends SIGPIPE to the
/// writing thread, as Linux does, which by default ends it (`... | head`).
pub fn sigpipe(ret: Result<u64>) -> Result<u64> {
    if ret == Err(EPIPE) {
        send(process().pid, SIGPIPE, Some((current().tid, 0)));
    }
    ret
}

/// Signal 0 sends nothing (kill and tkill have checked the target is
/// there); one past _NSIG is EINVAL.
fn signal_to(pid: u32, sig: u64, tid: Option<u32>) -> Result<u64> {
    if sig > _NSIG as u64 {
        return Err(EINVAL);
    }
    if sig != 0 {
        let me = process();
        let thread = tid.map(|tid| (tid, sender(me.pid, me.cred.ruid)));
        send(pid, sig as u32, thread);
    }
    Ok(0)
}

/// Whether a signal's default action ends process `pid`. It doesn't for
/// the signals whose default ignores them, nor for those whose default
/// stops the process (nothing here stops a process, so that is logged),
/// nor for pid 1, which Linux spares as a namespace's init.
fn is_killed_by_default(pid: u32, sig: u32) -> bool {
    if pid == 1 || matches!(sig, SIGCHLD | SIGCONT | SIGURG | SIGWINCH) {
        return false;
    }
    if matches!(sig, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU) {
        missing!("signal {sig}'s stop (ignored)");
        return false;
    }
    true
}

// ## Running a handler: its frame on the program's stack, and the return

/// A thread's stack for handlers (sigaltstack's stack_t, a word per field,
/// as the program wrote them). There is none at first (SS_DISABLE).
#[derive(Clone, Default)]
#[repr(C)]
pub(crate) struct AltStack {
    sp: u64 = 0,
    flags: u64 = SS_DISABLE as u64,
    size: u64 = 0,
}

impl AltStack {
    /// Whether `sp` is on it, as Linux's on_sig_stack.
    fn contains(&self, sp: u64) -> bool {
        sp.wrapping_sub(self.sp) < self.size
    }
}

/// Linux's x86-64 ucontext, in words: flags, link, the stack_t, the
/// sigcontext (32 words: the registers, then cs and ss, err, trapno,
/// oldmask, cr2, fpstate, reserved), the mask.
const UC_STACK: usize = 2;
const UC_MCONTEXT: usize = 5;
/// The sigcontext's registers before cs and ss (`Regs::sigcontext`'s).
const MC_REGS: usize = 18;
const MC_SEGMENTS: usize = UC_MCONTEXT + MC_REGS;
const MC_ERR: usize = MC_SEGMENTS + 1;
const MC_FPSTATE: usize = UC_MCONTEXT + 23;
const UC_SIGMASK: usize = UC_MCONTEXT + 32;
const UCONTEXT_WORDS: usize = UC_SIGMASK + 1;
const UCONTEXT_SIZE: u64 = UCONTEXT_WORDS as u64 * 8;
/// The handler's return address (the restorer), as a call would push it.
const RETURN_ADDRESS: u64 = 8;
const SIGINFO_SIZE: u64 = size_of::<siginfo_t>() as u64;
/// The signal frame: the return address, the ucontext, a siginfo.
const SIGFRAME_SIZE: u64 = RETURN_ADDRESS + UCONTEXT_SIZE + SIGINFO_SIZE;
/// Above the frame, 64-byte aligned, goes the FPU state (the fpstate the
/// sigcontext points to): xsave's area, with Linux's software bytes in its
/// legacy part saying it is one (struct _fpx_sw_bytes: magic1, the size
/// with magic2, the register sets, the area's size), and magic2 after it.
const FPSTATE_SIZE: usize = XSAVE_SIZE + 4;
/// The most stack a signal's delivery takes (`deliver`; on the alternate
/// stack it skips no red zone): the FPU state, aligned down to 64, then the
/// frame, aligned down to 16, and 8 bytes below that. It is exec's
/// AT_MINSIGSTKSZ, which glibc's sysconf(_SC_MINSIGSTKSZ) reports.
pub const MAX_FRAME_SIZE: u64 =
    FPSTATE_SIZE as u64 + (FPSTATE_ALIGN - 1) + SIGFRAME_SIZE + (STACK_ALIGN - 1) + RETURN_ADDRESS;
/// xsave's area must be 64-byte aligned.
const FPSTATE_ALIGN: u64 = 64;
/// The x86-64 ABI's stack alignment at a call; the handler is entered as
/// if called, so its return address sits just below an aligned address.
const STACK_ALIGN: u64 = 16;
/// The bytes below a function's stack pointer it may use without moving
/// it (the x86-64 ABI's red zone), which a signal frame must skip.
const RED_ZONE: u64 = 128;
const SW_BYTES: usize = 464;
const FP_XSTATE_MAGIC1: u32 = 0x4650_5853;
const FP_XSTATE_MAGIC2: u32 = 0x4650_5845;

/// Back from a handler: restore the program's registers, mask, and FPU
/// state as the frame holds them (a handler may change them; no fpstate
/// means the initial state). An area that xrstor would fault on ends the
/// process with SIGSEGV, as on Linux.
pub fn rt_sigreturn(regs: &mut Regs) -> u64 {
    let uc = regs.rsp; // the handler returned, so sp is at uc
    let Some(ucontext) = uaccess::read_struct::<[u64; UCONTEXT_WORDS]>(uc).ok() else {
        end_process(SIGSEGV); // as for a frame that can't be written
        return 0;
    };
    regs.set_sigcontext(ucontext[UC_MCONTEXT..][..MC_REGS].try_into().unwrap());
    current().signals.mask = ucontext[UC_SIGMASK] & !UNBLOCKABLE;
    let restored = match ucontext[MC_FPSTATE] {
        0 => current().context.set_area(None),
        fp => uaccess::read_struct(fp).is_ok_and(|area| current().context.set_area(Some(area))),
    };
    if !restored {
        end_process(SIGSEGV);
        return 0;
    }
    current().context.restore_fpu_and_bases();
    regs.rax // the syscall's result becomes rax, so return the restored one
}

pub fn sigaltstack(new: u64, old: u64) -> Result<u64> {
    // The new is read before the old is written: they may be one buffer.
    let next = if new != 0 { Some(uaccess::read_struct(new)?) } else { None };
    uaccess::write_unless_null(old, &current().signals.altstack)?;
    if let Some(next) = next {
        current().signals.altstack = next;
    }
    Ok(0)
}

/// On the way back to the program: if a signal waits that it doesn't
/// block, run its handler. The frame, with the FPU state, goes on the
/// program's stack, below its red zone, as Linux lays it out.
pub fn deliver(regs: &mut Regs) {
    // A loop, because when a thread is killed (`act_on` looks again) the
    // next one runs, and its own signal is looked at here, not in a nested
    // call inside `kill_current`, which could run the stack out
    // (killmany.rs). After a signal that does nothing, the same thread's
    // next signal is looked at (sigunblock.rs).
    loop {
        let t = current();
        // `after_syscall` resets a finished syscall's waits; a thread just
        // switched to, about to try its syscall again, needs them reset too.
        t.reset_waits();
        let ready = t.deliverable_signals();
        // A thread just switched to, at a syscall that waits, runs the
        // syscall again first, as Linux checks again before it gives EINTR
        // (a child's exit both ends wait4 and sends SIGCHLD). If it blocks
        // again, it gets the signal then (a syscall whose deadline passed,
        // such as a sleep, returns 0 first).
        if ready == 0 || t.is_retrying() {
            return;
        }
        let sig = ready.trailing_zeros() + 1;
        let (code, from) = t.take(sig);
        if act_on(regs, sig, code, from) == SignalOutcome::HandlerEntered {
            return;
        }
    }
}

/// A fault in the program: its handler runs if it has one and the thread
/// doesn't block the signal; otherwise the process ends, killed by the
/// signal (Linux forces the default action this way).
pub fn fault(sig: u32, code: u32, addr: u64, regs: &mut Regs) {
    let handler = process().signals.action(sig).handler;
    let dies = handler == SIG_DFL || handler == SIG_IGN || current().signals.mask & bit(sig) != 0;
    // This kills pid 1 too; a handler whose frame can't be written also
    // kills.
    let acted = if dies { kill_current(regs, sig) } else { act_on(regs, sig, code, addr) };
    if acted == SignalOutcome::Continue {
        deliver(regs); // the next thread's signal, or the same thread's next
    }
}

/// Act on `sig` for the current thread: run its handler, or end the
/// process if that is the default. `code` and `addr` are the si_code and
/// third word of its siginfo: a fault's si_addr, or a sent signal's sender
/// (si_pid and si_uid, `Sender`) with `take`'s SI_USER or SI_TKILL.
fn act_on(regs: &mut Regs, sig: u32, code: u32, addr: u64) -> SignalOutcome {
    let p = process();
    let Action { handler, flags, restorer, mask } = *p.signals.action(sig);
    if handler == SIG_DFL && is_killed_by_default(p.pid, sig) {
        return kill_current(regs, sig);
    }
    let t = current();
    if handler == SIG_DFL || handler == SIG_IGN {
        // SIG_DFL (for a signal that does nothing) or SIG_IGN: the next
        // signal is looked at, under the same mask, as Linux's get_signal
        // goes on. With none left, a wait's mask is dropped, and a futex wait
        // runs again (`futex`).
        if t.deliverable_signals() == 0 {
            restore_mask();
        }
        return SignalOutcome::Continue;
    }
    // A syscall waiting to run again ends with EINTR, unless the handler
    // asks for restarts (SA_RESTART) and the syscall restarts. Because it
    // ends here, not in `after_syscall`, its time is charged here.
    if let Interrupted::Eintr = end_for_signal(t, flags & SA_RESTART as u64 != 0) {
        regs.end_rewound_syscall(Err(EINTR));
        time::advance_clock();
    }
    let old_mask = t.take_mask_to_save();
    t.context.save_fpu();
    // The frame goes on the alternate stack if the handler asks
    // (SA_ONSTACK) and there is one (Go's handlers insist), unless the
    // thread is already on it.
    let alt = &t.signals.altstack;
    let use_alt = flags & SA_ONSTACK as u64 != 0 && alt.flags & SS_DISABLE as u64 == 0;
    let top = if use_alt && !alt.contains(regs.rsp) {
        // Its end may be past the address space's end (sigaltstack takes
        // it), and then the frame can't be written below it.
        alt.sp.wrapping_add(alt.size)
    } else {
        regs.rsp.wrapping_sub(RED_ZONE)
    };
    let fp = top.wrapping_sub(FPSTATE_SIZE as u64) & !(FPSTATE_ALIGN - 1);
    let uc = fp.wrapping_sub(SIGFRAME_SIZE) & !(STACK_ALIGN - 1);
    let sp = uc.wrapping_sub(RETURN_ADDRESS);
    let info = uc.wrapping_add(UCONTEXT_SIZE);
    let mut words = [0u64; SIGFRAME_SIZE as usize / 8];
    words[0] = restorer;
    let (ucontext, info_words) = words[1..].split_at_mut(UCONTEXT_WORDS);
    ucontext[UC_STACK..][..3].copy_from_slice(&[alt.sp, alt.flags, alt.size]);
    ucontext[UC_MCONTEXT..][..MC_REGS].copy_from_slice(&regs.sigcontext());
    // cs, gs, fs, ss, 16 bits each from the low end (gs and fs 0).
    ucontext[MC_SEGMENTS] = (crate::arch::USER_DS << 48) | crate::arch::USER_CS;
    // A fault's error code, trap number (its vector), and a page fault's
    // address, as on Linux (zeros for a sent signal, as a syscall's are).
    let cr2 = if regs.vector == crate::PAGE_FAULT { addr } else { 0 };
    ucontext[MC_ERR..][..4].copy_from_slice(&[regs.error, regs.vector, old_mask, cr2]);
    ucontext[MC_FPSTATE] = fp;
    ucontext[UC_SIGMASK] = old_mask;
    let area = fpstate(&t.context);
    info_words[..4].copy_from_slice(&siginfo(sig, code, addr));
    // If the frame can't go on the stack (overflowed, or never set up),
    // the process is killed by SIGSEGV, as Linux's force_sigsegv does.
    let written =
        uaccess::write_struct(sp, &words).is_ok() && uaccess::write_struct(fp, &area).is_ok();
    if !written {
        return kill_current(regs, SIGSEGV);
    }
    // The handler starts with a fresh FPU, every exception masked, as on
    // Linux (the program's state is in the frame). Otherwise an exception
    // the program unmasked would trap again in the handler's own float code.
    let t = current();
    t.context.set_area(None);
    t.context.restore_fpu_and_bases();
    regs.enter_handler(handler, sp, [sig as u64, info, uc]);
    t.signals.mask |= bit(sig) | (mask & !UNBLOCKABLE);
    SignalOutcome::HandlerEntered
}

/// What `act_on` did with a signal.
#[derive(PartialEq)]
enum SignalOutcome {
    /// Its handler runs next.
    HandlerEntered,
    /// The caller looks again: the thread was killed (the next one runs,
    /// and the caller delivers its signal), or the signal does nothing.
    Continue,
}

/// The first four words of `sig`'s siginfo, for a handler's frame and for
/// rt_sigtimedwait. SIGCHLD's describes the child's end (`child_info`);
/// any other's holds si_signo and si_errno, si_code, then a fault's
/// si_addr or the sender.
fn siginfo(sig: u32, code: u32, addr: u64) -> [u64; 4] {
    match sig {
        SIGCHLD => child_info(process().signals.child_exit),
        _ => [sig as u64, code as u64, addr, 0],
    }
}

/// Killed by `sig`: the process ends, and the next thread runs. Its own
/// signal, if any, is for the caller to deliver (`deliver`'s loop), which
/// looks again.
fn kill_current(regs: &mut Regs, sig: u32) -> SignalOutcome {
    end_process(sig);
    reschedule(regs);
    SignalOutcome::Continue
}

fn fpstate(arch: &Context) -> [u8; FPSTATE_SIZE] {
    let mut area = [0; FPSTATE_SIZE];
    area[..XSAVE_SIZE].copy_from_slice(arch.area());
    let sw = &mut area[SW_BYTES..XSTATE_BV];
    sw.fill(0); // xsave leaves these bytes; the program may have written them
    sw[..4].copy_from_slice(&FP_XSTATE_MAGIC1.to_le_bytes());
    sw[4..8].copy_from_slice(&(FPSTATE_SIZE as u32).to_le_bytes());
    sw[8..16].copy_from_slice(&XCR0.to_le_bytes());
    sw[16..20].copy_from_slice(&(XSAVE_SIZE as u32).to_le_bytes());
    area[XSAVE_SIZE..].copy_from_slice(&FP_XSTATE_MAGIC2.to_le_bytes());
    area
}
