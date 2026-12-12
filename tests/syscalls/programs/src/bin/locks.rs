//! fcntl's record locks between processes, as wineserver uses them: a
//! server holds a write lock on its lock file; `wineserver -k` asks
//! F_GETLK who holds it and signals that pid, and a second server's
//! F_SETLK fails, so it doesn't start beside the first. A lock is the
//! holder's until it unlocks, closes the file, or exits; F_SETLKW waits
//! for that. Locks are of byte ranges, as SQLite's: one process's own
//! merge, split, and convert, and an unlock lets go of its range alone.
//! A type not one of the three is EINVAL, never taken as a read lock.
//! Each file's locks are its own, however many files are locked.
//! F_GETLK's flock may be in a shared mapping of the file it asks of.
//! flock's whole-file locks, as Django's file storage takes them, are held
//! by the open file instead (`whole`).

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

/// struct flock: l_type and l_whence (i16), l_start and l_len (i64), l_pid
/// (i32), padded to 32 bytes.
fn flock(l_type: u32, whence: u32, start: i64, len: i64) -> [u8; 32] {
    let mut lock = [0u8; 32];
    lock[..2].copy_from_slice(&(l_type as i16).to_le_bytes());
    lock[2..4].copy_from_slice(&(whence as i16).to_le_bytes());
    lock[8..16].copy_from_slice(&start.to_le_bytes());
    lock[16..24].copy_from_slice(&len.to_le_bytes());
    lock
}

fn lock(fd: u64, cmd: u32, l_type: u32, start: i64, len: i64) -> i64 {
    lock_from(fd, cmd, l_type, SEEK_SET, start, len)
}

fn lock_from(fd: u64, cmd: u32, l_type: u32, whence: u32, start: i64, len: i64) -> i64 {
    let mut lock = flock(l_type, whence, start, len);
    syscall3(__NR_fcntl, fd, cmd as u64, lock.as_mut_ptr() as u64)
}

/// F_GETLK of [start, start + len) for a lock of `l_type`: what is in the
/// way, as "type start+len".
fn in_the_way(fd: u64, l_type: u32, start: i64, len: i64) {
    let mut lock = flock(l_type, SEEK_SET, start, len);
    syscall3(__NR_fcntl, fd, F_GETLK as u64, lock.as_mut_ptr() as u64);
    let found = match i16::from_le_bytes([lock[0], lock[1]]) as u32 {
        F_UNLCK => "nothing",
        F_RDLCK => "read",
        _ => "write",
    };
    let start = i64::from_le_bytes(lock[8..16].try_into().unwrap());
    let len = i64::from_le_bytes(lock[16..24].try_into().unwrap());
    if found == "nothing" {
        println!("  {start}: nothing");
    } else {
        println!("  {start}: {found} {start}+{len}");
    }
}

/// F_GETLK of [start, start + len) for a write lock: the type in the way
/// and its holder's pid.
fn holder(fd: u64, start: i64, len: i64) -> (u32, i32) {
    let mut lock = flock(F_WRLCK, SEEK_SET, start, len);
    syscall3(__NR_fcntl, fd, F_GETLK as u64, lock.as_mut_ptr() as u64);
    let l_type = i16::from_le_bytes([lock[0], lock[1]]) as u32;
    (l_type, i32::from_le_bytes(lock[24..28].try_into().unwrap()))
}

fn open() -> u64 {
    guest::open(c"data/hello.txt", O_RDWR) as u64
}

fn main() -> u64 {
    let me = syscall3(__NR_getpid, 0, 0, 0) as i32;
    let fd = open();
    // The server's lock, and its own F_GETLK finds nothing in its way.
    println!("server's lock: {}", lock(fd, F_SETLK, F_WRLCK, 0, 1));
    println!("its own lock in its way: {}", holder(fd, 0, 1).0 != F_UNLCK);
    if guest::fork() == 0 {
        let fd = open();
        let (l_type, pid) = holder(fd, 0, 1);
        println!("-k: write lock {}, by the server {}", l_type == F_WRLCK, pid == me);
        // F_GETLK writes the lock's fields over the caller's flock, its
        // padding left as the caller's bytes.
        let mut asked = flock(F_WRLCK, SEEK_SET, 0, 1);
        asked[4..8].fill(0xaa);
        asked[28..].fill(0xaa);
        syscall3(__NR_fcntl, fd, F_GETLK as u64, asked.as_mut_ptr() as u64);
        println!("-k: padding kept {:?}", [&asked[4..8], &asked[28..]]);
        let second = lock(fd, F_SETLK, F_WRLCK, 0, 1);
        println!("a second server's lock: EAGAIN {}", -second == EAGAIN as i64);
        guest::exit(0);
    }
    guest::wait(-1);
    ranges(fd);
    // Closed, the server's locks are gone: another process takes one, and
    // the server's F_SETLKW waits until it lets go.
    guest::close(fd);
    first_close();
    not_inherited(me);
    files();
    for release in ["unlock", "close", "exit"] {
        waits_for(release);
    }
    in_its_mapping();
    whole();
    0
}

