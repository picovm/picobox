//! Waiting for files to be ready: poll, select, epoll, eventfd, and inotify
//! (what each file is ready for is `OpenFile::ready`, in file.rs).
//! Readiness is level-triggered except for epoll's EPOLLET entries, which
//! report what became ready since their last look, or all that is ready if
//! an event (a write, data arriving) came since. This is as on Linux, where
//! each new event is an edge, even on a file that is already ready (mio's
//! waker, an eventfd it never reads, counts on it). Each file counts its
//! own events (`OpenFile::events`): a host socket counts the edges the VMM
//! saw (`net::edges`), and the other files count them where they wake
//! their readers.

use crate::fd;
use crate::file::{Backing, OpenFile, OpenFileRef};
use crate::net::{self, Await};
use crate::sched;
use crate::wait::{self, BLOCK, Key, would_block};
use crate::{Result, signal, time, user};
use alloc::collections::BTreeMap;
use alloc::rc::{Rc, Weak};

use core::cell::{Cell, RefCell};
use core::mem::offset_of;
use core::ops::Bound::{Excluded, Included, Unbounded};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::*;

// ## poll and select

/// How many fds a select's set holds, as glibc's fd_set does.
const FD_SETSIZE: usize = __FD_SETSIZE as usize;

pub fn poll(fds: u64, count: u64, ms: u64) -> Result<u64> {
    poll_fds(fds, count, time::timeout_ms(ms), 0)
}

pub fn ppoll(fds: u64, count: u64, timeout: u64, sigmask: u64) -> Result<u64> {
    unmasked(time::timeout(timeout).and_then(|t| poll_fds(fds, count, t, sigmask)))
}

/// poll and ppoll: wait for any of `count` struct pollfds, where `count`
/// is at most RLIMIT_NOFILE's soft limit, as on Linux.
fn poll_fds(fds: u64, count: u64, timeout: Option<u64>, sigmask: u64) -> Result<u64> {
    if count > crate::task::files().nofile as u64 {
        return Err(EINVAL);
    }
    // The pollfds are read and written in place, not a struct at a time,
    // because looking up the mappings for each field was once most of a
    // poll's cost.
    let len = count as usize * size_of::<pollfd>();
    let fds = user::bytes_mut(fds, len)?.as_chunks_mut::<{ size_of::<pollfd>() }>().0;
    let channel = |p: &[u8; _]| {
        // SAFETY: a pollfd is integers alone (an i32 and two i16s).
        let pollfd { fd, events, .. } = unsafe { read_head(p) };
        let channel = fd::file(fd as u64).ok()?.borrow().channel()?;
        Some(Await { channel, events: events as u16 as u32 })
    };
    net::poll_ready(fds.iter().filter_map(channel));
    let mut found = 0;
    for p in fds {
        // SAFETY: as above.
        let pollfd { fd, events, .. } = unsafe { read_head(p) };
        let events = events as u16 as u32;
        let revents = match fd {
            ..0 => 0,
            // An error or hangup is reported whether asked for or not, as
            // on Linux.
            fd => match fd::hold(fd as u64) {
                Ok(f) => (events | POLLERR | POLLHUP) & f.borrow().ready(),
                Err(_) => POLLNVAL,
            },
        };
        p[offset_of!(pollfd, revents)..].copy_from_slice(&(revents as i16).to_le_bytes());
        if revents != 0 {
            found += 1;
        }
    }
    found_or_wait(found, timeout, sigmask)
}

pub fn select(n: u64, sets: [u64; 3], timeout: u64) -> Result<u64> {
    select_sets(n, sets, time::timeval(timeout)?, 0)
}

/// pselect6: its sigmask argument is a struct, the sigset's address, then
/// its size.
pub fn pselect6(n: u64, sets: [u64; 3], timeout: u64, sigmask: u64) -> Result<u64> {
    let set = if sigmask == 0 { Ok(0) } else { user::read_struct::<u64>(sigmask) };
    let select = |set| select_sets(n, sets, time::timeout(timeout)?, set);
    unmasked(set.and_then(select))
}

