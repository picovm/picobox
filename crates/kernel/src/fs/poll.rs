//! Waiting for files to be ready: poll, select, epoll, and eventfd. Readiness is
//! level-triggered except for epoll's EPOLLET entries, which report what
//! became ready since their last look, or all that is ready if an event
//! (a write, data arriving) came since: as Linux, where each new event is
//! an edge, even on a file already ready (mio's waker, an eventfd it never
//! reads, counts on it). Events are counted for all files, so a report may
//! come without one for this file, which edge-triggered users allow.

use crate::fd;
use crate::file::{self, OpenFile};
use crate::fs::{self, Kind};
use crate::{BLOCK, Result, proc, time, user};
use alloc::collections::BTreeMap;
use alloc::rc::{Rc, Weak};
use alloc::vec;
use core::cell::RefCell;
use core::mem::offset_of;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// What `f` is ready for, as POLL* bits (the same values as EPOLL*).
fn ready(f: &OpenFile) -> u32 {
    let ((read, write), broken) = match &f.node.borrow().kind {
        Kind::Pipe(stream) => (stream.ready(), stream.broken()),
        Kind::EventFd(count) => ((*count > 0, true), false),
        Kind::Socket(s) => (crate::net::ready(s), false),
        Kind::Pty(end) => (end.ready(), false),
        _ => ((true, true), false),
    };
    let readable = if read && f.flags & O_ACCMODE != O_WRONLY { POLLIN } else { 0 };
    let writable = if write && f.flags & O_ACCMODE != O_RDONLY { POLLOUT } else { 0 };
    let error = if broken && f.flags & O_ACCMODE != O_RDONLY { POLLERR } else { 0 };
    readable | writable | error
}

/// A timeout in ms, negative for none (x86-64's poll), in ns.
pub fn from_ms(ms: u64) -> Option<u64> {
    let ms = ms as i32;
    (ms >= 0).then(|| ms as u64 * 1_000_000)
}

/// `found` things ready, or with none, block until something happens or
/// `timeout` ns pass (none: no limit; 0: don't wait), then look again.
fn found_or_wait(found: u64, timeout: Option<u64>) -> Result<u64> {
    if found == 0 && timeout != Some(0) && !proc::timed_out() {
        proc::set_timeout(timeout.map(|ns| time::deadline(ns, false, CLOCK_MONOTONIC)));
        return Err(BLOCK);
    }
    Ok(found)
}

/// poll and ppoll: wait for any of `count` struct pollfds, at most
/// `timeout` ns (if any).
pub fn poll(fds: u64, count: u64, timeout: Option<u64>) -> Result<u64> {
    let mut found = 0;
    for i in 0..count {
        let at = fds + i * size_of::<pollfd>() as u64;
        let p: pollfd = user::read_struct(at);
        let events = p.events as u16 as u32;
        let revents = match p.fd {
            ..0 => 0,
            fd => fd::get(fd as u64).map_or(POLLNVAL, |f| events & ready(&f.borrow())),
        };
        user::write_struct(at + offset_of!(pollfd, revents) as u64, &(revents as i16))?;
        if revents != 0 {
            found += 1;
        }
    }
    found_or_wait(found, timeout)
}

/// select and pselect6: three fd sets (bitmaps of `n` bits: to read, to
/// write, exceptional conditions, which never come) are what to wait for,
/// and come back holding what is ready. Waits up to `timeout` ns, if any.
pub fn select(n: u64, sets: [u64; 3], timeout: Option<u64>) -> Result<u64> {
    let len = (n as usize).div_ceil(64) * 8;
    let get = |addr: u64| if addr == 0 { vec![0; len] } else { user::bytes(addr, len).to_vec() };
    let want = sets.map(get);
    let mut got = [vec![0u8; len], vec![0; len], vec![0; len]];
    let mut found = 0;
    for fd in 0..n as usize {
        let (byte, bit) = (fd / 8, 1 << (fd % 8));
        if want.iter().all(|s| s[byte] & bit == 0) {
            continue;
        }
        let ready = ready(&fd::get(fd as u64)?.borrow());
        for (i, event) in [POLLIN, POLLOUT, 0].into_iter().enumerate() {
            if want[i][byte] & bit != 0 && ready & event != 0 {
                got[i][byte] |= bit;
                found += 1;
            }
        }
    }
    found_or_wait(found, timeout)?;
    for (addr, set) in sets.into_iter().zip(got) {
        if addr != 0 {
            user::bytes_mut(addr, len).copy_from_slice(&set);
        }
    }
    Ok(found)
}