fn flock_whole(fd: u64, op: u32) -> i64 {
    syscall3(__NR_flock, fd, op as u64, 0)
}

/// Whether flock(`op` | LOCK_NB) on `fd` finds another lock in its way.
fn is_in_way(fd: u64, op: u32) -> bool {
    -flock_whole(fd, op | LOCK_NB) == EWOULDBLOCK as i64
}

/// flock: a lock of the whole file held by the open file, not the process,
/// so a second open of the file is in the way in the same process (Django's
/// test_exclusive_lock), read-only opens alike. Shared locks share, a
/// conversion replaces the open file's own, and an unlock or the open
/// file's last close (not a dup's, nor a forked child's) lets go; LOCK_EX
/// waits for that. A failed conversion leaves no lock; a directory locks as
/// a file does. flock and record locks never meet.
fn whole() {
    let read_only = || guest::open(c"data/hello.txt", O_RDONLY) as u64;
    let (f1, f2) = (read_only(), read_only());
    println!("flock: LOCK_EX {}", flock_whole(f1, LOCK_EX));
    println!("flock: in another open's way {} {}", is_in_way(f2, LOCK_EX), is_in_way(f2, LOCK_SH));
    let rw = open();
    println!("flock: a record lock beside it {}", lock(rw, F_SETLK, F_WRLCK, 0, 0));
    println!("flock: its own again {}", flock_whole(f1, LOCK_EX | LOCK_NB));
    println!("flock: LOCK_SH {}", flock_whole(f1, LOCK_SH));
    println!(
        "flock: shared {}, exclusive in the way {}",
        flock_whole(f2, LOCK_SH),
        is_in_way(f2, LOCK_EX)
    );
    // f2's failed conversion let go of its shared lock: f1's is alone.
    println!("flock: LOCK_UN {}", flock_whole(f1, LOCK_UN));
    println!("flock: after a failed conversion {}", flock_whole(f1, LOCK_EX | LOCK_NB));
    println!("flock: LOCK_UN {}", flock_whole(f1, LOCK_UN));
    let dir = || guest::open(c"data", O_RDONLY | O_DIRECTORY) as u64;
    let (d1, d2) = (dir(), dir());
    println!("flock: a directory's {} {}", flock_whole(d1, LOCK_EX), is_in_way(d2, LOCK_SH));
    guest::close(d1);
    guest::close(d2);
    println!("flock: operation 0: EINVAL {}", -flock_whole(f1, 0) == EINVAL as i64);
    flock_whole(f1, LOCK_EX);
    let copy = syscall3(__NR_dup, f1, 0, 0) as u64;
    guest::close(f1);
    println!("flock: after a dup's sibling's close {}", is_in_way(f2, LOCK_EX));
    if guest::fork() == 0 {
        guest::close(copy);
        guest::exit(0);
    }
    guest::wait(-1);
    println!("flock: after a forked child's close {}", is_in_way(f2, LOCK_EX));
    let (taken, taken_w) = guest::pipe(0);
    let child = guest::fork();
    if child == 0 {
        guest::read(taken, &mut [0u8; 1]);
        let ten_ms = [0u64, 10_000_000];
        syscall3(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0);
        guest::close(copy);
        guest::exit(0);
    }
    guest::close(copy);
    println!("flock: after its own last fd's close, the child's copy {}", is_in_way(f2, LOCK_EX));
    guest::write(taken_w, b"x");
    println!("flock: LOCK_EX once the last close lets go {}", flock_whole(f2, LOCK_EX));
    guest::wait(child);
    for fd in [f2, rw, taken, taken_w] {
        guest::close(fd);
    }
}

/// F_GETLK writing its answer into the locked file's own shared mapping,
/// an image page the program never touched: its zeros past the file's 12
/// bytes are a flock asking of a read lock on the whole file, and the
/// answer's write faults, copying the file up, while F_GETLK runs.
fn in_its_mapping() {
    let fd = open();
    lock(fd, F_SETLK, F_WRLCK, 0, 1);
    let rw = (PROT_READ | PROT_WRITE) as u64;
    let map = guest::syscall6(__NR_mmap, 0, 4096, rw, MAP_SHARED as u64, fd, 0) as u64;
    let asked = map + 64;
    let got = syscall3(__NR_fcntl, fd, F_GETLK as u64, asked);
    // SAFETY: the mapping is 4096 bytes; l_type is the flock's first field.
    let l_type = unsafe { *(asked as *const i16) } as u32;
    println!("in its mapping: F_GETLK {got}, nothing in the way {}", l_type == F_UNLCK);
    guest::close(fd);
}

