//! The path an open file or a running program reads as (/proc/self/fd/N,
//! /proc/self/exe, /proc/self/maps): the name it was opened or run by, though
//! another name of the same file is held (conda's packages are hard links
//! into its pkgs/); "<path> (deleted)" once that name is gone; the new path
//! once a directory above it is renamed. Paths print from the fixture's
//! data/ on (natively, the fixture's directory comes before it).

#![no_std]
#![no_main]

use core::ffi::CStr;
use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

/// From "data/" on.
fn tail(link: &[u8]) -> &str {
    let link = core::str::from_utf8(link).unwrap();
    link.rfind("/data/").map_or(link, |at| &link[at + 1..])
}

/// Where the link at `path` points, from "data/" on.
fn link<'a>(path: &CStr, buf: &'a mut [u8; 512]) -> &'a str {
    let (at, to) = (AT_FDCWD as u64, buf.as_mut_ptr() as u64);
    let n = guest::syscall4(__NR_readlinkat, at, path.as_ptr() as u64, to, buf.len() as u64);
    tail(&buf[..n.max(0) as usize])
}

/// What fd `fd` links to, after `label`.
fn named(label: &str, fd: i64) {
    let mut buf = [0u8; 512];
    println!("{label}: {}", link(guest::path!("/proc/self/fd/{fd}").cstr(), &mut buf));
}

fn at(nr: u32, path: &CStr, arg: u64) -> i64 {
    syscall3(nr, AT_FDCWD as u64, path.as_ptr() as u64, arg)
}

fn two(nr: u32, from: &CStr, to: &CStr) -> i64 {
    let (from, to) = (from.as_ptr() as u64, to.as_ptr() as u64);
    guest::syscall6(nr, AT_FDCWD as u64, from, AT_FDCWD as u64, to, 0, 0)
}

fn create(path: &CStr, mode: u64) -> u64 {
    let flags = (O_WRONLY | O_CREAT | O_TRUNC) as u64;
    guest::syscall4(__NR_openat, AT_FDCWD as u64, path.as_ptr() as u64, flags, mode) as u64
}

/// Run as `prog exe`: the program's own path, by /proc/self/exe and by
/// its first mapping in /proc/self/maps.
fn exe() -> u64 {
    let mut buf = [0u8; 512];
    println!("exe: {}", link(c"/proc/self/exe", &mut buf));
    let maps = guest::open(c"/proc/self/maps", O_RDONLY) as u64;
    let mut text = [0u8; 4096];
    let n = guest::read(maps, &mut text).max(0) as usize;
    let text = core::str::from_utf8(&text[..n]).unwrap();
    let line = text.lines().next().unwrap_or("");
    println!("mapped: {}", tail(&line.as_bytes()[line.find('/').unwrap_or(0)..]));
    0
}

/// Run `path` as `prog exe`, and wait for it.
fn run(path: &CStr) {
    if guest::fork() == 0 {
        let argv = [path.as_ptr(), c"exe".as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        syscall3(__NR_execve, path.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64);
        guest::exit(1);
    }
    guest::wait(-1);
}

fn main() -> u64 {
    if guest::args().nth(1).is_some() {
        return exe();
    }
    // An image file's two names (one dinode), each opened while the other
    // is held, either way round.
    let one = guest::open(c"data/one", O_RDONLY);
    let two_ = guest::open(c"data/two", O_RDONLY);
    named("one, then two: one", one);
    named("one, then two: two", two_);
    guest::close(one as u64);
    guest::close(two_ as u64);
    let two_ = guest::open(c"data/two", O_RDONLY);
    let one = guest::open(c"data/one", O_RDONLY);
    named("two, then one: two", two_);
    named("two, then one: one", one);
    guest::close(one as u64);
    guest::close(two_ as u64);

    // A second name made here, in another directory.
    println!("link: {}", two(__NR_linkat, c"data/hello.txt", c"data/sub/hi"));
    let first = guest::open(c"data/hello.txt", O_RDONLY);
    let second = guest::open(c"data/sub/hi", O_RDONLY);
    named("hello.txt", first);
    named("sub/hi", second);
    guest::close(first as u64);
    guest::close(second as u64);

    // A copy of this program, given a second name in another directory,
    // run by each name while the other is open.
    let me = guest::open(guest::args().next().unwrap(), O_RDONLY) as u64;
    let copy = create(c"data/e", 0o755);
    let mut buf = [0u8; 4096];
    loop {
        let n = guest::read(me, &mut buf);
        if n <= 0 {
            break;
        }
        guest::write(copy, &buf[..n as usize]);
    }
    guest::close(copy);
    guest::close(me);
    two(__NR_linkat, c"data/e", c"data/sub/e2");
    let held = guest::open(c"data/sub/e2", O_RDONLY);
    run(c"data/e");
    guest::close(held as u64);
    let held = guest::open(c"data/e", O_RDONLY);
    run(c"data/sub/e2");
    guest::close(held as u64);

    // Names gone, the files still open: a file made here, and an image's.
    let made = create(c"data/gone", 0o644);
    at(__NR_unlinkat, c"data/gone", 0);
    let image = guest::open(c"data/big2", O_RDONLY);
    at(__NR_unlinkat, c"data/big2", 0);
    named("unlinked, made here", made as i64);
    named("unlinked, the image's", image);
    guest::close(made);
    guest::close(image as u64);

    // A directory above an open file renamed: a directory made here, and
    // an image's.
    at(__NR_mkdirat, c"data/d", 0o755);
    let made = create(c"data/d/f", 0o644);
    let image = guest::open(c"data/sub/inner.txt", O_RDONLY);
    two(__NR_renameat, c"data/d", c"data/d2");
    two(__NR_renameat, c"data/sub", c"data/sub2");
    named("renamed above, made here", made as i64);
    named("renamed above, the image's", image);
    0
}
