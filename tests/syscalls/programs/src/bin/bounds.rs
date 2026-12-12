//! Counts and values past Linux's limits, each refused (or cut) before
//! the call touches the memory they would name: more iovecs than
//! UIO_MAXIOV for readv, writev, sendmsg, and recvmsg (2^40 of them once
//! ran the kernel out of memory), and a sendmmsg of more messages than
//! that sends that many; epoll_wait's maxevents outside 1 to
//! INT_MAX / 12 (glibc widens -1 with its sign, which once overflowed);
//! poll's nfds past RLIMIT_NOFILE; TIOCSPGRP's negative group (whose ^C
//! once signalled pid 1); an eventfd write of 2^64 - 1 past a count of 1
//! (Linux's EINVAL, EAGAIN here); offsets past
//! i64::MAX, each EINVAL (pread64, pwrite64, preadv, sendfile; a device's
//! read at -1 once overflowed its position), or EOVERFLOW (a file's mmap;
//! an anonymous shared one's offset ignored); a file truncated to
//! i64::MAX, its stat (st_blocks once overflowed); and fcntl's F_DUPFD
//! from past RLIMIT_NOFILE (Linux's EINVAL, EMFILE here; from 2^64 - 1
//! once overflowed).

#![no_std]
#![no_main]

use guest::errno::{EINVAL, EMSGSIZE, EOVERFLOW};
use guest::ioctl::TIOCSPGRP;
use guest::linux::*;
use guest::net::{AF_UNIX, MSG_DONTWAIT, SOCK_STREAM};
use guest::{println, syscall3, syscall6};

guest::entry!(main);

/// Zero-length iovecs, one more than UIO_MAXIOV: none is ever read.
static IOVECS: [[u64; 2]; UIO_MAXIOV as usize + 1] = [[0; 2]; UIO_MAXIOV as usize + 1];

/// Empty messages (struct mmsghdr: a msghdr and the length sent), one
/// more than UIO_MAXIOV.
static mut MESSAGES: [[u64; 8]; UIO_MAXIOV as usize + 1] = [[0; 8]; UIO_MAXIOV as usize + 1];

/// The errno of a failed call, or what it returned.
fn errno(ret: i64) -> &'static str {
    match -ret as u32 {
        EINVAL => "EINVAL",
        EMSGSIZE => "EMSGSIZE",
        EOVERFLOW => "EOVERFLOW",
        _ if ret >= 0 => "ok",
        _ => "another error",
    }
}

fn main() -> u64 {
    let mut fds = [0u32; 2];
    let pair = fds.as_mut_ptr() as u64;
    syscall6(__NR_socketpair, AF_UNIX as u64, SOCK_STREAM as u64, 0, pair, 0, 0);
    let (a, b) = (fds[0] as u64, fds[1] as u64);
    let iov = IOVECS.as_ptr() as u64;
    let over = UIO_MAXIOV as u64 + 1;
    let (r, _w) = guest::pipe(0);
    println!("readv of {over}: {}", errno(syscall3(__NR_readv, r, iov, over)));
    println!("writev of {over}: {}", errno(syscall3(__NR_writev, 1, iov, over)));
    for count in [over, 1 << 40] {
        // struct msghdr: name and its length, iovecs and their count,
        // control and its length, flags.
        let msg = [0, 0, iov, count, 0, 0, 0];
        let msg = msg.as_ptr() as u64;
        let sent = syscall6(__NR_sendmsg, a, msg, 0, 0, 0, 0);
        let received = syscall6(__NR_recvmsg, b, msg, MSG_DONTWAIT as u64, 0, 0, 0);
        println!("sendmsg, recvmsg of {count}: {} {}", errno(sent), errno(received));
    }
    let messages = &raw mut MESSAGES as u64;
    // A count's upper half is ignored, as an int's.
    for count in [over, 1 << 32 | 2] {
        let sent = syscall6(__NR_sendmmsg, a, messages, count, MSG_DONTWAIT as u64, 0, 0);
        println!("sendmmsg of {count}: {sent}");
    }

    let ep = syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let events = [0u64; 2];
    let events = events.as_ptr() as u64;
    // 0, -1 widened with its sign and not, and one past EP_MAX_EVENTS.
    for max in [0, u64::MAX, u32::MAX as u64, i32::MAX as u64 / 12 + 1] {
        let ret = syscall6(__NR_epoll_wait, ep, events, max, 0, 0, 0);
        println!("epoll_wait of {max:#x}: {}", errno(ret));
    }

    // Natively, a limit lowered to ours (fd::MAX_FDS); in the VM, where
    // limits are fixed, it is so already.
    let limit = [1024u64; 2];
    syscall6(__NR_prlimit64, 0, RLIMIT_NOFILE as u64, limit.as_ptr() as u64, 0, 0, 0);
    // Zeroed pollfds, writable, each fd 0 asking for nothing.
    let ret = syscall3(__NR_poll, messages, 1025, 0);
    println!("poll of 1025: {}", errno(ret));

    let master = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64;
    let group = -1i32;
    let ret = syscall3(__NR_ioctl, master, TIOCSPGRP as u64, &raw const group as u64);
    println!("TIOCSPGRP of -1: {}", errno(ret));

    let efd = syscall3(__NR_eventfd2, 0, EFD_NONBLOCK as u64, 0) as u64;
    guest::write(efd, &1u64.to_le_bytes());
    let ret = guest::write(efd, &u64::MAX.to_le_bytes());
    let mut count = [0u8; 8];
    guest::read(efd, &mut count);
    println!(
        "eventfd write of {:#x}: refused {}, then {}",
        u64::MAX,
        ret < 0,
        u64::from_le_bytes(count)
    );
    offsets();
    let dups = [1024, u64::MAX].map(|from| syscall3(__NR_fcntl, 0, F_DUPFD as u64, from) < 0);
    println!("F_DUPFD from 1024, from {:#x}: refused {} {}", u64::MAX, dups[0], dups[1]);
    0
}

