//! openat2 as GNU tar 1.35 extracts with it: RESOLVE_BENEATH keeps a path
//! beneath its dirfd, refusing with EXDEV one that leaves by "..", by an
//! absolute path, or by a symlink, and open_how's own errors.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

/// openat2 with an open_how of `flags`, `mode`, and `resolve`; the fd or
/// -errno.
fn open2(dirfd: u64, path: &core::ffi::CStr, flags: u32, mode: u64, resolve: u32) -> i64 {
    let how = open_how { flags: flags as u64, mode, resolve: resolve as u64 };
    open_how_sized(dirfd, path, &how, size_of::<open_how>() as u64)
}

fn open_how_sized(dirfd: u64, path: &core::ffi::CStr, how: &open_how, size: u64) -> i64 {
    let at = how as *const open_how as u64;
    syscall4(__NR_openat2, dirfd, path.as_ptr() as u64, at, size)
}

/// Whether `fd` opened, and its first bytes if it did; else its errno.
fn shown(fd: i64) -> i64 {
    if fd < 0 {
        return fd;
    }
    let mut buf = [0u8; 5];
    guest::read(fd as u64, &mut buf);
    guest::close(fd as u64);
    buf[0] as i64
}

fn main() -> u64 {
    let cwd = AT_FDCWD as u64;
    println!("plain: {}", shown(open2(cwd, c"data/hello.txt", O_RDONLY, 0, 0)));
    let data = guest::open(c"data", O_RDONLY | O_DIRECTORY) as u64;
    let beneath = |path, flags, mode| shown(open2(data, path, flags, mode, RESOLVE_BENEATH));
    println!("beneath: {}", beneath(c"hello.txt", O_RDONLY, 0));
    println!("through a symlink beneath: {}", beneath(c"link", O_RDONLY, 0));
    println!("down and up: {}", beneath(c"sub/../hello.txt", O_RDONLY, 0));
    println!("its own dot: {}", beneath(c".", O_RDONLY | O_DIRECTORY, 0));
    println!("up and back: {}", beneath(c"../data/hello.txt", O_RDONLY, 0));
    println!("down and out: {}", beneath(c"sub/../../data/hello.txt", O_RDONLY, 0));
    println!("absolute: {}", beneath(c"/data/hello.txt", O_RDONLY, 0));
    let symlink = |target: &core::ffi::CStr, name: &core::ffi::CStr| {
        syscall3(__NR_symlinkat, target.as_ptr() as u64, data, name.as_ptr() as u64)
    };
    symlink(c"/data/hello.txt", c"absolute");
    symlink(c"../data/hello.txt", c"up");
    println!("an absolute symlink: {}", beneath(c"absolute", O_RDONLY, 0));
    println!("a symlink up: {}", beneath(c"up", O_RDONLY, 0));
    println!("from cwd, the same: {}", shown(open2(cwd, c"data/up", O_RDONLY, 0, 0)));
    let from_cwd = shown(open2(cwd, c"data/up", O_RDONLY, 0, RESOLVE_BENEATH));
    println!("from cwd, beneath: {from_cwd}");
    // A /proc magic link leads anywhere: beneath /proc/self/fd, fd `data`.
    let fds = guest::open(c"/proc/self/fd", O_RDONLY | O_DIRECTORY) as u64;
    let name = [b'0' + data as u8, 0]; // a low fd, one digit
    let name = core::ffi::CStr::from_bytes_with_nul(&name).unwrap();
    let magic = open2(fds, name, O_RDONLY | O_DIRECTORY, 0, RESOLVE_BENEATH);
    println!("a /proc magic link: {}", magic.min(0));
    let made = beneath(c"made", O_CREAT | O_WRONLY | O_EXCL, 0o644);
    println!("made beneath: {}", made >= 0);
    println!("made above: {}", beneath(c"../made", O_CREAT | O_WRONLY, 0o644));
    for name in [c"absolute", c"up", c"made"] {
        syscall3(__NR_unlinkat, data, name.as_ptr() as u64, 0);
    }
    // open_how's own errors.
    let hello = c"data/hello.txt";
    println!("mode without O_CREAT: {}", open2(cwd, hello, O_RDONLY, 0o644, 0));
    let wide = open_how { flags: 1 << 40, mode: 0, resolve: 0 };
    println!("flags past 32 bits: {}", open_how_sized(cwd, hello, &wide, 24));
    println!("an unknown resolve flag: {}", open2(cwd, hello, O_RDONLY, 0, 1 << 20));
    let how = open_how { flags: O_RDONLY as u64, mode: 0, resolve: 0 };
    println!("open_how too short: {}", open_how_sized(cwd, hello, &how, 16));
    0
}
