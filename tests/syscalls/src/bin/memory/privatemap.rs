//! A MAP_PRIVATE mapping of an image file reads the file as it is: a page
//! not faulted yet shows a write made after the mmap, as on Linux. VM
//! only, with `ram`: reading a changed image file through such a mapping
//! takes no RAM, its pages mapped from the image.

use guest::linux::*;
use guest::{println, syscall4, syscall6};

const PAGE: u64 = 4096;
/// The whole pages of data/big (64 pages and some).
const PAGES: u64 = 64;

fn map_private(fd: u64) -> *const u8 {
    let (len, prot, flags) = (PAGES * PAGE, PROT_READ as u64, MAP_PRIVATE as u64);
    syscall6(__NR_mmap, 0, len, prot, flags, fd, 0) as *const u8
}

fn pwrite(fd: u64, bytes: &[u8], off: u64) {
    syscall4(__NR_pwrite64, fd, bytes.as_ptr() as u64, bytes.len() as u64, off);
}

pub fn run() -> u64 {
    if guest::args().nth(1) == Some(c"ram") {
        return ram();
    }
    let fd = guest::open(c"data/big", O_RDWR) as u64;
    let p = map_private(fd);
    let first = unsafe { p.read_volatile() } as char;
    pwrite(fd, b"new", 40 * PAGE);
    let later = unsafe { core::slice::from_raw_parts(p.add(40 * PAGE as usize), 3) };
    let later = core::str::from_utf8(later);
    println!("read first: {first:?}; a page read after a write to it: {later:?}");
    0
}

/// MemFree of /proc/meminfo, in kB.
fn mem_free() -> u64 {
    let mut buf = [0u8; 1024];
    let text = guest::read_file(c"/proc/meminfo", &mut buf).unwrap();
    let text = core::str::from_utf8(text).unwrap();
    let line = text.lines().find(|l| l.starts_with("MemFree:")).unwrap();
    let number = line["MemFree:".len()..].trim().strip_suffix(" kB").unwrap();
    number.trim().parse().unwrap()
}

fn ram() -> u64 {
    let fd = guest::open(c"data/big2", O_RDWR) as u64;
    pwrite(fd, b"y", 0);
    let before = mem_free();
    let p = map_private(fd);
    let mut ys = 0;
    for page in 0..PAGES {
        ys += u64::from(unsafe { p.add((page * PAGE) as usize).read_volatile() } == b'y');
    }
    let taken = before.saturating_sub(mem_free());
    // A page table or two, and the heap's: not the file's 256 KiB.
    let small = taken < 64;
    println!("pages read: {PAGES}, changed: {ys}, RAM taken under 64 kB: {small}");
    if !small {
        println!("taken: {taken} kB");
    }
    0
}
