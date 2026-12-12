//! Writing the file system: create, write, append, truncate, mkdir,
//! rename, unlink, rmdir, chdir, dup sharing the file offset, and shared
//! mappings. Works in a fresh directory under the test fixture, so it runs
//! natively too.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3, syscall4};

guest::entry!(main);

fn at(nr: u32, path: &core::ffi::CStr, arg: u64) -> i64 {
    syscall3(nr, AT_FDCWD as u64, path.as_ptr() as u64, arg)
}

fn read_all(path: &core::ffi::CStr) -> ([u8; 64], usize) {
    let mut buf = [0u8; 64];
    let fd = guest::open(path, O_RDONLY) as u64;
    let n = guest::read(fd, &mut buf) as usize;
    guest::close(fd);
    (buf, n)
}

fn show(path: &core::ffi::CStr) {
    let (buf, n) = read_all(path);
    println!("{path:?}: {:?}", core::str::from_utf8(&buf[..n]).unwrap());
}

fn main() -> u64 {
    println!("mkdir: {}", at(__NR_mkdirat, c"data/w", 0o755));
    println!("mkdir again: {}", at(__NR_mkdirat, c"data/w", 0o755));
    let new = |path: &core::ffi::CStr, flags: u32| {
        syscall4(
            __NR_openat,
            AT_FDCWD as u64,
            path.as_ptr() as u64,
            flags as u64,
            0o644,
        ) as u64
    };

    let fd = new(c"data/w/a.txt", O_CREAT | O_WRONLY | O_TRUNC);
    println!("write: {}", guest::write(fd, b"hello world\n"));
    guest::close(fd);
    show(c"data/w/a.txt");

    // A second write through a dup'd fd continues at the shared offset.
    let fd = new(c"data/w/a.txt", O_WRONLY);
    let fd2 = syscall3(__NR_dup, fd, 0, 0) as u64;
    guest::write(fd, b"HELLO");
    guest::write(fd2, b"_");
    guest::close(fd);
    guest::close(fd2);
    show(c"data/w/a.txt");

    let fd = new(c"data/w/a.txt", O_WRONLY | O_APPEND);
    guest::write(fd, b"more\n");
    syscall3(__NR_ftruncate, fd, 8, 0);
    guest::close(fd);
    show(c"data/w/a.txt");
    println!(
        "excl: {}",
        -(new(c"data/w/a.txt", O_CREAT | O_EXCL | O_WRONLY) as i64)
    );

    // Writing a fixture file copies it; the original stays readable.
    let fd = new(c"data/hello.txt", O_WRONLY);
    guest::write(fd, b"J");
    guest::close(fd);
    show(c"data/hello.txt");

    // Renaming replaces an existing file, as git does with lock files.
    let fd = new(c"data/w/b.txt", O_CREAT | O_WRONLY);
    guest::write(fd, b"replaced");
    guest::close(fd);
    let rename = syscall4(
        __NR_renameat,
        AT_FDCWD as u64,
        c"data/w/a.txt".as_ptr() as u64,
        AT_FDCWD as u64,
        c"data/w/b.txt".as_ptr() as u64,
    );
    println!("rename: {rename}");
    println!("old name: {}", -guest::open(c"data/w/a.txt", O_RDONLY));
    show(c"data/w/b.txt");

    // A hard link: two names, one file.
    let link = unsafe {
        guest::syscall6(
            __NR_linkat,
            AT_FDCWD as u64,
            c"data/w/b.txt".as_ptr() as u64,
            AT_FDCWD as u64,
            c"data/w/c.txt".as_ptr() as u64,
            0,
            0,
        )
    };
    let nlink = guest::stat(c"data/w/c.txt", 0).map(|st| st.st_nlink);
    println!("link: {link}, links: {nlink:?}");
    at(__NR_unlinkat, c"data/w/c.txt", 0);
    println!(
        "links after unlink: {:?}",
        guest::stat(c"data/w/b.txt", 0).map(|st| st.st_nlink)
    );

    // A write to a shared mapping reaches the file; one to a private
    // mapping does not.
    let fd = new(c"data/w/b.txt", O_RDWR);
    for (flags, byte) in [(MAP_SHARED, 0), (MAP_PRIVATE, 1)] {
        let prot = (PROT_READ | PROT_WRITE) as u64;
        let p = unsafe { guest::syscall6(__NR_mmap, 0, 4096, prot, flags as u64, fd, 0) };
        unsafe { (p as *mut u8).add(byte).write(b'M') };
        syscall3(__NR_munmap, p as u64, 4096, 0);
    }
    guest::close(fd);
    show(c"data/w/b.txt");

    // Relative paths after chdir.
    println!(
        "chdir: {}",
        syscall3(__NR_chdir, c"data/w".as_ptr() as u64, 0, 0)
    );
    show(c"b.txt");
    println!(
        "rmdir non-empty: {}",
        -at(__NR_unlinkat, c".", AT_REMOVEDIR as u64)
    );
    println!("unlink: {}", at(__NR_unlinkat, c"b.txt", 0));
    syscall3(__NR_chdir, c"..".as_ptr() as u64, 0, 0);
    println!("rmdir: {}", at(__NR_unlinkat, c"w", AT_REMOVEDIR as u64));
    println!("gone: {}", -guest::open(c"w", O_RDONLY));
    0
}
