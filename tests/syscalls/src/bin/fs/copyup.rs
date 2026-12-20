//! Image files changed in place.

use guest::linux::*;
use guest::{println, syscall3, syscall4, syscall6};

fn pread(fd: u64, buf: &mut [u8], off: u64) -> i64 {
    syscall4(__NR_pread64, fd, buf.as_mut_ptr() as u64, buf.len() as u64, off)
}

fn size(fd: u64) -> i64 {
    let mut st: stat = unsafe { core::mem::zeroed() };
    syscall3(__NR_fstat, fd, &raw mut st as u64, 0);
    st.st_size
}

fn map(fd: u64, len: u64, prot: u32) -> *mut u8 {
    syscall6(__NR_mmap, 0, len, prot as u64, MAP_SHARED as u64, fd, 0) as *mut u8
}

pub fn run() -> u64 {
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

    // Fault in an unchanged page after modifying its neighbor. A write
    // through the fd must still reach both mappings.
    let shared = map(rw, 8192, PROT_READ);
    let private = syscall6(__NR_mmap, 0, 8192, PROT_READ as u64, MAP_PRIVATE as u64, rw, 0) as *const u8;
    for p in [private, shared.cast_const()] {
        unsafe { p.add(4096).read_volatile() };
        unsafe { p.read_volatile() };
    }
    guest::write(rw, &[b'a'; 4096]);
    if unsafe { private.read_volatile() != b'a' || shared.read_volatile() != b'a' } {
        return 1;
    }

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
    let p = map(fd, 4096, PROT_READ | PROT_WRITE);
    let first = unsafe { p.read_volatile() };
    unsafe { p.write_volatile(b'I') };
    if guest::fork() == 0 {
        let q = map(guest::open(c"data/sub/inner.txt", O_RDONLY) as u64, 4096, PROT_READ);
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
    // First the latest second there is (taken, clamped).
    let late = [timespec { tv_sec: 0, tv_nsec: 0 }, timespec { tv_sec: i64::MAX, tv_nsec: 0 }];
    let late = syscall4(__NR_utimensat, AT_FDCWD as u64, d, late.as_ptr() as u64, 0);
    println!("utimensat of the latest second: {late}");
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