/// Offsets past i64::MAX, and a file that long.
fn offsets() {
    let mut byte = [0u8; 1];
    let (b, past) = (byte.as_mut_ptr() as u64, u64::MAX);
    let zero = guest::open(c"/dev/zero", O_RDWR) as u64;
    let pread = syscall6(__NR_pread64, zero, b, 1, past, 0, 0);
    let pwrite = syscall6(__NR_pwrite64, zero, b, 1, past, 0, 0);
    let iov = [b, 1];
    let preadv = syscall6(__NR_preadv, zero, iov.as_ptr() as u64, 1, past, 0, 0);
    let file = guest::open(c"data/hello.txt", O_RDONLY) as u64;
    let sendfile = syscall6(__NR_sendfile, zero, file, &raw const past as u64, 1, 0, 0);
    println!(
        "at {past:#x}: pread64 {}, pwrite64 {}, preadv {}, sendfile {}",
        errno(pread),
        errno(pwrite),
        errno(preadv),
        errno(sendfile)
    );
    // Before the fd is looked up, as Linux checks it; preadv2's too.
    let closed = syscall6(__NR_pread64, 999, b, 1, past, 0, 0);
    let closedv = syscall6(__NR_preadv, 999, iov.as_ptr() as u64, 1, past, 0, 0);
    let preadv2 = syscall6(__NR_preadv2, zero, iov.as_ptr() as u64, 1, past - 1, 0, 0);
    println!(
        "a closed fd at {past:#x}: pread64 {}, preadv {}; preadv2 at -2 {}",
        errno(closed),
        errno(closedv),
        errno(preadv2)
    );
    let iov = iov.as_ptr() as u64;
    let writes = [
        syscall6(__NR_pwrite64, 999, b, 1, past, 0, 0),
        syscall6(__NR_pwritev, 999, iov, 1, past, 0, 0),
        syscall6(__NR_pwritev2, 999, iov, 1, past - 1, 0, 0),
    ];
    println!("writes from a closed fd at -1 and -2: {:?}", writes.map(errno));

    let (prot, end) = (PROT_READ as u64, 0xffff_ffff_ffff_f000);
    let private = syscall6(__NR_mmap, 0, 4096, prot, MAP_PRIVATE as u64, file, end);
    let shared = (MAP_SHARED | MAP_ANONYMOUS) as u64;
    let anon = syscall6(__NR_mmap, 0, 4096, prot, shared, u64::MAX, end);
    // SAFETY: a page just mapped, to read.
    let first = (anon > 0).then(|| unsafe { *(anon as *const u8) });
    println!("mmap at {end:#x}: a file's {}, anonymous shared {first:?}", errno(private));

    let name = guest::path!("/dev/shm/bounds-{}", syscall3(__NR_getpid, 0, 0, 0));
    let fd = guest::open(name.cstr(), O_RDWR | O_CREAT | O_EXCL) as u64;
    let cut = syscall3(__NR_ftruncate, fd, i64::MAX as u64, 0);
    let st = guest::stat(name.cstr(), 0).map(|st| st.st_size);
    guest::syscall3(__NR_unlinkat, AT_FDCWD as u64, name.cstr().as_ptr() as u64, 0);
    println!("a file truncated to i64::MAX: {}, its size {st:?}", errno(cut));
}
