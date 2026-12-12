//! Waiting for files to be ready: poll, select, epoll, and eventfd. Readiness is
//! level-triggered except for epoll's EPOLLET entries, which report what
//! became ready since their last look, or all that is ready if an event
//! (a write, data arriving) came since: as Linux, where each new event is
//! an edge, even on a file already ready (mio's waker, an eventfd it never
//! reads, counts on it). Events are counted for all files, so a report may
//! come without one for this file, which edge-triggered users allow.

use crate::fd;
use crate::file::{self, FileRef, OpenFile};
use crate::fs::{self, Kind};
use crate::{BLOCK, Result, proc, time, user_bytes, user_bytes_mut};
use alloc::collections::BTreeMap;
use alloc::rc::{Rc, Weak};
use alloc::vec;
use core::cell::RefCell;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// What `f` is ready for, as POLL* bits (the same values as EPOLL*).
fn ready(f: &OpenFile) -> u32 {
    let (read, write) = match &f.node.borrow().kind {
        Kind::Pipe(stream) => stream.ready(),
        Kind::EventFd(count, _) => (*count > 0, true),
        Kind::Inet(s) => crate::net::ready(s),
        _ => (true, true),
    };
    let can = |not: u32, ready: bool| (f.flags & O_ACCMODE != not && ready) as u32;
    (can(O_WRONLY, read) * POLLIN) | (can(O_RDONLY, write) * POLLOUT)
}

/// A timeout in ms, negative for none, in ns.
fn from_ms(ms: u64) -> Option<u64> {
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

pub fn ppoll(fds: u64, count: u64, timeout: u64) -> Result<u64> {
    poll_for(fds, count, (timeout != 0).then(|| time::timespec(timeout)))
}

/// x86-64's poll: the timeout in ms, negative for none.
pub fn poll(fds: u64, count: u64, ms: u64) -> Result<u64> {
    poll_for(fds, count, from_ms(ms))
}

/// Wait for any of `count` struct pollfds, at most `timeout` ns (if any).
fn poll_for(fds: u64, count: u64, timeout: Option<u64>) -> Result<u64> {
    let mut found = 0;
    // struct pollfd: fd (i32), events (i16), revents (i16).
    for p in user_bytes_mut(fds, count as usize * 8).chunks_mut(8) {
        let fd = i32::from_le_bytes(p[..4].try_into().unwrap());
        let events = u16::from_le_bytes(p[4..6].try_into().unwrap()) as u32;
        let revents = match fd {
            ..0 => 0,
            _ => match fd::file(fd as u64) {
                Ok(f) => events & ready(&f.borrow()),
                Err(_) => POLLNVAL,
            },
        };
        p[6..].copy_from_slice(&(revents as u16).to_le_bytes());
        found += (revents != 0) as u64;
    }
    found_or_wait(found, timeout)
}

/// select and pselect6: three fd sets (bitmaps of `n` bits: to read, to
/// write, exceptional conditions, which never come) are what to wait for,
/// and come back holding what is ready. Waits up to `timeout` ns, if any.
pub fn select(n: u64, sets: [u64; 3], timeout: Option<u64>) -> Result<u64> {
    let len = (n as usize).div_ceil(64) * 8;
    let get = |addr: u64| match addr {
        0 => vec![0; len],
        _ => user_bytes(addr, len).to_vec(),
    };
    let want = sets.map(get);
    let mut got = [vec![0u8; len], vec![0; len], vec![0; len]];
    let mut found = 0;
    for fd in 0..n as usize {
        let (byte, bit) = (fd / 8, 1 << (fd % 8));
        if want.iter().all(|s| s[byte] & bit == 0) {
            continue;
        }
        let ready = ready(&fd::file(fd as u64)?.borrow());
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
            user_bytes_mut(addr, len).copy_from_slice(&set);
        }
    }
    Ok(found)
}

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
    match &fd::file(epfd)?.borrow().node.borrow().kind {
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
    let file: FileRef = fd::file(fd)?;
    let fd = fd as i32;
    // struct epoll_event, packed on x86-64: events (u32), data (u64).
    let read = || {
        let e = user_bytes(event, 12);
        let events = u32::from_le_bytes(e[..4].try_into().unwrap());
        (events, u64::from_le_bytes(e[4..].try_into().unwrap()))
    };
    match op as u32 {
        EPOLL_CTL_ADD if map.contains_key(&fd) => return Err(EEXIST),
        EPOLL_CTL_ADD | EPOLL_CTL_MOD => {
            if op as u32 == EPOLL_CTL_MOD && !map.contains_key(&fd) {
                return Err(ENOENT);
            }
            let (events, data) = read();
            let file = Rc::downgrade(&file);
            map.insert(
                fd,
                Interest {
                    file,
                    events,
                    data,
                    reported: 0,
                    seen: 0,
                },
            );
        }
        EPOLL_CTL_DEL => {
            map.remove(&fd).ok_or(ENOENT)?;
        }
        _ => return Err(EINVAL),
    }
    Ok(0)
}

pub fn epoll_pwait(epfd: u64, events: u64, max: u64, timeout: u64) -> Result<u64> {
    let map = interests(epfd)?;
    let mut map = map.borrow_mut();
    let out = user_bytes_mut(events, max as usize * 12);
    let mut n = 0;
    for interest in map.values_mut() {
        if n == max as usize {
            break;
        }
        let Some(f) = interest.file.upgrade() else {
            continue; // closed
        };
        let now = ready(&f.borrow()) & (interest.events | EPOLLERR | EPOLLHUP);
        let fresh = proc::events() != interest.seen;
        let report = match interest.events & EPOLLET {
            0 => now,
            _ if fresh => now,
            _ => now & !interest.reported,
        };
        (interest.reported, interest.seen) = (now, proc::events());
        if report != 0 {
            out[n * 12..][..4].copy_from_slice(&report.to_le_bytes());
            out[n * 12 + 4..][..8].copy_from_slice(&interest.data.to_le_bytes());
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
    let node = fs::new_node(
        S_IFREG | 0o600,
        Kind::EventFd(initval, flags & EFD_SEMAPHORE != 0),
    );
    let open = file::open_file(node, O_RDWR | flags & O_NONBLOCK);
    fd::install(open, 0, flags & EFD_CLOEXEC != 0)
}
