//! Processes, scheduled cooperatively: one runs until a syscall blocks or
//! it exits. A blocking syscall doesn't wait in the kernel: it rewinds to
//! its syscall instruction, and the process retries it when it next runs,
//! so one kernel stack serves all. The running process's address space and
//! files live in mm and file; the others keep theirs in their slots.

use crate::arch::{Cpu, TrapFrame};
use crate::{Global, Result, exec, file, log, mm, sys_exit, user_bytes, user_bytes_mut, user_cstr};
use alloc::vec::Vec;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

struct Process {
    pid: u32,
    ppid: u32,
    /// Its wait status, once it has exited.
    zombie: Option<u32>,
    /// Blocked when the event count was this; worth retrying once it moved.
    blocked: Option<u64>,
    /// A vfork parent waits until this child execs or exits.
    vfork_child: Option<u32>,
    frame: TrapFrame,
    cpu: Cpu,
    space: mm::Space,
    files: file::Files,
}

struct Procs {
    list: Vec<Process>,
    current: usize,
    next_pid: u32,
    events: u64,
}

static PROCS: Global<Procs> = Global::new(Procs {
    list: Vec::new(),
    current: 0,
    next_pid: 2,
    events: 0,
});

/// The first process, pid 1, is the one running at boot.
pub fn init() {
    PROCS.get().list.push(Process {
        pid: 1,
        ppid: 0,
        zombie: None,
        blocked: None,
        vfork_child: None,
        frame: TrapFrame::default(),
        cpu: Cpu::default(),
        space: mm::Space::EMPTY,
        files: file::Files::EMPTY,
    });
}

fn cur() -> &'static mut Process {
    let procs = PROCS.get();
    &mut procs.list[procs.current]
}

/// Something happened that may unblock a process: a pipe was written or
/// closed, a process exited.
pub fn event() {
    PROCS.get().events += 1;
}

pub fn getpid() -> Result<u64> {
    Ok(cur().pid as u64)
}

pub fn getppid() -> Result<u64> {
    Ok(cur().ppid as u64)
}

fn runnable(p: &Process, events: u64) -> bool {
    p.zombie.is_none() && p.vfork_child.is_none() && p.blocked.is_none_or(|b| b < events)
}

/// The current process's syscall must wait; it runs again later.
pub fn block(frame: &mut TrapFrame) {
    frame.restart_syscall();
    cur().blocked = Some(PROCS.get().events);
}

/// After a syscall: if the current process can't go on, switch to the next
/// one that can (in pid order, round robin).
pub fn reschedule(frame: &mut TrapFrame) {
    let procs = PROCS.get();
    let (n, cur, events) = (procs.list.len(), procs.current, procs.events);
    if runnable(&procs.list[cur], events) {
        return;
    }
    let next = (1..=n)
        .map(|i| (cur + i) % n)
        .find(|&i| runnable(&procs.list[i], events))
        .expect("deadlock: every process is blocked");
    let p = &mut procs.list[cur];
    if p.zombie.is_none() {
        p.frame = frame.clone();
        p.cpu.save();
        mm::swap(&mut p.space);
        file::swap(&mut p.files);
    }
    let p = &mut procs.list[next];
    mm::swap(&mut p.space);
    file::swap(&mut p.files);
    p.cpu.restore();
    *frame = p.frame.clone();
    p.blocked = None;
    procs.current = next;
}

/// fork, vfork, and clone without CLONE_VM (threads aren't supported). The
/// child gets a copy of the memory and shares the open files.
pub fn clone(
    frame: &TrapFrame,
    flags: u64,
    stack: u64,
    ptid: u64,
    ctid: u64,
    tls: u64,
) -> Result<u64> {
    let flags = flags as u32;
    if flags & CLONE_VM != 0 && flags & CLONE_VFORK == 0 {
        log!("threads are not supported yet");
        return Err(ENOSYS);
    }
    let procs = PROCS.get();
    let pid = procs.next_pid;
    procs.next_pid += 1;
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
    let space = mm::fork();
    if flags & CLONE_CHILD_SETTID != 0 {
        mm::poke(&space, ctid, &pid.to_le_bytes());
    }
    if flags & CLONE_PARENT_SETTID != 0 {
        user_bytes_mut(ptid, 4).copy_from_slice(&pid.to_le_bytes());
    }
    let ppid = cur().pid;
    if flags & CLONE_VFORK != 0 {
        // Memory is copied, not shared, but the parent still waits.
        cur().vfork_child = Some(pid);
    }
    procs.list.push(Process {
        pid,
        ppid,
        zombie: None,
        blocked: None,
        vfork_child: None,
        frame: child,
        cpu,
        space,
        files: file::fork(),
    });
    Ok(pid as u64)
}

/// The vfork parent of the current process may go on.
fn release_vfork_parent() {
    let pid = cur().pid;
    for p in &mut PROCS.get().list {
        if p.vfork_child == Some(pid) {
            p.vfork_child = None;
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
    file::close_on_exec();
    Cpu::default().restore();
    *frame = TrapFrame::new(entry, sp);
    release_vfork_parent();
    Ok(0)
}

/// exit and exit_group: there is one thread per process. When pid 1 exits,
/// the VM does, as a container does with its main process.
pub fn exit(code: u64) -> Result<u64> {
    if cur().pid == 1 {
        sys_exit(code);
    }
    mm::exit();
    file::exit();
    let p = cur();
    p.zombie = Some((code as u32 & 0xff) << 8);
    let pid = p.pid;
    release_vfork_parent();
    for child in PROCS.get().list.iter_mut().filter(|c| c.ppid == pid) {
        child.ppid = 1;
    }
    event();
    Ok(0)
}

pub fn wait4(pid: u64, status: u64, options: u64) -> Result<u64> {
    let procs = PROCS.get();
    let me = procs.list[procs.current].pid;
    let wanted = |p: &Process| p.ppid == me && (pid as i32 <= 0 || p.pid == pid as u32);
    let Some(i) = procs
        .list
        .iter()
        .position(|p| wanted(p) && p.zombie.is_some())
    else {
        return match procs.list.iter().any(wanted) {
            false => Err(ECHILD),
            true if options as u32 & WNOHANG != 0 => Ok(0),
            true => Err(crate::BLOCK),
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