/// select and pselect6: three fd sets, bitmaps of `n` bits (to read, to
/// write, and exceptional conditions, which never come), say what to wait
/// for, and come back holding what is ready. Bits past the fd table's end
/// are neither read nor written, as on Linux.
fn select_sets(n: u64, sets: [u64; 3], timeout: Option<u64>, sigmask: u64) -> Result<u64> {
    // Linux reads the sets up to its table's end, past FD_SETSIZE too.
    let past = |(fd, _): (usize, _)| fd >= FD_SETSIZE;
    if n as usize > FD_SETSIZE && fd::open_fds().any(past) {
        return Err(missing!(EINVAL, "select past fd {FD_SETSIZE}"));
    }
    let n = (n as usize).min(FD_SETSIZE);
    // The sets are read in whole longs, as on Linux.
    let len = n.div_ceil(u64::BITS as usize) * size_of::<u64>();
    let mut want = [[0u8; FD_SETSIZE / 8]; 3];
    for (set, addr) in want.iter_mut().zip(sets) {
        if addr != 0 {
            set[..len].copy_from_slice(user::bytes(addr, len)?);
        }
    }
    let has = |set: &[u8; FD_SETSIZE / 8], fd: usize| set[fd / 8] & (1 << (fd % 8)) != 0;
    let channel = |(fd, f): (usize, &OpenFileRef)| {
        let channel = f.borrow().channel()?;
        let read = if has(&want[0], fd) { POLLIN } else { 0 };
        let write = if has(&want[1], fd) { POLLOUT } else { 0 };
        Some(Await { channel, events: read | write })
    };
    let below = |&(fd, _): &(usize, _)| fd < n;
    let wanted = |&(fd, _): &(usize, _)| want.iter().any(|s| has(s, fd));
    // Each wanted fd is looked at once; the first host socket among them
    // asks the host about all of them (`poll_ready`) before its own look.
    let mut asked = false;
    let mut got = [[0u8; FD_SETSIZE / 8]; 3];
    let mut found = 0;
    for fd in 0..n {
        if !want.iter().any(|s| has(s, fd)) {
            continue;
        }
        let file = fd::file(fd as u64)?;
        let mut f = file.borrow();
        if !asked && f.channel().is_some() {
            drop(f);
            // The channels come from a walk of the open fds, not a lookup
            // of each.
            let open = fd::open_fds().take_while(below);
            net::poll_ready(open.filter(wanted).filter_map(channel));
            asked = true;
            f = file.borrow();
        }
        let ready = f.ready();
        // A hangup or an error counts as ready to read, as on Linux (a
        // pipe's error is writable already).
        for (i, event) in [POLLIN | POLLHUP | POLLERR, POLLOUT].into_iter().enumerate() {
            if has(&want[i], fd) && ready & event != 0 {
                got[i][fd / 8] |= 1 << (fd % 8);
                found += 1;
            }
        }
    }
    found_or_wait(found, timeout, sigmask)?;
    for (addr, set) in sets.into_iter().zip(got) {
        if addr != 0 {
            user::bytes_mut(addr, len)?.copy_from_slice(&set[..len]);
        }
    }
    Ok(found)
}

/// What ppoll, pselect6, and epoll_pwait return, including the reads of
/// their arguments. A call with a mask that fails when run again, before
/// its wait (its fd was closed or its timeout unmapped meanwhile), puts
/// the thread's own mask back, as a call that ends does (`found_or_wait`).
/// EINTR keeps the mask for the handler's return (`rt_sigsuspend`).
fn unmasked(ret: Result<u64>) -> Result<u64> {
    if ret.is_err_and(|e| e != BLOCK && e != EINTR) {
        signal::unmask();
    }
    ret
}

