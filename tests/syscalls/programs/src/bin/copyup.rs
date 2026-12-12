//! Files from the image changed in place, which the kernel copies whole on
//! their first change (docs/files.md, I1): a write in the middle, read
//! through another fd, the rest of the file as it was; an append; a
//! truncate, then grown again, zeros past the cut; a write through a shared
//! mapping, which a second process's later mapping sees; and files changed
//! by name or through an fd closed after, nothing holding them, as a
//! later lookup sees them (the kernel frees an unchanged file's inode
//! when nothing holds it, and makes it again). With `frames` (in
//! the VM only), the frames that reading one opened to write, a truncate,
//! and a write after `mprotect` take; with `full` (in the VM only), a write
//! through a shared mapping that can't copy the file up, RAM full.

#![no_std]
#![no_main]

use guest::errno::EINVAL;
use guest::linux::*;
use guest::{println, syscall3, syscall4, syscall6};

guest::entry!(main);

/// data/big's length (and data/big2's): syscalls.rs's fixture's.
const BIG: u64 = 64 * 4096 + 100;

fn pread(fd: u64, buf: &mut [u8], off: u64) -> i64 {
    syscall4(__NR_pread64, fd, buf.as_mut_ptr() as u64, buf.len() as u64, off)
}

fn size(fd: u64) -> i64 {
    let mut st: stat = unsafe { core::mem::zeroed() };
    syscall3(__NR_fstat, fd, &raw mut st as u64, 0);
    st.st_size
}

fn map(fd: u64, prot: u32) -> *mut u8 {
    syscall6(__NR_mmap, 0, 4096, prot as u64, MAP_SHARED as u64, fd, 0) as *mut u8
}

fn main() -> u64 {
    if guest::args().nth(1).is_some_and(|a| a == c"frames") {
        return frames();
    }
    if guest::args().nth(1).is_some_and(|a| a == c"full") {
        return full();
    }
    // A write in the middle of the file, read through another fd.
    let rw = guest::open(c"data/big", O_RDWR) as u64;
    let ro = guest::open(c"data/big", O_RDONLY) as u64;
    let n = syscall4(__NR_pwrite64, rw, b"middle".as_ptr() as u64, 6, 4096 + 100);
    let mut got = [0u8; 10];
    pread(ro, &mut got, 4096 + 98);
    let text = core::str::from_utf8(&got);
    println!("written in the middle: {n}, read through another fd: {text:?}, {}", size(ro));
    let mut last = [0u8; 100];
    let n = pread(ro, &mut last, 64 * 4096);
    println!("its last page: {n}, as it was: {}", last.iter().all(|&b| b == b'x'));

    // An append.
    let fd = guest::open(c"data/hello.txt", O_WRONLY | O_APPEND) as u64;
    let n = guest::write(fd, b"again\n");
    let mut got = [0u8; 32];
    let all = pread(guest::open(c"data/hello.txt", O_RDONLY) as u64, &mut got, 0);
    let text = core::str::from_utf8(&got[..all as usize]);
    println!("appended: {n}, the file: {text:?}");

    // Another, not changed yet, cut into its second page and grown to three:
    // what it kept, then zeros.
    let fd = guest::open(c"data/big2", O_RDWR) as u64;
    let cut = syscall3(__NR_ftruncate, fd, 5000, 0);
    let grown = syscall3(__NR_ftruncate, fd, 3 * 4096, 0);
    let mut file = [1u8; 3 * 4096];
    let n = pread(fd, &mut file, 0);
    let kept = file[..5000].iter().all(|&b| b == b'x');
    let zeros = file[5000..].iter().all(|&b| b == 0);
    println!("cut: {cut}, grown: {grown}, read {n}: kept {kept}, zeros past the cut {zeros}");

    // A write through a shared mapping, the page read first (mapped from
    // the image), then a second process's mapping, made after.
    let fd = guest::open(c"data/sub/inner.txt", O_RDWR) as u64;
    let p = map(fd, PROT_READ | PROT_WRITE);
    let first = unsafe { p.read_volatile() };
    unsafe { p.write_volatile(b'I') };
    if guest::fork() == 0 {
        let q = map(guest::open(c"data/sub/inner.txt", O_RDONLY) as u64, PROT_READ);
        let got = unsafe { core::slice::from_raw_parts(q, 6) };
        println!(
            "a shared mapping written, mapped by another process: {:?}",
            core::str::from_utf8(got)
        );
        guest::exit(0);
    }
    guest::wait(-1);
    let mut got = [0u8; 6];
    pread(fd, &mut got, 0);
    let text = core::str::from_utf8(&got);
    println!("read as {:?}, then written: the file {text:?}", first as char);
    unheld();
    0
}