/// Another process takes the lock and lets it go by `release`: unlocking
/// or closing its file (and then living on until told), or exiting with
/// it open. The server's F_SETLKW returns only then.
fn waits_for(release: &str) {
    let (taken, taken_w) = guest::pipe(0);
    let (go, go_w) = guest::pipe(0);
    let (done, done_w) = guest::pipe(0);
    let child = guest::fork();
    if child == 0 {
        let fd = open();
        lock(fd, F_SETLK, F_WRLCK, 0, 1);
        guest::write(taken_w, b"x");
        // Held until the parent has seen it held: under load, a timed
        // release could come first.
        guest::read(go, &mut [0u8; 1]);
        let ten_ms = [0u64, 10_000_000];
        syscall3(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0);
        match release {
            "unlock" => drop(lock(fd, F_SETLK, F_UNLCK, 0, 1)),
            "close" => drop(guest::close(fd)),
            _ => guest::exit(0),
        }
        guest::read(done, &mut [0u8; 1]);
        guest::exit(0);
    }
    guest::read(taken, &mut [0u8; 1]);
    let fd = open();
    let (_, pid) = holder(fd, 0, 1);
    println!("{release}: held by the child {}", pid as i64 == child);
    guest::write(go_w, b"x");
    println!("{release}: F_SETLKW once it lets go: {}", lock(fd, F_SETLKW, F_WRLCK, 0, 1));
    guest::close(fd);
    guest::write(done_w, b"x");
    guest::wait(child);
    for end in [taken, taken_w, go, go_w, done, done_w] {
        guest::close(end);
    }
}

/// SQLite's PENDING byte and SHARED range (sqlite3.c's PENDING_BYTE,
/// SHARED_FIRST, SHARED_SIZE).
const PENDING: i64 = 0x4000_0000;
const SHARED: i64 = PENDING + 2;
const SHARED_SIZE: i64 = 510;

/// The holder's ranges as another process's F_GETLK finds them: SQLite's
/// way to SHARED (read-lock PENDING, then SHARED, then unlock PENDING)
/// leaves SHARED held; a write lock with a read lock inside it splits in
/// three; a lock from the end (SEEK_END) or the position (SEEK_CUR) is of
/// the bytes there; a length of 0 is to the end, however far, and a
/// negative one the bytes before; a write lock inside a read lock splits it,
/// and an unlock inside a lock leaves its two ends.
fn ranges(fd: u64) {
    lock(fd, F_SETLK, F_RDLCK, PENDING, 1);
    lock(fd, F_SETLK, F_RDLCK, SHARED, SHARED_SIZE);
    lock(fd, F_SETLK, F_UNLCK, PENDING, 1);
    lock(fd, F_SETLK, F_WRLCK, 100, 10);
    lock(fd, F_SETLK, F_RDLCK, 103, 2);
    lock_from(fd, F_SETLK, F_WRLCK, SEEK_END, -1, 1); // hello.txt's 12th byte
    syscall3(__NR_lseek, fd, 5, SEEK_SET as u64);
    lock_from(fd, F_SETLK, F_WRLCK, SEEK_CUR, 2, 1);
    lock(fd, F_SETLK, F_WRLCK, 1 << 41, 0);
    lock(fd, F_SETLK, F_WRLCK, SHARED + 10, 1); // a read lock's byte made a write lock
    lock(fd, F_SETLK, F_WRLCK, 400, 10);
    lock(fd, F_SETLK, F_UNLCK, 402, 1);
    lock(fd, F_SETLK, F_WRLCK, 300, -10);
    println!("before byte 0: EINVAL {}", -lock(fd, F_SETLK, F_WRLCK, 5, -10) == EINVAL as i64);
    // A type but the three is EINVAL, and F_GETLK asks of a lock, not an unlock.
    let bad_type = |cmd| -lock(fd, cmd, 7, 0, 1) == EINVAL as i64;
    println!("type 7: EINVAL {} {} {}", bad_type(F_SETLK), bad_type(F_SETLKW), bad_type(F_GETLK));
    println!("F_GETLK of an unlock: EINVAL {}", -lock(fd, F_GETLK, F_UNLCK, 0, 1) == EINVAL as i64);
    if guest::fork() == 0 {
        let fd = open();
        println!("ranges, as another process finds them:");
        in_the_way(fd, F_WRLCK, PENDING, 1);
        in_the_way(fd, F_WRLCK, SHARED + 100, 1);
        in_the_way(fd, F_RDLCK, SHARED, 1);
        in_the_way(fd, F_WRLCK, 99, 3);
        in_the_way(fd, F_WRLCK, 104, 1);
        in_the_way(fd, F_RDLCK, 104, 1);
        in_the_way(fd, F_WRLCK, 108, 5);
        in_the_way(fd, F_WRLCK, 11, 1);
        in_the_way(fd, F_WRLCK, 7, 1);
        in_the_way(fd, F_WRLCK, 6, 1);
        in_the_way(fd, F_WRLCK, 1 << 40, 1);
        in_the_way(fd, F_WRLCK, 1 << 42, 1);
        in_the_way(fd, F_RDLCK, SHARED + 10, 1);
        in_the_way(fd, F_WRLCK, SHARED + 11, 1);
        in_the_way(fd, F_WRLCK, 401, 1);
        in_the_way(fd, F_WRLCK, 402, 1);
        in_the_way(fd, F_WRLCK, 406, 1);
        in_the_way(fd, F_WRLCK, 295, 1);
        in_the_way(fd, F_WRLCK, 300, 1);
        guest::exit(0);
    }
    guest::wait(-1);
}

