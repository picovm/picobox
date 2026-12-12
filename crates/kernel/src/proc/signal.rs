//! Signals: their actions and masks, sending them (kill, a child's exit,
//! a fault), and running a handler on the program's stack, or ending the
//! process.

use super::*;
use crate::user;
use kernook_abi::{XCR0, XSAVE_SIZE};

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
pub(super) fn after_exec(actions: &SigActions) -> SigActions {
    let reset = |a: Action| if a.handler == SIG_IGN { a } else { Action::default() };
    SigActions(actions.0.map(reset))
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
    let new = (new != 0).then(|| user::read_struct::<Action>(new)).transpose()?;
    if let Some(new) = &new
        && new.flags & (SA_NODEFER | SA_RESETHAND) as u64 != 0
    {
        crate::vmm::missing(format_args!("SA_NODEFER and SA_RESETHAND (ignored)"));
    }
    let action = process().actions.get_mut(sig);
    user::write_unless_null(old, action)?;
    if let Some(new) = new {
        *action = new;
    }
    Ok(0)
}

pub fn rt_sigprocmask(how: u64, set: u64, old: u64) -> Result<u64> {
    let t = cur();
    let mask = t.sigmask;
    if set != 0 {
        let set = user::read_struct::<u64>(set)?;
        t.sigmask = match how as u32 {
            SIG_BLOCK => mask | set,
            SIG_UNBLOCK => mask & !set,
            SIG_SETMASK => set,
            _ => return Err(EINVAL),
        } & !UNBLOCKABLE;
    }
    user::write_unless_null(old, &mask)?;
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

impl Thread {
    /// The mask a handler's return brings back (Linux's sigmask_to_save):
    /// the one before a wait's (rt_sigsuspend's), which goes, or the
    /// thread's own.
    fn saved_mask(&mut self) -> u64 {
        self.suspend_mask.take().unwrap_or(self.sigmask)
    }
}

/// A wait that passes a sigmask (ppoll, pselect6, epoll_pwait; `set` 0
/// for none): if it would block, it waits as rt_sigsuspend with that mask,
/// so a signal the mask lets in ends it with EINTR and the old mask is
/// back after the handler.
pub fn with_sigmask(set: u64, ret: Result<u64>) -> Result<u64> {
    if set == 0 || ret != Err(BLOCK) {
        return ret;
    }
    rt_sigsuspend(Some(user::read_struct::<u64>(set)?))
}

/// Linux's x86-64 ucontext, in words: flags, link, the stack_t, the
/// sigcontext (32 words: the registers, then cs and ss, err, trapno,
/// oldmask, cr2, fpstate, reserved), the mask.
const UC_STACK: usize = 2;
const UC_MCONTEXT: usize = 5;
const MC_SEGMENTS: usize = UC_MCONTEXT + 18;
const MC_OLDMASK: usize = UC_MCONTEXT + 21;
const MC_FPSTATE: usize = UC_MCONTEXT + 23;
const UC_SIGMASK: usize = UC_MCONTEXT + 32;
const UCONTEXT: u64 = (UC_SIGMASK as u64 + 1) * 8;
/// The signal frame: the return address, the ucontext, a siginfo.
const FRAME: u64 = 8 + UCONTEXT + 128;
/// Above it, 64-byte aligned, the FPU state (the fpstate the sigcontext
/// points to): xsave's area, Linux's software bytes in its legacy part
/// saying it is one (struct _fpx_sw_bytes: magic1, the size with magic2,
/// the register sets, the area's size), and magic2 after it.
const FPSTATE: usize = XSAVE_SIZE + 4;
const SW_BYTES: usize = 464;
const XSAVE_HEADER: usize = 512;
const FP_XSTATE_MAGIC1: u32 = 0x4650_5853;
const FP_XSTATE_MAGIC2: u32 = 0x4650_5845;

fn fpstate(fpu: &FpuState) -> [u8; FPSTATE] {
    let mut area = [0; FPSTATE];
    area[..XSAVE_SIZE].copy_from_slice(fpu.area());
    let sw = &mut area[SW_BYTES..XSAVE_HEADER];
    sw.fill(0); // xsave leaves these bytes; the program may have written them
    sw[..4].copy_from_slice(&FP_XSTATE_MAGIC1.to_le_bytes());
    sw[4..8].copy_from_slice(&(FPSTATE as u32).to_le_bytes());
    sw[8..16].copy_from_slice(&XCR0.to_le_bytes());
    sw[16..20].copy_from_slice(&(XSAVE_SIZE as u32).to_le_bytes());
    area[XSAVE_SIZE..].copy_from_slice(&FP_XSTATE_MAGIC2.to_le_bytes());
    area
}

/// On the way back to the program: if a signal waits that it doesn't
/// block, run its handler. The frame, with the FPU state, goes on the
/// program's stack, below its red zone, as Linux lays it out.
pub fn deliver(frame: &mut TrapFrame) {
    let t = cur();
    let ready = t.pending & !t.sigmask;
    // Just switched to, at a syscall that blocked: it runs again first, as
    // Linux checks again before it gives EINTR (a child's exit both ends
    // wait4 and sends SIGCHLD); blocking again, it gets the signal then.
    // Woken from a wait, its syscall returns first, so that the handler's
    // first syscall (Go's rt_sigreturn) doesn't end with its result.
    if ready == 0 || matches!(t.run, Run::Blocked { since: None, .. } | Run::Woken(_)) {
        return;
    }
    let sig = ready.trailing_zeros() + 1;
    t.pending &= !bit(sig);
    // Blocked when sent, now unblocked: spare pid 1 its default end, as
    // `send` does.
    let p = process();
    if p.pid == 1 && p.actions.get(sig).handler == SIG_DFL && fatal(sig) {
        // A wait's mask goes, as in `act_on`.
        t.sigmask = t.saved_mask();
        return;
    }
    act_on(frame, sig, SI_USER, 0);
}

/// Act on `sig` for the current thread: run its handler, or end the
/// process if that is the default. `code` and `addr` are its siginfo's
/// si_code and si_addr (a fault's; a sent signal's are SI_USER and 0).
fn act_on(frame: &mut TrapFrame, sig: u32, code: u32, addr: u64) {
    let t = cur();
    let Action { handler, flags, restorer, mask } = *process().actions.get(sig);
    if handler == SIG_DFL && fatal(sig) {
        return killed(frame, sig);
    }
    if handler == SIG_DFL || handler == SIG_IGN {
        // SIG_DFL (one that does nothing) or SIG_IGN; a wait's mask goes.
        t.sigmask = t.saved_mask();
        return;
    }
    // Blocked in a syscall that would run again: Linux ends it, EINTR,
    // unless the handler asks it restarted (SA_RESTART) and it isn't a wait
    // for a signal, a poll, or a sleep (pause would wait on forever).
    if let Run::Blocked { .. } | Run::Futex { .. } | Run::Sleep { .. } = t.run {
        t.run = Run::Ready;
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
            frame.finish_syscall(Err(EINTR));
        }
    }
    let old_mask = t.saved_mask();
    t.fpu.save();
    // On the alternate stack if the handler asks (SA_ONSTACK) and there is
    // one (Go's handlers insist), unless already on it.
    let alt = &t.sigaltstack;
    let on_alt = (alt.sp..alt.sp + alt.size).contains(&frame.rsp);
    let use_alt = flags & SA_ONSTACK as u64 != 0 && alt.flags & SS_DISABLE as u64 == 0;
    let top = if use_alt && !on_alt {
        alt.sp + alt.size
    } else {
        frame.rsp.wrapping_sub(128) // below the red zone
    };
    let fp = top.wrapping_sub(FPSTATE as u64) & !63;
    let sp = (fp.wrapping_sub(FRAME) & !15).wrapping_sub(8);
    let uc = sp + 8;
    let info = uc + UCONTEXT;
    let mut words = [0u64; FRAME as usize / 8];
    words[0] = restorer;
    let ucontext = &mut words[1..];
    ucontext[UC_STACK..][..3].copy_from_slice(&[alt.sp, alt.flags, alt.size]);
    ucontext[UC_MCONTEXT..][..18].copy_from_slice(&frame.sigcontext());
    // cs, gs, fs, ss, 16 bits each from the low end (gs and fs 0).
    ucontext[MC_SEGMENTS] = crate::arch::USER_DS << 48 | crate::arch::USER_CS;
    ucontext[MC_OLDMASK] = old_mask;
    ucontext[MC_FPSTATE] = fp;
    ucontext[UC_SIGMASK] = old_mask;
    let siginfo = &mut words[1 + UCONTEXT as usize / 8..];
    siginfo[0] = sig as u64; // si_signo, si_errno
    siginfo[1..4].copy_from_slice(&match sig {
        SIGCHLD => child_info(t.child.pid, t.child.status),
        _ => [code as u64, addr, 0], // si_code, si_addr
    });
    // A stack the frame can't go on (overflowed, or never set up): the
    // process is killed by SIGSEGV, as Linux's force_sigsegv does.
    let written = user::write_struct(sp, &words).and(user::write_struct(fp, &fpstate(&t.fpu)));
    if written.is_err() {
        return killed(frame, SIGSEGV);
    }
    frame.enter_handler(handler, sp, [sig as u64, info, uc]);
    t.sigmask |= bit(sig) | mask & !UNBLOCKABLE;
}

