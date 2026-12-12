//! Writing the file system: create, write, append, truncate, mkdir,
//! rename, unlink, rmdir, chdir, dup sharing the file offset, the
//! directory's time, and shared mappings. Works in a fresh directory under the test fixture, so it runs
//! natively too.

#![no_std]
#![no_main]

use guest::errno::*;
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
    // A path with no last name to make: ".", "..", and "/" are there
    // (EEXIST), "" names nothing (ENOENT); for each call that makes one.
    for path in [c"data/w/.", c"data/w/..", c"/", c""] {
        let p = path.as_ptr() as u64;
        let (cwd, hello) = (AT_FDCWD as u64, c"data/hello.txt".as_ptr() as u64);
        let made = [
            at(__NR_mkdirat, path, 0o755),
            syscall3(__NR_symlinkat, hello, cwd, p),
            guest::syscall6(__NR_linkat, cwd, hello, cwd, p, 0, 0),
            syscall4(__NR_mknodat, cwd, p, (S_IFIFO | 0o644) as u64, 0),
        ];
        println!("make {path:?}: mkdir, symlink, link, mknod {:?}", made.map(|r| -r));
    }
    let new = |path: &core::ffi::CStr, flags: u32| {
        syscall4(__NR_openat, AT_FDCWD as u64, path.as_ptr() as u64, flags as u64, 0o644) as u64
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
    println!("excl: {}", -(new(c"data/w/a.txt", O_CREAT | O_EXCL | O_WRONLY) as i64));
    // O_CREAT through a dangling symlink makes its target (Django's
    // FileSystemStorage saves so, retrying while EEXIST: django-16493);
    // with O_EXCL the link's name is taken.
    let symlink = |target: &core::ffi::CStr, path: &core::ffi::CStr| {
        syscall3(__NR_symlinkat, target.as_ptr() as u64, AT_FDCWD as u64, path.as_ptr() as u64)
    };
    symlink(c"target.txt", c"data/w/dangling");
    let excl = new(c"data/w/dangling", O_CREAT | O_EXCL | O_WRONLY) as i64;
    println!("excl through a dangling symlink: EEXIST {}", -excl == EEXIST as i64);
    let fd = new(c"data/w/dangling", O_CREAT | O_WRONLY);
    println!("through a dangling symlink: write {}", guest::write(fd, b"made"));
    guest::close(fd);
    // Unlinking the link, now to a file, leaves the file.
    at(__NR_unlinkat, c"data/w/dangling", 0);
    show(c"data/w/target.txt");
    at(__NR_unlinkat, c"data/w/target.txt", 0);
    // Through a chain of dangling links, the last into a directory: the
    // file is made there; with O_NOFOLLOW the link is the file (ELOOP),
    // and nothing is made.
    at(__NR_mkdirat, c"data/w/t", 0o755);
    symlink(c"d2", c"data/w/d1");
    symlink(c"t/f", c"data/w/d2");
    let nofollow = new(c"data/w/d1", O_CREAT | O_WRONLY | O_NOFOLLOW) as i64;
    let made = guest::open(c"data/w/t/f", O_RDONLY);
    println!("O_NOFOLLOW: ELOOP {}, made nothing {}", -nofollow == ELOOP as i64, made < 0);
    let fd = new(c"data/w/d1", O_CREAT | O_WRONLY);
    guest::write(fd, b"chain");
    guest::close(fd);
    show(c"data/w/t/f");
    for path in [c"data/w/d1", c"data/w/d2", c"data/w/t/f"] {
        at(__NR_unlinkat, path, 0);
    }
    at(__NR_unlinkat, c"data/w/t", AT_REMOVEDIR as u64);
    // With O_PATH too, the link itself opens (glibc 2.35's fchmodat with
    // AT_SYMLINK_NOFOLLOW: GNU tar -x).
    symlink(c"a.txt", c"data/w/l");
    let fd = new(c"data/w/l", O_PATH | O_NOFOLLOW);
    let mut st: stat = unsafe { core::mem::zeroed() };
    let ptr = &mut st as *mut stat as u64;
    let ok = syscall4(__NR_newfstatat, fd, c"".as_ptr() as u64, ptr, AT_EMPTY_PATH as u64) == 0;
    println!("O_PATH | O_NOFOLLOW: a link {}", ok && st.st_mode & S_IFMT == S_IFLNK);
    guest::close(fd);
    at(__NR_unlinkat, c"data/w/l", 0);
    // With O_CREAT a trailing slash is a directory's, there or not (EISDIR).
    let slashed = [c"data/w/a.txt/", c"data/w/none/"].map(|p| -(new(p, O_CREAT | O_WRONLY) as i64));
    println!("O_CREAT with a trailing slash: {slashed:?}");
    // creat: open with O_CREAT | O_WRONLY | O_TRUNC (GNU tar makes its
    // archive so), here over a.txt, emptying it.
    let fd = syscall3(__NR_creat, c"data/w/a.txt".as_ptr() as u64, 0o644, 0);
    println!("creat: {}", fd >= 0);
    guest::close(fd as u64);
    show(c"data/w/a.txt");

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

    // renameat2: RENAME_NOREPLACE keeps an existing target (uv installs
    // so).
    let fd = new(c"data/w/x.txt", O_CREAT | O_WRONLY);
    guest::write(fd, b"x");
    guest::close(fd);
    let rename2 = |old: &core::ffi::CStr, new: &core::ffi::CStr, flags: u32| {
        let (at, o, n) = (AT_FDCWD as u64, old.as_ptr() as u64, new.as_ptr() as u64);
        guest::syscall6(__NR_renameat2, at, o, at, n, flags as u64, 0)
    };
    let kept = rename2(c"data/w/x.txt", c"data/w/b.txt", RENAME_NOREPLACE);
    println!("noreplace: EEXIST {}", -kept == EEXIST as i64);
    at(__NR_unlinkat, c"data/w/x.txt", 0);
    // A directory can't move under itself.
    at(__NR_mkdirat, c"data/w/d", 0o755);
    at(__NR_mkdirat, c"data/w/d/e", 0o755);
    let under = rename2(c"data/w/d", c"data/w/d/e/f", 0);
    println!("under itself: EINVAL {}", -under == EINVAL as i64);
    // A directory moved: its ".." is where it went.
    rename2(c"data/w/d/e", c"data/w/e", 0);
    let ino = |path| guest::stat(path, 0).map(|st| st.st_ino);
    println!("moved: .. is its new parent {}", ino(c"data/w/e/..") == ino(c"data/w"));
    rename2(c"data/w/e", c"data/w/d/e", 0);
    at(__NR_unlinkat, c"data/w/d/e", AT_REMOVEDIR as u64);
    at(__NR_unlinkat, c"data/w/d", AT_REMOVEDIR as u64);

    // A hard link: two names, one file.
    let link = guest::syscall6(
        __NR_linkat,
        AT_FDCWD as u64,
        c"data/w/b.txt".as_ptr() as u64,
        AT_FDCWD as u64,
        c"data/w/c.txt".as_ptr() as u64,
        0,
        0,
    );
    let nlink = guest::stat(c"data/w/c.txt", 0).map(|st| st.st_nlink);
    println!("link: {link}, links: {nlink:?}");
    // RENAME_NOREPLACE onto another name of the same file, or its own.
    let same = [c"data/w/c.txt", c"data/w/b.txt"]
        .map(|to| -rename2(c"data/w/b.txt", to, RENAME_NOREPLACE));
    println!("noreplace onto the same file: {same:?}");
    at(__NR_unlinkat, c"data/w/c.txt", 0);
    println!("links after unlink: {:?}", guest::stat(c"data/w/b.txt", 0).map(|st| st.st_nlink));

    // Linking and renaming change the directory, and so its time (make
    // and git look at it): after a while, each moves it on.
    let mtime = || guest::stat(c"data/w", 0).map(|st| (st.st_mtime, st.st_mtime_nsec)).unwrap();
    let changes = |change: &dyn Fn() -> i64| {
        let before = mtime();
        let twenty_ms = [0u64, 20_000_000];
        syscall3(__NR_nanosleep, twenty_ms.as_ptr() as u64, 0, 0);
        change() == 0 && mtime() > before
    };
    let (at_cwd, b, l) = (AT_FDCWD as u64, c"data/w/b.txt".as_ptr() as u64, c"data/w/l.txt");
    let link =
        changes(&|| guest::syscall6(__NR_linkat, at_cwd, b, at_cwd, l.as_ptr() as u64, 0, 0));
    let rename = changes(&|| rename2(l, c"data/w/m.txt", 0));
    println!("the directory's time moves: link {link}, rename {rename}");
    at(__NR_unlinkat, c"data/w/m.txt", 0);

    // A write to a shared mapping reaches the file; one to a private
    // mapping does not, even after a read mapped the file's page. (The file
    // has a byte: past its end, Linux's write would be SIGBUS.)
    let fd = new(c"data/w/b.txt", O_RDWR);
    guest::write(fd, b"x");
    for (flags, byte) in [(MAP_SHARED, 0), (MAP_PRIVATE, 1)] {
        let prot = (PROT_READ | PROT_WRITE) as u64;
        let p = guest::syscall6(__NR_mmap, 0, 4096, prot, flags as u64, fd, 0) as *mut u8;
        unsafe { p.add(byte).read_volatile() };
        unsafe { p.add(byte).write(b'M') };
        syscall3(__NR_munmap, p as u64, 4096, 0);
    }
    guest::close(fd);
    show(c"data/w/b.txt");

    // A write across a page boundary, and one past the end, which leaves
    // zeros between; shrinking and growing again reads zeros past the cut.
    let fd = new(c"data/w/p.bin", O_CREAT | O_RDWR);
    syscall4(__NR_pwrite64, fd, b"ab".as_ptr() as u64, 2, 4095);
    syscall4(__NR_pwrite64, fd, b"c".as_ptr() as u64, 1, 10000);
    let mut buf = [0u8; 10002];
    let nonzero = |b: &[u8]| b.iter().filter(|&&x| x != 0).count();
    let n = syscall4(__NR_pread64, fd, buf.as_mut_ptr() as u64, 10002, 0);
    println!("pages: read {n}, {:?}, {} nonzero", &buf[4095..4097], nonzero(&buf));
    // A page never written, between two that are, reads as zeros.
    syscall4(__NR_pwrite64, fd, b"d".as_ptr() as u64, 1, 5 * 4096);
    let n = syscall4(__NR_pread64, fd, buf.as_mut_ptr() as u64, 4096, 4 * 4096);
    println!("hole: read {n}, {} nonzero", nonzero(&buf[..n as usize]));
    for (cut, grow) in [(4096, 8192), (4000, 8192)] {
        syscall3(__NR_ftruncate, fd, cut, 0);
        syscall3(__NR_ftruncate, fd, grow, 0);
        let n = syscall4(__NR_pread64, fd, buf.as_mut_ptr() as u64, 10002, 0);
        println!("cut at {cut}, grown: read {n}, {} nonzero", nonzero(&buf[..n as usize]));
    }
    guest::close(fd);
    at(__NR_unlinkat, c"data/w/p.bin", 0);
    // A deleted file's page, reused by the next file, reads as zeros.
    let fd = new(c"data/w/old.bin", O_CREAT | O_WRONLY);
    guest::write(fd, &[b'a'; 4096]);
    guest::close(fd);
    at(__NR_unlinkat, c"data/w/old.bin", 0);
    let fd = new(c"data/w/new.bin", O_CREAT | O_RDWR);
    guest::write(fd, b"x");
    syscall3(__NR_ftruncate, fd, 4096, 0);
    let n = syscall4(__NR_pread64, fd, buf.as_mut_ptr() as u64, 4096, 0);
    println!("reused page: read {n}, {} nonzero", nonzero(&buf[..n as usize]));
    guest::close(fd);
    at(__NR_unlinkat, c"data/w/new.bin", 0);
    // A whole page written from a mapping of that same page, a hole of the
    // file, writes its zeros, not a deleted file's bytes.
    let fd = new(c"data/w/old.bin", O_CREAT | O_WRONLY);
    guest::write(fd, &[b'a'; 4096]);
    guest::close(fd);
    at(__NR_unlinkat, c"data/w/old.bin", 0);
    let fd = new(c"data/w/self.bin", O_CREAT | O_RDWR);
    syscall3(__NR_ftruncate, fd, 4096, 0);
    let p = guest::syscall6(__NR_mmap, 0, 4096, PROT_READ as u64, MAP_SHARED as u64, fd, 0) as u64;
    let wrote = syscall4(__NR_pwrite64, fd, p, 4096, 0);
    let n = syscall4(__NR_pread64, fd, buf.as_mut_ptr() as u64, 4096, 0);
    println!("from its own hole: wrote {wrote}, read {n}, {} nonzero", nonzero(&buf[..4096]));
    syscall3(__NR_munmap, p, 4096, 0);
    guest::close(fd);
    at(__NR_unlinkat, c"data/w/self.bin", 0);

    // preadv and pwritev: readv and writev at a position, the file's own
    // not moved; their -2 forms so with no flags (stress-ng's hdd).
    let fd = new(c"data/w/v.bin", O_CREAT | O_RDWR);
    let out = [b"abc".as_ptr() as u64, 3, b"de".as_ptr() as u64, 2];
    let wrote = guest::syscall6(__NR_pwritev, fd, out.as_ptr() as u64, 2, 5, 0, 0);
    let wrote2 = guest::syscall6(__NR_pwritev2, fd, out.as_ptr() as u64, 2, 20, 0, 0);
    let (mut x, mut y) = ([0u8; 4], [0u8; 4]);
    let into = [x.as_mut_ptr() as u64, 4, y.as_mut_ptr() as u64, 4];
    let read = guest::syscall6(__NR_preadv, fd, into.as_ptr() as u64, 2, 4, 0, 0);
    println!("pwritev {wrote}, pwritev2 {wrote2}; preadv {read}: {x:?} {y:?}");
    let read2 = guest::syscall6(__NR_preadv2, fd, into.as_ptr() as u64, 2, 19, 0, 0);
    let pos = syscall3(__NR_lseek, fd, 0, SEEK_CUR as u64);
    println!("preadv2 {read2}: {x:?} {y:?}; position {pos}");
    guest::close(fd);
    at(__NR_unlinkat, c"data/w/v.bin", 0);

    // A file from the image, cut and grown, then emptied by O_TRUNC.
    let fd = new(c"data/sub/inner.txt", O_RDWR);
    syscall3(__NR_ftruncate, fd, 2, 0);
    syscall3(__NR_ftruncate, fd, 4, 0);
    guest::close(fd);
    show(c"data/sub/inner.txt");
    let fd = new(c"data/sub/inner.txt", O_WRONLY | O_TRUNC);
    guest::write(fd, b"x");
    guest::close(fd);
    show(c"data/sub/inner.txt");
    // truncate(2), by path: a file of the image's, one made, through a
    // symlink to it too; a directory's EISDIR, a missing one's ENOENT
    // (stress-ng's hdd).
    let truncate =
        |path: &core::ffi::CStr, len| -syscall3(__NR_truncate, path.as_ptr() as u64, len, 0);
    println!("truncate an image file: {}", truncate(c"data/sub/inner.txt", 3));
    show(c"data/sub/inner.txt");
    symlink(c"b.txt", c"data/w/lb");
    println!("truncate through a symlink: {}", truncate(c"data/w/lb", 2));
    show(c"data/w/b.txt");
    at(__NR_unlinkat, c"data/w/lb", 0);
    let (dir, none) = (truncate(c"data/w", 0), truncate(c"data/w/none", 0));
    println!(
        "truncate: a directory EISDIR {}, missing ENOENT {}",
        dir == EISDIR as i64,
        none == ENOENT as i64
    );

    // mknod of a regular file, or of type 0, makes an empty regular file
    // (Python's os.mknod(path) asks so, its default mode 0o600).
    for (path, ty) in [(c"data/w/node", S_IFREG), (c"data/w/node0", 0)] {
        let made =
            syscall4(__NR_mknodat, AT_FDCWD as u64, path.as_ptr() as u64, (ty | 0o600) as u64, 0);
        let st = guest::stat(path, 0).map(|st| (st.st_mode & S_IFMT == S_IFREG, st.st_size));
        println!("mknod of type {ty:#o}: {made}, a regular file of {st:?}");
        at(__NR_unlinkat, path, 0);
    }

    // Relative paths after chdir.
    println!("chdir: {}", syscall3(__NR_chdir, c"data/w".as_ptr() as u64, 0, 0));
    show(c"b.txt");
    println!("rmdir non-empty: {}", -at(__NR_unlinkat, c".", AT_REMOVEDIR as u64));
    println!("unlink: {}", at(__NR_unlinkat, c"b.txt", 0));
    syscall3(__NR_chdir, c"..".as_ptr() as u64, 0, 0);
    println!("rmdir: {}", at(__NR_unlinkat, c"w", AT_REMOVEDIR as u64));
    println!("gone: {}", -guest::open(c"w", O_RDONLY));

    // A removed directory, as cwd: its link count 0, and no name made in
    // it (a file, a directory, a link, a rename into it), each ENOENT.
    at(__NR_mkdirat, c"gone", 0o755);
    let fd = new(c"kept", O_CREAT | O_WRONLY);
    guest::close(fd);
    syscall3(__NR_chdir, c"gone".as_ptr() as u64, 0, 0);
    at(__NR_unlinkat, c"../gone", AT_REMOVEDIR as u64);
    let nlink = guest::stat(c".", 0).map(|st| st.st_nlink);
    let made = -guest::open(c"f", O_CREAT | O_WRONLY);
    let dir = -at(__NR_mkdirat, c"d", 0o755);
    let (kept, f) = (c"../kept".as_ptr() as u64, c"f".as_ptr() as u64);
    let linked = -guest::syscall6(__NR_linkat, AT_FDCWD as u64, kept, AT_FDCWD as u64, f, 0, 0);
    let moved = -guest::syscall6(__NR_renameat, AT_FDCWD as u64, kept, AT_FDCWD as u64, f, 0, 0);
    println!(
        "removed cwd: nlink {nlink:?}, create {made}, mkdir {dir}, link {linked}, rename {moved}"
    );
    syscall3(__NR_chdir, c"..".as_ptr() as u64, 0, 0);
    at(__NR_unlinkat, c"kept", 0);
    0
}