/// Return `found` things ready, or with none, block until something
/// happens or `timeout` ns pass (none means no limit; 0, not at all), then
/// look again. The wait uses the sigset at `sigmask` (ppoll's, pselect6's,
/// or epoll_pwait's; 0 for none) as rt_sigsuspend does, so a signal it
/// lets in ends the wait with EINTR, and the old mask is back after the
/// handler.
fn found_or_wait(found: u64, timeout: Option<u64>, sigmask: u64) -> Result<u64> {
    if found == 0 {
        // A poller spinning for another's write lets it run (LMbench's benchmp child).
        if timeout == Some(0) {
            sched::yield_if_others();
        }
        let waited = wait::wait_until(time::deadline(timeout, false, CLOCK_MONOTONIC));
        if sigmask != 0 && waited == Err(BLOCK) {
            return signal::rt_sigsuspend(sigmask);
        }
        waited?;
    }
    signal::unmask();
    Ok(found)
}

// ## epoll

/// struct epoll_event, packed on x86-64: events (u32), data (u64).
const EVENT_SIZE: usize = size_of::<epoll_event>();

/// The most events an epoll_wait may ask for, as on Linux.
const EP_MAX_EVENTS: i32 = i32::MAX / EVENT_SIZE as i32;

/// How deep an epoll's look goes into the epolls it watches (Linux's
/// EP_MAX_NESTS). Epolls past it are never ready, whereas Linux's
/// epoll_ctl refuses what would go deeper with ELOOP (a known difference from Linux).
const MAX_NESTS: usize = 4;

/// An epoll instance.
pub struct Epoll {
    /// What it watches, by fd.
    interests: Rc<RefCell<Set>>,
    /// Its number (`fs::new_ino`), which is also its waiters' `Key::Ino`.
    ino: u64,
}

#[derive(Default)]
struct Set {
    by_fd: BTreeMap<i32, Interest>,
    /// The fd an epoll_pwait looks at first: the one past the last it
    /// reported. So when more are ready than it takes, every fd gets its
    /// turn, as on Linux (Go's netpoller takes 128 at a time).
    next: i32,
}

struct Interest {
    file: Weak<RefCell<OpenFile>>,
    events: u32,
    data: u64,
    /// What was ready at the last epoll_wait, and the file's count of
    /// events then, for EPOLLET.
    reported: u32,
    seen: u64,
}

impl Interest {
    /// Its file's host channel, if any, and the events it asks for (`net::poll_ready`).
    fn channel(&self) -> Option<Await> {
        let channel = self.file.upgrade()?.borrow().channel()?;
        Some(Await { channel, events: self.events })
    }
}

impl Epoll {
    /// POLLIN if any of its live entries is ready for what it asks, when this
    /// epoll is `depth` epolls below the poll or wait that asked (an EPOLLET
    /// entry counts as a level one). This is how an epoll in
    /// an epoll, or in a poll, is readable (Electron's embed thread waits on
    /// libuv's). A change to its set also wakes the waiters of this look.
    pub fn ready(&self, depth: usize) -> u32 {
        wait::wait_on(Key::Ino(self.ino));
        // If its own wait already holds its set, this look has looped back
        // to it.
        let Ok(set) = self.interests.try_borrow() else { return 0 };
        if depth > MAX_NESTS {
            missing!("an epoll in epolls past {MAX_NESTS} deep (Linux's ELOOP)");
            return 0;
        }
        // Both events are asked, because a look inside another poll or wait
        // answers its channels again, and a narrower answer there would lose
        // what the outer one asked of a socket in both (its POLLOUT, say).
        let both = |a: Await| Await { events: POLLIN | POLLOUT, ..a };
        net::poll_ready(set.by_fd.values().filter_map(Interest::channel).map(both));
        let mut any = false;
        for interest in set.by_fd.values() {
            let Some(f) = interest.file.upgrade() else { continue };
            let f = f.borrow();
            let ready = match &f.backing {
                Backing::Epoll(inner) => inner.ready(depth + 1),
                _ => f.ready(),
            };
            any |= ready & interest.events != 0;
        }
        if any { POLLIN } else { 0 }
    }
}