/// Killed by `sig`: the process ends, and the next thread runs (and maybe
/// gets a signal of its own).
fn killed(frame: &mut TrapFrame, sig: u32) {
    let _ = end_process(sig);
    reschedule(frame);
    deliver(frame);
}

/// Back from a handler: the program's registers and mask as the frame
/// holds them (a handler may change them), the FPU state too: xsave's area
/// at the sigcontext's fpstate (none: the initial state), whatever its
/// software bytes say; one xrstor would fault on ends the process,
/// SIGSEGV, as on Linux (which takes a misaligned one too).
pub fn rt_sigreturn(frame: &mut TrapFrame) -> Result<u64> {
    let uc = frame.rsp; // the handler returned: sp is at uc
    let Ok(ucontext) = user::read_struct::<[u64; UCONTEXT as usize / 8]>(uc) else {
        return end_process(SIGSEGV); // as for a frame that can't be written
    };
    frame.set_sigcontext(ucontext[UC_MCONTEXT..][..18].try_into().unwrap());
    let t = cur();
    t.sigmask = ucontext[UC_SIGMASK] & !UNBLOCKABLE;
    let restored = match ucontext[MC_FPSTATE] {
        0 => t.fpu.set_area(None),
        fp => user::read_struct(fp).is_ok_and(|area| t.fpu.set_area(Some(area))),
    };
    if !restored {
        return end_process(SIGSEGV);
    }
    t.fpu.restore();
    Ok(frame.rax) // the syscall's result becomes rax: keep the restored one
}