/// struct epoll_event, packed on x86-64: events (u32), data (u64).
const EVENT_SIZE: usize = size_of::<epoll_event>();

/// An epoll instance: what it watches, by fd.
pub struct Epoll(Rc<RefCell<BTreeMap<i32, Interest>>>);

struct Interest {
    file: Weak<RefCell<OpenFile>>,
    events: u32,
    data: u64,
    /// Ready at the last epoll_wait, and the event count then, for EPOLLET.
    reported: u32,
    seen: u64,
}

pub fn epoll_create1(flags: u64) -> Result<u64> {
    let node = fs::new_node(S_IFREG | 0o600, Kind::Epoll(Epoll(Default::default())));
    let cloexec = flags as u32 & EPOLL_CLOEXEC != 0;
    fd::install(file::open_file(node, O_RDWR), 0, cloexec)
}

fn interests(epfd: u64) -> Result<Rc<RefCell<BTreeMap<i32, Interest>>>> {
    match &fd::get(epfd)?.borrow().node.borrow().kind {
        Kind::Epoll(Epoll(map)) => Ok(map.clone()),
        _ => Err(EINVAL),
    }
}

pub fn epoll_ctl(epfd: u64, op: u64, fd: u64, event: u64) -> Result<u64> {
    let map = interests(epfd)?;
    let mut map = map.borrow_mut();
    // A file closed for good left the set, as on Linux: its fd may be
    // another file's now.
    map.retain(|_, i| i.file.strong_count() > 0);
    let file = Rc::downgrade(&fd::get(fd)?);
    let fd = fd as i32;
    let exists = map.contains_key(&fd);
    match op as u32 {
        EPOLL_CTL_ADD if exists => return Err(EEXIST),
        EPOLL_CTL_MOD | EPOLL_CTL_DEL if !exists => return Err(ENOENT),
        EPOLL_CTL_ADD | EPOLL_CTL_MOD => {
            let epoll_event { events, data } = user::read_struct(event);
            map.insert(fd, Interest { file, events, data, reported: 0, seen: 0 });
        }
        EPOLL_CTL_DEL => drop(map.remove(&fd)),
        _ => return Err(EINVAL),
    }
    Ok(0)
}

pub fn epoll_pwait(epfd: u64, events: u64, max: u64, timeout: u64) -> Result<u64> {
    let map = interests(epfd)?;
    let mut map = map.borrow_mut();
    let out = user::bytes_mut(events, max as usize * EVENT_SIZE);
    let mut n = 0;
    for interest in map.values_mut() {
        if n == max as usize {
            break;
        }
        let Some(f) = interest.file.upgrade() else { continue }; // closed
        let now = ready(&f.borrow()) & (interest.events | EPOLLERR | EPOLLHUP);
        let fresh = proc::event_count() != interest.seen;
        let edge = interest.events & EPOLLET != 0;
        let report = if edge && !fresh { now & !interest.reported } else { now };
        interest.reported = now;
        interest.seen = proc::event_count();
        if report != 0 {
            let e = &mut out[n * EVENT_SIZE..][..EVENT_SIZE];
            e[..4].copy_from_slice(&report.to_le_bytes());
            e[4..].copy_from_slice(&interest.data.to_le_bytes());
            if interest.events & EPOLLONESHOT != 0 {
                interest.events = 0;
            }
            n += 1;
        }
    }
    found_or_wait(n as u64, from_ms(timeout))
}

pub fn eventfd2(initval: u64, flags: u64) -> Result<u64> {
    let flags = flags as u32;
    if flags & EFD_SEMAPHORE != 0 {
        crate::host::missing(format_args!("EFD_SEMAPHORE (a plain counter)"));
    }
    let node = fs::new_node(S_IFREG | 0o600, Kind::EventFd(initval));
    let open = file::open_file(node, O_RDWR | flags & O_NONBLOCK);
    fd::install(open, 0, flags & EFD_CLOEXEC != 0)
}