/// Whether another process's F_GETLK finds a write lock on byte 0.
fn is_locked_for_others() -> bool {
    if guest::fork() == 0 {
        let fd = open();
        guest::exit((holder(fd, 0, 1).0 != F_UNLCK) as u64);
    }
    guest::wait(-1) >> 8 == 1
}

/// A lock goes at the process's first close of any fd of the file, as
/// POSIX says and SQLite's unix VFS counts on: locked through one fd, it
/// is gone once another fd of the same file closes.
fn first_close() {
    let (fd, other) = (open(), open());
    lock(fd, F_SETLK, F_WRLCK, 0, 1);
    println!("first close: locked through one fd {}", is_locked_for_others());
    guest::close(other);
    println!("first close: after the other fd's close {}", is_locked_for_others());
    guest::close(fd);
}

/// A lock taken before a fork is the parent's alone: the child doesn't
/// hold it (its F_GETLK finds the parent), and its close of the fd it
/// inherited, or its exit, leaves the parent's lock in place.
fn not_inherited(me: i32) {
    let fd = open();
    lock(fd, F_SETLK, F_WRLCK, 0, 1);
    if guest::fork() == 0 {
        println!("fork: the child finds the parent's lock {}", holder(fd, 0, 1).1 == me);
        guest::close(fd);
        guest::exit(0);
    }
    guest::wait(-1);
    println!("fork: still the parent's after the child's close {}", is_locked_for_others());
    guest::close(fd);
}

/// Whether another process's F_GETLK finds a write lock on byte `at` of
/// `path`.
fn is_locked_at(path: &core::ffi::CStr, at: i64) -> bool {
    if guest::fork() == 0 {
        let fd = guest::open(path, O_RDWR) as u64;
        guest::exit((holder(fd, at, 1).0 != F_UNLCK) as u64);
    }
    guest::wait(-1) >> 8 == 1
}

/// Locks on three files, taken in turn: each file's are its own, a
/// lock on one in no other's way, and a close lets go of its file's
/// alone.
fn files() {
    let paths = [c"data/hello.txt", c"data/big", c"data/one"];
    let fds = paths.map(|path| guest::open(path, O_RDWR) as u64);
    for (i, &fd) in fds.iter().enumerate() {
        lock(fd, F_SETLK, F_WRLCK, i as i64, 1);
    }
    for (i, &fd) in fds.iter().enumerate().rev() {
        lock(fd, F_SETLK, F_WRLCK, 10 + i as i64, 1);
    }
    for (i, path) in paths.iter().enumerate() {
        let i = i as i64;
        let own = is_locked_at(path, i) && is_locked_at(path, 10 + i);
        let others =
            (0..3).filter(|&j| j != i).any(|j| is_locked_at(path, j) || is_locked_at(path, 10 + j));
        println!("files: {i}'s own locks {own}, others' {others}");
    }
    guest::close(fds[1]);
    let held = [is_locked_at(paths[0], 0), is_locked_at(paths[1], 1), is_locked_at(paths[2], 12)];
    println!("files: after 1's close {held:?}");
    guest::close(fds[0]);
    guest::close(fds[2]);
}