/// A mode, a time, data, and a count of names changed, each with nothing
/// left holding the file: a lookup after finds them changed.
fn unheld() {
    syscall4(__NR_fchmodat, AT_FDCWD as u64, c"lower/b".as_ptr() as u64, 0o600, 0);
    let times = [
        timespec { tv_sec: 0, tv_nsec: UTIME_OMIT as i64 },
        timespec { tv_sec: 1 << 30, tv_nsec: 0 },
    ];
    let (d, at) = (c"lower/d".as_ptr() as u64, times.as_ptr() as u64);
    // First a nanosecond count past a second (EINVAL), and the latest
    // second there is (taken, clamped).
    let past = [timespec { tv_sec: 0, tv_nsec: 0 }, timespec { tv_sec: 0, tv_nsec: 1_000_000_000 }];
    let late = [timespec { tv_sec: 0, tv_nsec: 0 }, timespec { tv_sec: i64::MAX, tv_nsec: 0 }];
    let [past, late] =
        [past, late].map(|t| syscall4(__NR_utimensat, AT_FDCWD as u64, d, t.as_ptr() as u64, 0));
    println!(
        "utimensat of 10^9 ns: EINVAL {}; of the latest second: {late}",
        past == -(EINVAL as i64)
    );
    syscall4(__NR_utimensat, AT_FDCWD as u64, d, at, 0);
    let fd = guest::open(c"lower/f", O_WRONLY) as u64;
    guest::write(fd, b"F");
    guest::close(fd);
    syscall3(__NR_unlinkat, AT_FDCWD as u64, c"data/two".as_ptr() as u64, 0);
    let mode = guest::stat(c"lower/b", 0).unwrap().st_mode & 0o777;
    let mtime = guest::stat(c"lower/d", 0).unwrap().st_mtime;
    let mut f = [0u8; 2];
    guest::read(guest::open(c"lower/f", O_RDONLY) as u64, &mut f);
    let nlink = guest::stat(c"data/one", 0).unwrap().st_nlink;
    let f = core::str::from_utf8(&f);
    println!("unheld, then looked up: mode {mode:o}, mtime {mtime}, data {f:?}, names {nlink}");
}

/// Opening a file from the image to write, reading it, and mapping it
/// shared; then a truncate to nothing, one to 5000 bytes (another file),
/// and a write to a shared mapping made writable by `mprotect` (a third):
/// each between two getppid calls, where the trace counts the frames
/// taken, as each copies what it keeps and the rest nothing. Each first on
/// a file alike, for the calls' own frames (page tables).
fn frames() -> u64 {
    let read_and_map = |fd: u64| {
        let mut buf = [0u8; 4096];
        while guest::read(fd, &mut buf) > 0 {}
        let (prot, flags) = ((PROT_READ | PROT_WRITE) as u64, MAP_SHARED as u64);
        let p = syscall6(__NR_mmap, 0, BIG, prot, flags, fd, 0) as *const u8;
        let pages = (0..BIG.div_ceil(4096)).map(|i| unsafe { p.add(i as usize * 4096) });
        pages.for_each(|page| _ = unsafe { page.read_volatile() });
        syscall3(__NR_munmap, p as u64, BIG, 0);
    };
    let protect_and_write = |path: &core::ffi::CStr| {
        let p = map(guest::open(path, O_RDWR) as u64, PROT_READ);
        let _ = unsafe { p.read_volatile() };
        syscall3(__NR_mprotect, p as u64, 4096, (PROT_READ | PROT_WRITE) as u64);
        unsafe { p.write_volatile(b'!') };
    };
    let mark = || syscall3(__NR_getppid, 0, 0, 0);
    read_and_map(guest::open(c"data/big2", O_RDWR) as u64);
    mark();
    read_and_map(guest::open(c"data/big", O_RDWR) as u64);
    mark();
    guest::close(guest::open(c"data/big", O_WRONLY | O_TRUNC) as u64);
    mark();
    syscall3(__NR_ftruncate, guest::open(c"data/big2", O_RDWR) as u64, 5000, 0);
    mark();
    protect_and_write(c"data/hello.txt");
    mark();
    protect_and_write(c"data/sub/inner.txt");
    mark();
    0
}

/// RAM free, as sysinfo says (in the VM, in bytes: its mem_unit is 1).
fn free_ram() -> u64 {
    let mut info = [0u64; 14]; // struct sysinfo
    syscall3(__NR_sysinfo, info.as_mut_ptr() as u64, 0, 0);
    info[5] // freeram
}

/// Touch anonymous pages until about half of `BIG` is free: less than
/// copying data/big up takes.
fn fill_ram(value: u8) {
    let (rw, anon) = ((PROT_READ | PROT_WRITE) as u64, (MAP_PRIVATE | MAP_ANONYMOUS) as u64);
    let space = syscall6(__NR_mmap, 0, 1 << 36, rw, anon | MAP_NORESERVE as u64, u64::MAX, 0);
    let mut page = space as *mut u8;
    loop {
        let over = free_ram().saturating_sub(BIG / 2) / 4096;
        if over < 4 {
            return;
        }
        for _ in 0..over * 3 / 4 {
            unsafe { page.write_volatile(value) };
            page = page.wrapping_add(4096);
        }
    }
}

/// With RAM too full to copy data/big up (in the VM only), a write to
/// its page read through a shared mapping is the writer's SIGBUS, and the
/// image's page stays as it was: once RAM is used again, and a page
/// written over each, the file still reads as it was.
fn full() -> u64 {
    syscall3(__NR_alarm, 60, 0, 0); // a parent whose fill never ends is killed
    let child = guest::fork();
    if child == 0 {
        fill_ram(1);
        let fd = guest::open(c"data/big", O_RDWR) as u64;
        let page = map(fd, PROT_READ | PROT_WRITE);
        let first = unsafe { page.read_volatile() };
        unsafe { page.write_volatile(first + 1) };
        guest::exit(0);
    }
    println!("written with RAM full: status {:#x}", guest::wait(child));
    fill_ram(b'y');
    let mut got = [0u8; 4];
    pread(guest::open(c"data/big", O_RDONLY) as u64, &mut got, 0);
    println!("then read: {:?}", core::str::from_utf8(&got));
    0
}