/// glibc's nginx calls it (musl's wrapper calls epoll_create1); its size
/// is only a hint, but must be positive.
pub fn epoll_create(size: u64) -> Result<u64> {
    if (size as i32) <= 0 {
        return Err(EINVAL);
    }
    epoll_create1(0)
}

pub fn epoll_create1(flags: u64) -> Result<u64> {
    let epoll = Backing::Epoll(Epoll { interests: Default::default(), ino: crate::fs::new_ino() });
    fd::install_backing(epoll, O_RDWR, flags as u32 & EPOLL_CLOEXEC)
}

pub fn epoll_ctl(epfd: u64, op: u64, fd: u64, event: u64) -> Result<u64> {
    let (set, ino) = interests(epfd)?;
    let file = fd::hold(fd)?;
    if Rc::ptr_eq(&file, &fd::hold(epfd)?) {
        return Err(EINVAL); // itself
    }
    let map = &mut set.borrow_mut().by_fd;
    let file = Rc::downgrade(&file);
    let fd = fd as i32;
    // A file closed for good has left the set, as on Linux. Its entry is
    // removed at an epoll_pwait that comes to it (with every such entry),
    // or here once its fd, now another file's, is named; either way every
    // such entry goes, so a set never waited on doesn't keep them, and
    // registering fresh fds sweeps nothing.
    if map.get(&fd).is_some_and(|i| i.file.strong_count() == 0) {
        map.retain(|_, i| i.file.strong_count() > 0);
    }
    let exists = map.contains_key(&fd);
    match op as u32 {
        EPOLL_CTL_ADD if exists => return Err(EEXIST),
        EPOLL_CTL_MOD | EPOLL_CTL_DEL if !exists => return Err(ENOENT),
        EPOLL_CTL_ADD | EPOLL_CTL_MOD => {
            let epoll_event { events, data } = user::read_struct(event)?;
            // An error or hangup is reported whether asked for or not,
            // until a one-shot entry's report disarms it, as on Linux.
            let events = events | EPOLLERR | EPOLLHUP;
            map.insert(fd, Interest { file, events, data, reported: 0, seen: 0 });
        }
        EPOLL_CTL_DEL => drop(map.remove(&fd)),
        _ => return Err(EINVAL),
    }
    wait::wake(Key::Ino(ino));
    Ok(0)
}

pub fn epoll_wait(epfd: u64, events: u64, max: u64, ms: u64) -> Result<u64> {
    wait_events(epfd, events, max, time::timeout_ms(ms), 0)
}

pub fn epoll_pwait(epfd: u64, events: u64, max: u64, ms: u64, sigmask: u64) -> Result<u64> {
    unmasked(wait_events(epfd, events, max, time::timeout_ms(ms), sigmask))
}

fn wait_events(
    epfd: u64,
    events: u64,
    max: u64,
    timeout: Option<u64>,
    sigmask: u64,
) -> Result<u64> {
    let max = max as i32; // an int, which glibc widens with its sign
    if !(1..=EP_MAX_EVENTS).contains(&max) {
        return Err(EINVAL);
    }
    let max = max as usize;
    let (set, ino) = interests(epfd)?;
    wait::wait_on(Key::Ino(ino));
    let mut set = set.borrow_mut();
    // EFAULT comes before any interest is marked reported, for NULL or an
    // address past the program's half (at a bad address inside it, EFAULT
    // comes as it returns).
    user::bytes_mut(events, max * EVENT_SIZE)?;
    net::poll_ready(set.by_fd.values().filter_map(Interest::channel));
    let mut n = 0;
    let mut dead = false;
    let mut next = set.next;
    // From `next` on, then the fds before it.
    let halves = [(Included(next), Unbounded), (Unbounded, Excluded(next))];
    'look: for half in halves {
        for (&fd, interest) in set.by_fd.range_mut(half) {
            if n == max {
                break 'look;
            }
            let Some(f) = interest.file.upgrade() else {
                dead = true; // closed for good
                continue;
            };
            let now = f.borrow().ready() & interest.events;
            let count = f.borrow().events();
            let edge = interest.events & EPOLLET != 0;
            let nothing_new = count == interest.seen;
            let report = if edge && nothing_new { now & !interest.reported } else { now };
            interest.reported = now;
            interest.seen = count;
            if report != 0 {
                let event = epoll_event { events: report, data: interest.data };
                user::write_struct(events + (n * EVENT_SIZE) as u64, &event)?;
                if interest.events & EPOLLONESHOT != 0 {
                    interest.events = 0;
                }
                n += 1;
                next = fd + 1;
            } else if edge && let Some(id) = f.borrow().channel() {
                wait::await_channel(id, EDGE); // nothing new, so await the next edge
            }
        }
    }
    set.next = next;
    if dead {
        set.by_fd.retain(|_, i| i.file.strong_count() > 0);
    }
    found_or_wait(n as u64, timeout, sigmask)
}

