//! Paths as /proc/self/exe and /proc/self/fd/N name them, through hard
//! links, `./`, and renamed directories, plus trailing slashes and long
//! paths. Paths print from the fixture's data/ on.

#![no_std]
#![no_main]

use core::ffi::CStr;
use guest::linux::*;
use guest::{at, println, syscall3, two};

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

fn create(path: &CStr, mode: u64) -> u64 {
    let flags = (O_WRONLY | O_CREAT | O_TRUNC) as u64;
    guest::syscall4(__NR_openat, AT_FDCWD as u64, path.as_ptr() as u64, flags, mode) as u64
}

/// Run as `paths exe`: the program's own path, by /proc/self/exe.
fn exe() -> u64 {
    let mut buf = [0u8; 512];
    println!("exe: {}", link(c"/proc/self/exe", &mut buf));
    0
}

/// Run `path` as `paths exe`, and wait for it.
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
    syscall3(__NR_chdir, c"data".as_ptr() as u64, 0, 0);
    run(c"./e");
    syscall3(__NR_chdir, c"..".as_ptr() as u64, 0, 0);

    // A directory above an open file renamed: a directory made here, and
    // an image's.
    at(__NR_mkdirat, c"data/d", 0o755);
    let made = create(c"data/d/f", 0o644);
    let image = guest::open(c"data/sub/inner.txt", O_RDONLY);
    two(__NR_renameat, c"data/d", c"data/d2");
    two(__NR_renameat, c"data/sub", c"data/sub2");
    named("renamed above, made here", made as i64);
    named("renamed above, the image's", image);

    // A trailing slash names a directory: a file's name, or a link's to
    // a directory, with one is ENOTDIR to unlink, rmdir, and rename (to
    // or from), and stays; open of a directory with O_CREAT is EISDIR.
    guest::close(create(c"data/slashed", 0o644));
    let to = c"d2".as_ptr() as u64;
    guest::syscall3(__NR_symlinkat, to, AT_FDCWD as u64, c"data/dlink".as_ptr() as u64);
    let unlinked = at(__NR_unlinkat, c"data/slashed/", 0);
    let link_unlinked = at(__NR_unlinkat, c"data/dlink/", 0);
    let link_removed = at(__NR_unlinkat, c"data/dlink/", AT_REMOVEDIR as u64);
    let renamed_to = two(__NR_renameat, c"data/slashed", c"data/moved/");
    let renamed_from = two(__NR_renameat, c"data/slashed/", c"data/moved");
    let stays = [c"data/slashed", c"data/dlink"].map(|p| at(__NR_faccessat, p, 0));
    println!(
        "a trailing slash: unlink {unlinked}, of the link {link_unlinked} \
        (rmdir {link_removed}), rename to {renamed_to}, from {renamed_from}; stay {stays:?}"
    );
    let flags = (O_RDONLY | O_CREAT) as u64;
    let opened =
        guest::syscall4(__NR_openat, AT_FDCWD as u64, c"data/d2".as_ptr() as u64, flags, 0);
    println!("a directory opened with O_CREAT: {opened}");
    // A path of PATH_MAX bytes from an odd address, read a word at a
    // time: its NUL, just past, is in the last word read, and the path is
    // still too long, ENAMETOOLONG; a byte shorter, it is found.
    let mut words = [u64::from_ne_bytes([b'/'; 8]); 514];
    // SAFETY: the words' bytes, as bytes.
    let bytes =
        unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), 514 * 8) };
    let path = &mut bytes[1..];
    path[4096] = 0;
    let long = syscall3(__NR_faccessat, AT_FDCWD as u64, path.as_ptr() as u64, F_OK as u64);
    path[4095] = 0;
    let short = syscall3(__NR_faccessat, AT_FDCWD as u64, path.as_ptr() as u64, F_OK as u64);
    println!("a path of PATH_MAX bytes: {long}; of PATH_MAX less one: {short}");
    // faccessat has no flags: its fourth register, set here, is ignored.
    let data = c"data".as_ptr() as u64;
    let fourth = guest::syscall4(__NR_faccessat, AT_FDCWD as u64, data, F_OK as u64, u64::MAX);
    println!("faccessat with its fourth register set: {fourth}");

    // A thread's directory under /proc/self/task is in no directory of the
    // tree: no name goes in it (ENOENT), nor is one moved there (EXDEV).
    let tid = syscall3(__NR_gettid, 0, 0, 0);
    let made = at(__NR_mkdirat, guest::path!("/proc/self/task/{tid}/x").cstr(), 0o755);
    let target = c"a".as_ptr() as u64;
    let link = guest::path!("/proc/self/task/{tid}/y");
    let linked = syscall3(__NR_symlinkat, target, AT_FDCWD as u64, link.cstr().as_ptr() as u64);
    let moved = two(__NR_renameat, c"data/sub2", guest::path!("/proc/self/task/{tid}/z").cstr());
    let left = guest::stat(c"data/sub2/inner.txt", 0).is_ok();
    println!("into a thread's directory: mkdir {made}, symlink {linked}, rename {moved} ({left})");

    // 20,000 directories deep: getcwd's path, past PATH_MAX and the
    // buffer, fails (Linux's ENAMETOOLONG, ERANGE here).
    let mut buf = [0u8; 8192];
    let mut cwd = [0i64; 2];
    for depth in 1..=20_000 {
        at(__NR_mkdirat, c"a", 0o755);
        guest::syscall3(__NR_chdir, c"a".as_ptr() as u64, 0, 0);
        if depth == 1000 || depth == 20_000 {
            let n = guest::syscall3(__NR_getcwd, buf.as_mut_ptr() as u64, buf.len() as u64, 0);
            cwd[(depth == 20_000) as usize] = n;
        }
    }
    println!("getcwd 1,000 deep: {}; 20,000 deep fails: {}", cwd[0] > 0, cwd[1] < 0);
    // Removed again, a level at a time (the host's test removes its
    // fixture with a call a level).
    for _ in 0..20_000 {
        guest::syscall3(__NR_chdir, c"..".as_ptr() as u64, 0, 0);
        at(__NR_unlinkat, c"a", AT_REMOVEDIR as u64);
    }
    0
}
