//! Signals: their actions and masks, sending them (kill, a child's exit,
//! a fault), and running a handler on the program's stack, or ending the
//! process.

use super::*;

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
    let Action([handler, flags, restorer, mask]) = t.actions.borrow().0[sig as usize - 1];
    if handler == 0 && fatal(sig) {
        // Killed: the process ends, and the next thread runs (and maybe
        // gets a signal of its own).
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
    let alt = u64s(&t.sigaltstack.0);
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
        user_bytes_mut(old, 24).copy_from_slice(&t.sigaltstack.0);
    }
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
/// and would end (as Linux spares a namespace's init); that thread's index.
fn send(pid: u32, sig: u32, tid: Option<u32>) -> Option<usize> {
    let procs = PROCS.get();
    let list = &mut procs.list;
    let live = |t: &Thread| t.pid == pid && !t.exited && tid.is_none_or(|tid| t.tid == tid);
    let first = list.iter().position(live)?;
    // rt_sigaction leaves SIGKILL's action the default.
    let handler = list[first].actions.borrow().0[sig as usize - 1].0[0];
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
    let there = procs.list.iter().any(|t| t.tid == t.pid && t.pid as i32 == pid);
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
    let t = PROCS.get().list.iter().find(|t| t.tid == tid as u32 && !t.exited);
    let pid = t.ok_or(ESRCH)?.pid;
    if sig != 0 {
        send(pid, sig, Some(tid as u32));
    }
    Ok(0)
}