/// An epoll's set and ino.
fn interests(epfd: u64) -> Result<(Rc<RefCell<Set>>, u64)> {
    match &fd::hold(epfd)?.borrow().backing {
        Backing::Epoll(Epoll { interests, ino }) => Ok((interests.clone(), *ino)),
        _ => Err(EINVAL),
    }
}

// ## eventfd

/// An eventfd.
pub struct EventFd {
    /// A counter, which a write adds to and a read takes whole.
    count: Cell<u64>,
    /// How many writes ever came.
    pub writes: Cell<u64>,
    /// Its number (`fs::new_ino`), which is also its waiters' `Key::Ino`.
    ino: u64,
}

pub fn eventfd2(initval: u64, flags: u64) -> Result<u64> {
    let flags = flags as u32;
    if flags & EFD_SEMAPHORE != 0 {
        missing!("EFD_SEMAPHORE (a plain counter)");
    }
    let ino = crate::fs::new_ino();
    let eventfd = EventFd { count: Cell::new(initval), writes: Cell::new(0), ino };
    fd::install_backing(Backing::EventFd(eventfd), O_RDWR, flags)
}

impl EventFd {
    /// Take the count. With none yet, the read waits, or fails if `nonblock`.
    pub fn read(&self, out: &mut [u8], nonblock: bool) -> Result<usize> {
        let out: &mut [u8; 8] = out.first_chunk_mut().ok_or(EINVAL)?;
        if self.count.get() == 0 {
            wait::wait_on(Key::Ino(self.ino));
            return Err(would_block(nonblock));
        }
        *out = self.count.take().to_le_bytes();
        Ok(8)
    }

    /// Add the 8-byte number written to the count.
    pub fn write(&self, bytes: &[u8]) -> Result<usize> {
        let add = u64::from_le_bytes(*bytes.first_chunk().ok_or(EINVAL)?);
        self.count.set(self.count.get().checked_add(add).ok_or(EAGAIN)?);
        self.writes.set(self.writes.get() + 1);
        wait::wake(Key::Ino(self.ino));
        Ok(bytes.len())
    }

    /// Whether a read (POLLIN) would go ahead now; a write (POLLOUT) always
    /// would. The eventfd is waited on even when readable, because an
    /// EPOLLET entry that reported it waits for its next write (mio's waker,
    /// which is never read).
    pub fn ready(&self) -> u32 {
        wait::wait_on(Key::Ino(self.ino));
        let read = if self.count.get() > 0 { POLLIN } else { 0 };
        read | POLLOUT
    }
}

// ## inotify

/// inotify_init1, and inotify_init with no flags: an fd that is never
/// readable, because every watch on it is refused (main.rs), so no event
/// ever comes.
pub fn inotify_init1(flags: u64) -> Result<u64> {
    fd::install_backing(Backing::Inotify, O_RDONLY, flags as u32)
}