pub fn sigaltstack(new: u64, old: u64) -> Result<u64> {
    let t = cur();
    user::write_unless_null(old, &t.sigaltstack)?;
    if new != 0 {
        t.sigaltstack = user::read_struct(new)?;
    }
    Ok(0)
}

/// A fault in the program: its handler runs if it has one and doesn't
/// block the signal; otherwise the process ends, killed by it (Linux
/// forces the default action so).
pub fn fault(sig: u32, code: u32, addr: u64, frame: &mut TrapFrame) {
    let action = process().actions.get_mut(sig);
    if action.handler == SIG_DFL || action.handler == SIG_IGN || cur().sigmask & bit(sig) != 0 {
        *action = Action::default();
    }
    act_on(frame, sig, code, addr);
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
pub(super) fn send(pid: u32, sig: u32, tid: Option<u32>) -> Option<usize> {
    let tasks = TASKS.get();
    let list = &mut tasks.threads;
    let live = |t: &Thread| t.live() && t.pid() == pid && tid.is_none_or(|tid| t.tid == tid);
    let first = list.iter().position(live)?;
    // rt_sigaction leaves SIGKILL's action the default. An ignored signal
    // is dropped, but a blocked one waits: its handler may change before it
    // is unblocked (sigtimedwait takes it so).
    let handler = list[first].process.get().actions.get(sig).handler;
    let blocked = list[first].sigmask & bit(sig) != 0;
    if !blocked && (handler == SIG_IGN || handler == SIG_DFL && (!fatal(sig) || pid == 1)) {
        return None;
    }
    let open = |t: &Thread| live(t) && t.sigmask & bit(sig) == 0;
    let i = if open(&list[tasks.current]) {
        tasks.current
    } else {
        list.iter().position(open).unwrap_or(first)
    };
    let wakes = open(&list[i]);
    let t = &mut list[i];
    t.pending |= bit(sig);
    // A futex wait or sleep ends for the handler: the syscall gives EINTR
    // or restarts (`act_on`). A blocked thread looks again.
    if wakes && let Run::Futex { .. } | Run::Sleep { .. } = t.run {
        t.run = Run::Blocked { since: None, deadline: t.deadline() };
    }
    notify();
    Some(i)
}

/// A child's end as SIGCHLD's siginfo words after si_signo (and waitid's):
/// si_code, then si_pid and si_uid, si_status: the exit code, or the signal
/// that killed it.
pub(super) fn child_info(pid: u32, status: u32) -> [u64; 3] {
    match status & TERMSIG {
        0 => [CLD_EXITED as u64, pid as u64, status as u64 >> EXIT_SHIFT],
        sig => [CLD_KILLED as u64, pid as u64, sig as u64],
    }
}

/// SIGCHLD for `parent`, if it handles it: by default it is ignored.
pub(super) fn sigchld(parent: u32, child: u32, status: u32) {
    if let Some(i) = send(parent, SIGCHLD, None) {
        TASKS.get().threads[i].child = ChildExit { pid: child, status };
    }
}

/// A write's result: EPIPE (no reader left) also sends SIGPIPE to the
/// writing thread, as Linux does, which by default ends it (`... | head`).
pub fn sigpipe(ret: Result<u64>) -> Result<u64> {
    if ret == Err(EPIPE) {
        send(process().pid, SIGPIPE, Some(cur().tid));
    }
    ret
}

/// rt_sigtimedwait: take a pending signal in `set` and return its number,
/// or wait for one until the timeout (EAGAIN).
pub fn sigtimedwait(set: u64, info: u64, timeout: u64) -> Result<u64> {
    let set = user::read_struct::<u64>(set)? & !UNBLOCKABLE;
    // On any thread of the process: one blocking it may have it (OCaml's
    // waits on a thread of its own, the others blocking it too).
    if let Some(t) = threads_of(process().pid).find(|t| t.pending & set != 0) {
        let sig = (t.pending & set).trailing_zeros() + 1;
        t.pending &= !bit(sig);
        user::write_unless_null(info, &[sig as u64, 0, 0, 0])?; // si_signo; si_code SI_USER
        return Ok(sig as u64);
    }
    wait_until(time::timeout(timeout)?)?;
    Err(EAGAIN)
}

/// kill: a signal for a process (pid > 0), the caller's group (0), or group
/// -pid; every process (-1) is logged as missing. Signal 0 only
/// checks the target is there (a zombie still is, as a process); one past
/// 64 is EINVAL once a target is found (a known difference from Linux).
pub fn kill(pid: u64, sig: u64) -> Result<u64> {
    let pid = pid as i32;
    let pids: Vec<u32> = match pid {
        1.. => processes().filter(|p| p.pid as i32 == pid).map(|p| p.pid).collect(),
        -1 => {
            crate::vmm::missing(format_args!("kill(-1)"));
            Vec::new()
        }
        _ => {
            let group = if pid == 0 { process().pgid } else { pid.unsigned_abs() };
            let live = processes().filter(|p| p.exit.is_none() && p.pgid == group);
            live.map(|p| p.pid).collect()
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
    let t = TASKS.get().threads.iter().find(|t| t.tid == tid as u32 && t.live());
    signal_to(t.ok_or(ESRCH)?.pid(), sig, Some(tid as u32))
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
