//! Reading the file system: files, directories, symlinks, `..`, and errors.
//! Uses relative paths into the test fixture (see tests/syscalls/syscalls.rs), so
//! that it runs natively too.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;
use guest::println;

guest::entry!(main);

fn kind(mode: u32) -> &'static str {
    match mode & S_IFMT {
        S_IFREG => "file",
        S_IFDIR => "dir",
        S_IFLNK => "symlink",
        _ => "other",
    }
}

/// What /proc/self/fd/`fd` links to.
fn fd_link(fd: i64, target: &mut [u8]) -> &[u8] {
    let path = guest::path!("/proc/self/fd/{fd}");
    let path = path.cstr().as_ptr() as u64;
    let (buf, len) = (target.as_mut_ptr() as u64, target.len() as u64);
    let n = guest::syscall4(__NR_readlinkat, AT_FDCWD as u64, path, buf, len);
    &target[..n.max(0) as usize]
}

fn show_stat(path: &core::ffi::CStr, flags: u32) {
    match guest::stat(path, flags) {
        Ok(st) if st.st_mode & S_IFMT == S_IFDIR => println!("{path:?}: dir"),
        Ok(st) => {
            println!("{path:?}: {} {:o} size {}", kind(st.st_mode), st.st_mode & 0o7777, st.st_size)
        }
        Err(e) => println!("{path:?}: error {}", -e),
    }
}

/// In the VM only (Linux numbers its files its own way): how many more
/// inode numbers new files skip past a stat of a pipe's /proc/self/fd/N
/// than past one of /proc/self/fd, which the walk to it passes too.
fn inode_numbers() -> u64 {
    let made = |path: &core::ffi::CStr| {
        guest::syscall3(__NR_mkdirat, AT_FDCWD as u64, path.as_ptr() as u64, 0o755);
        guest::stat(path, 0).unwrap().st_ino
    };
    let (r, _) = guest::pipe(0);
    let a = made(c"n1");
    guest::stat(c"/proc/self/fd", 0).unwrap();
    let b = made(c"n2");
    guest::stat(guest::path!("/proc/self/fd/{r}").cstr(), 0).unwrap();
    let c = made(c"n3");
    let more = (c - b) - (b - a);
    println!("a pipe's /proc/self/fd/N takes {more} more; a new file's number its own: {}", a != b);
    // One counter numbers files and objects: a pipe made between two new
    // files takes the number between theirs.
    let (p, _) = guest::pipe(0);
    let d = made(c"n4");
    let mut st: stat = unsafe { core::mem::zeroed() };
    guest::syscall3(__NR_fstat, p, &raw mut st as u64, 0);
    println!("a pipe between two new files: {}", st.st_ino == c + 1 && d == c + 2);
    0
}

/// In the VM only: the numbers of a pipe, a socket, and a terminal's
/// master, made after `opens` opens of /dev/null kept open (the kernel's
/// heap used more or less before them, and no number taken), so that a
/// run's numbers don't depend on it.
fn object_numbers(opens: &str) -> u64 {
    for _ in 0..opens.parse::<u32>().unwrap() {
        guest::open(c"/dev/null", O_RDONLY);
    }
    let ino = |fd: u64| {
        let mut st: stat = unsafe { core::mem::zeroed() };
        guest::syscall3(__NR_fstat, fd, &raw mut st as u64, 0);
        st.st_ino
    };
    let (r, _) = guest::pipe(0);
    let mut pair = [0u32; 2];
    let (unix, stream) = (guest::net::AF_UNIX as u64, guest::net::SOCK_STREAM as u64);
    guest::syscall4(__NR_socketpair, unix, stream, 0, pair.as_mut_ptr() as u64);
    let master = guest::open(c"/dev/ptmx", O_RDWR | O_NOCTTY) as u64;
    println!("pipe {}, socket {}, master {}", ino(r), ino(pair[0] as u64), ino(master));
    0
}

fn main() -> u64 {
    if guest::args().nth(1) == Some(c"inodes") {
        return inode_numbers();
    }
    if guest::args().nth(1) == Some(c"objects") {
        return object_numbers(guest::args().nth(2).unwrap().to_str().unwrap());
    }
    if guest::args().nth(1) == Some(c"sync") {
        // VM only: the host's sync waits for all of the host's dirty pages.
        println!("sync {}", guest::syscall3(__NR_sync, 0, 0, 0));
        return 0;
    }
    let mut buf = [0u8; 64];

    // Read a file, then seek and read part of it again.
    let fd = guest::open(c"data/hello.txt", O_RDONLY) as u64;
    let n = guest::read(fd, &mut buf) as usize;
    println!("read {n}: {:?}", core::str::from_utf8(&buf[..n]).unwrap());
    println!("at end: {}", guest::read(fd, &mut buf));
    guest::syscall3(__NR_lseek, fd, 6, SEEK_SET as u64);
    let n = guest::read(fd, &mut buf[..5]) as usize;
    println!("after seek: {:?}", core::str::from_utf8(&buf[..n]).unwrap());
    // Nothing to write back, but a closed fd's syncfs is EBADF (stress-ng's io).
    let syncfs = guest::syscall3(__NR_syncfs, fd, 0, 0);
    guest::close(fd);
    let closed = guest::syscall3(__NR_syncfs, fd, 0, 0);
    println!("syncfs {syncfs}, of a closed fd {closed}");

    // Metadata, following symlinks or not.
    show_stat(c"data/hello.txt", 0);
    show_stat(c"data/sub", 0);
    show_stat(c"data/link", 0);
    show_stat(c"data/link", AT_SYMLINK_NOFOLLOW);
    show_stat(c"data/sub/inner.txt", 0);
    // Slashes: "/" alone, doubled, and trailing, each name read once.
    for path in [c"/", c"///", c"data//sub//", c"data///hello.txt", c"data/hello.txt//"] {
        show_stat(path, AT_SYMLINK_NOFOLLOW);
    }
    // An absolute path ignores dirfd, even one not open; a relative one doesn't.
    let mut st = [0u8; 256];
    let mut at = |dirfd: u64, path: &core::ffi::CStr| {
        guest::syscall4(__NR_newfstatat, dirfd, path.as_ptr() as u64, st.as_mut_ptr() as u64, 0)
    };
    println!(
        "an absolute path from fd 999: {}, a relative one: {}",
        at(999, c"/"),
        at(999, c"data")
    );

    let n = guest::syscall4(
        __NR_readlinkat,
        AT_FDCWD as u64,
        c"data/link".as_ptr() as u64,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
    ) as usize;
    println!("link -> {:?}", core::str::from_utf8(&buf[..n]).unwrap());
    // A trailing slash follows the link, to a file here: ENOTDIR.
    let (ptr, len) = (buf.as_mut_ptr() as u64, buf.len() as u64);
    let slashed = c"data/link/".as_ptr() as u64;
    println!(
        "readlink link/: {}",
        -guest::syscall4(__NR_readlinkat, AT_FDCWD as u64, slashed, ptr, len)
    );
    show_stat(c"data/link/", AT_SYMLINK_NOFOLLOW);

    // `..` and a symlink in the middle of a path.
    let fd = guest::open(c"data/sub/../link", O_RDONLY) as u64;
    let n = guest::read(fd, &mut buf) as usize;
    println!("via ..: {:?}", core::str::from_utf8(&buf[..n]).unwrap());
    guest::close(fd);

    // Errors.
    println!("missing: {}", -guest::open(c"data/missing", O_RDONLY) == ENOENT as i64);
    println!("not a dir: {}", -guest::open(c"data/hello.txt/x", O_RDONLY) == ENOTDIR as i64);
    let fd = guest::open(c"data/sub", O_RDONLY) as u64;
    println!("read a dir: {}", -guest::read(fd, &mut buf) == EISDIR as i64);
    guest::close(fd);

    // Directory entries, sorted (the host's order is the file system's).
    let fd = guest::open(c"data", O_RDONLY | O_DIRECTORY) as u64;
    let mut dents = [0u8; 512];
    let mut names: [(&[u8], u8); 16] = [(b"", 0); 16];
    let mut count = 0;
    let n = guest::syscall3(__NR_getdents64, fd, dents.as_mut_ptr() as u64, dents.len() as u64);
    let mut off = 0;
    while off < n as usize {
        let reclen = u16::from_le_bytes([dents[off + 16], dents[off + 17]]) as usize;
        let name = &dents[off + 19..off + reclen];
        let d_type = dents[off + 18];
        names[count] = (&name[..name.iter().position(|&b| b == 0).unwrap()], d_type);
        count += 1;
        off += reclen;
    }
    let more = guest::syscall3(__NR_getdents64, fd, buf.as_mut_ptr() as u64, buf.len() as u64);
    println!("more entries: {more}");
    guest::close(fd);
    names[..count].sort_unstable();
    for (name, d_type) in &names[..count] {
        println!("entry {:?} {d_type}", core::str::from_utf8(name).unwrap());
    }

    let mkdir = |p: &core::ffi::CStr| guest::syscall3(__NR_mkdir, p.as_ptr() as u64, 0o755, 0);
    println!("mkdir . and data/..: {} {}", mkdir(c"."), mkdir(c"data/.."));
    let link = |from: &core::ffi::CStr, to: &core::ffi::CStr| {
        let at = AT_FDCWD as u64;
        guest::syscall6(__NR_linkat, at, from.as_ptr() as u64, at, to.as_ptr() as u64, 0, 0)
    };
    println!(
        "link onto a name: EEXIST {}; of a directory: EPERM {}, onto a name EEXIST {}",
        -link(c"data/hello.txt", c"data/link") == EEXIST as i64,
        -link(c"data/sub", c"data/sub2") == EPERM as i64,
        -link(c"data/sub", c"data/link") == EEXIST as i64
    );

    // Recorder locks (dpkg's): granted, and F_GETLK (SQLite's, of a WAL's
    // -shm) finds nothing in the way. struct flock: l_type, l_whence
    // (i16), l_start, l_len (i64), l_pid (i32).
    let fd = guest::open(c"data/hello.txt", O_RDONLY) as u64;
    let mut lock = [0u8; 32];
    lock[..2].copy_from_slice(&(F_RDLCK as i16).to_le_bytes());
    let ptr = lock.as_mut_ptr() as u64;
    let set = guest::syscall3(__NR_fcntl, fd, F_SETLK as u64, ptr);
    let get = guest::syscall3(__NR_fcntl, fd, F_GETLK as u64, ptr);
    let l_type = i16::from_le_bytes([lock[0], lock[1]]);
    println!("lock: {set}, {get}, type {l_type}");
    // A write lock on a file open only to read: EBADF (SQLite, closing a
    // read-only connection, keeps the WAL when it can't take one).
    lock[..2].copy_from_slice(&(F_WRLCK as i16).to_le_bytes());
    let write = guest::syscall3(__NR_fcntl, fd, F_SETLK as u64, ptr);
    println!("write lock, read-only: EBADF {}", -write == EBADF as i64);
    // Writing a file open only to read: EBADF, and ftruncate EINVAL.
    let write = guest::write(fd, b"x");
    let truncate = guest::syscall3(__NR_ftruncate, fd, 0, 0);
    println!(
        "read-only: write EBADF {}, ftruncate EINVAL {}",
        -write == EBADF as i64,
        -truncate == EINVAL as i64
    );
    guest::close(fd);
    // Reading one open only to write: EBADF, and a read lock too.
    let fd = guest::open(c"data/hello.txt", O_WRONLY) as u64;
    let read = guest::read(fd, &mut [0u8; 4]);
    let mut lock = [0u8; 32];
    lock[..2].copy_from_slice(&(F_RDLCK as i16).to_le_bytes());
    let rdlck = guest::syscall3(__NR_fcntl, fd, F_SETLK as u64, lock.as_mut_ptr() as u64);
    println!(
        "write-only: read EBADF {}, read lock EBADF {}",
        -read == EBADF as i64,
        -rdlck == EBADF as i64
    );
    // Open file description locks, as record locks: systemd's postinst
    // takes /etc/.pwd.lock so (F_OFD_SETLKW), and apt stops at its failure.
    lock[..2].copy_from_slice(&(F_WRLCK as i16).to_le_bytes());
    let ptr = lock.as_mut_ptr() as u64;
    let set = guest::syscall3(__NR_fcntl, fd, F_OFD_SETLKW as u64, ptr);
    println!("open file description lock: {set}");
    // statfs (apt-get's room to download) and fstatfs (rm -rf's fts):
    // struct statfs's f_bsize, f_blocks, and f_bavail are its second to
    // fifth u64s.
    let mut st = [0u64; 15];
    let by_path = guest::syscall3(__NR_statfs, c"data".as_ptr() as u64, st.as_mut_ptr() as u64, 0);
    let fits = |st: &[u64; 15]| st[1] > 0 && st[4] > 0 && st[4] <= st[2];
    let path_fits = fits(&st);
    st.fill(0);
    let by_fd = guest::syscall3(__NR_fstatfs, fd, st.as_mut_ptr() as u64, 0);
    println!("statfs {by_path} {path_fits}, fstatfs {by_fd} {}", fits(&st));
    // Of a missing path, and of a closed fd: ENOENT and EBADF (Python's
    // shutil.disk_usage of a path not there).
    let missing = c"data/missing".as_ptr() as u64;
    let no_path = guest::syscall3(__NR_statfs, missing, st.as_mut_ptr() as u64, 0);
    let no_fd = guest::syscall3(__NR_fstatfs, 999, st.as_mut_ptr() as u64, 0);
    println!("statfs of nothing {no_path}, fstatfs {no_fd}");
    guest::close(fd);

    // statx, and a NULL path (Rust's standard library probes so: EFAULT).
    let mut x = [0u8; 256];
    let path = c"data/hello.txt".as_ptr() as u64;
    let at = AT_FDCWD as u64;
    let r = guest::syscall6(
        __NR_statx,
        at,
        path,
        0,
        STATX_BASIC_STATS as u64,
        x.as_mut_ptr() as u64,
        0,
    );
    let mode = u16::from_le_bytes([x[28], x[29]]) as u32;
    let size = u64::from_le_bytes(x[40..48].try_into().unwrap());
    println!("statx {r}: {} {:o} size {size}", kind(mode), mode & 0o7777);
    let null =
        guest::syscall6(__NR_statx, at, 0, 0, STATX_BASIC_STATS as u64, x.as_mut_ptr() as u64, 0);
    let fstatat = guest::syscall4(__NR_newfstatat, at, 0, x.as_mut_ptr() as u64, 0);
    println!("NULL path: EFAULT {} {}", -null == EFAULT as i64, -fstatat == EFAULT as i64);

    // close_range closes.
    let (a, b) = (guest::open(c"data", O_RDONLY) as u64, guest::open(c"data", O_RDONLY) as u64);
    guest::syscall3(__NR_close_range, a, !0, 0);
    let closed = |fd| -guest::syscall3(__NR_fcntl, fd, F_GETFD as u64, 0) == EBADF as i64;
    println!("closed: {} {}", closed(a), closed(b));
    // dup2 onto itself changes nothing (close-on-exec stays); dup3 is EINVAL.
    let fd = guest::open(c"data/hello.txt", O_RDONLY | O_CLOEXEC) as u64;
    let same = guest::syscall3(__NR_dup2, fd, fd, 0);
    let cloexec = guest::syscall3(__NR_fcntl, fd, F_GETFD as u64, 0);
    let dup3 = guest::syscall3(__NR_dup3, fd, fd, 0);
    println!(
        "dup2 onto itself: {}, cloexec {cloexec}; dup3: EINVAL {}",
        same == fd as i64,
        -dup3 == EINVAL as i64
    );
    // An fd is an int: a number's upper half is ignored, by dup2 and dup3
    // as by the rest (fd 50, and fd itself).
    let high = 1 << 32;
    let onto = guest::syscall3(__NR_dup2, fd, high | 50, 0);
    let itself = guest::syscall3(__NR_dup2, fd, high | fd, 0);
    let dup3 = guest::syscall3(__NR_dup3, fd, high | fd, 0);
    println!(
        "dup2 onto an upper half set: {onto}, onto itself {}; dup3 onto itself EINVAL {}",
        itself == fd as i64,
        -dup3 == EINVAL as i64
    );
    // close_range's fds and flags too (fd a, its flags 0).
    let (a, b) = (guest::open(c"data", O_RDONLY) as u64, guest::open(c"data", O_RDONLY) as u64);
    guest::syscall3(__NR_close_range, high | a, high | a, high);
    println!("close_range of upper halves set: {} {}", closed(a), closed(b));
    guest::close(b);
    // splice: a pipe's bytes into a file, back from it at an offset, and
    // into /dev/null (GNU grep drains its input so when its output is it).
    let (r, w) = guest::pipe(0);
    guest::write(w, b"hello");
    let file = guest::open(c"data/spliced", O_RDWR | O_CREAT | O_TRUNC) as u64;
    let into = guest::syscall6(__NR_splice, r, 0, file, 0, 5, 0);
    let mut off = 1u64;
    let back = guest::syscall6(__NR_splice, file, &raw mut off as u64, w, 0, 64, 0);
    let mut buf = [0u8; 8];
    let n = guest::read(r, &mut buf);
    guest::write(w, b"drained");
    let null = guest::open(c"/dev/null", O_WRONLY) as u64;
    let drained = guest::syscall6(__NR_splice, r, 0, null, 0, 64, 0);
    // Nothing asked of an empty pipe is nothing, at once; an offset on a
    // pipe is ESPIPE.
    let nothing = guest::syscall6(__NR_splice, r, 0, null, 0, 0, 0);
    let piped = guest::syscall6(__NR_splice, r, &raw mut off as u64, null, 0, 1, 0);
    println!("splice of 0: {nothing}; an offset on a pipe: ESPIPE {}", -piped == ESPIPE as i64);
    println!(
        "splice: {into}, back {back} {:?} to offset {off}, to /dev/null {drained}",
        core::str::from_utf8(&buf[..n.max(0) as usize])
    );
    // sendfile (Python's shutil copies so): from the file at an offset
    // into the pipe.
    let mut off = 2u64;
    let sent = guest::syscall4(__NR_sendfile, w, file, &raw mut off as u64, 64);
    let n = guest::read(r, &mut buf);
    println!(
        "sendfile: {sent} {:?} to offset {off}",
        core::str::from_utf8(&buf[..n.max(0) as usize])
    );
    // A splice into a full pipe waits until its reader makes room: a child
    // fills it (without waiting, then waiting again) and splices 5 bytes
    // more, while this reads it all after a sleep.
    let (r, w) = guest::pipe(O_NONBLOCK);
    if guest::fork() == 0 {
        guest::close(r);
        while guest::write(w, &[0u8; 4096]) > 0 {}
        guest::syscall3(__NR_fcntl, w, F_SETFL as u64, 0);
        let mut off = 0u64;
        guest::exit(guest::syscall6(__NR_splice, file, &raw mut off as u64, w, 0, 5, 0) as u64);
    }
    guest::close(w);
    guest::syscall3(__NR_fcntl, r, F_SETFL as u64, 0);
    let ten_ms = [0u64, 10_000_000];
    guest::syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    let (mut total, mut chunk) = (0, [0u8; 4096]);
    loop {
        let n = guest::read(r, &mut chunk);
        if n <= 0 {
            break;
        }
        total += n;
    }
    let status = guest::wait(-1);
    println!("splice into a full pipe: read {total}, the splice {}", status >> 8);
    guest::close(r);
    // copy_file_range (coreutils' cp tries it first), fchmodat2 (glibc's
    // fchmodat tries it first), and settings that answer as Linux's do:
    // prctl's.
    let to = guest::open(c"data/copied", O_RDWR | O_CREAT | O_TRUNC) as u64;
    let mut from_off = 0u64;
    let copied =
        guest::syscall6(__NR_copy_file_range, file, &raw mut from_off as u64, to, 0, 64, 0);
    let mut buf = [0u8; 8];
    let got = guest::syscall4(__NR_pread64, to, buf.as_mut_ptr() as u64, 8, 0);
    // To an output offset too (Python's shutil.copy2 copies so), which
    // moves on.
    let (mut from, mut to_off) = (0u64, 3u64);
    let (from_ptr, to_ptr) = (&raw mut from as u64, &raw mut to_off as u64);
    let more = guest::syscall6(__NR_copy_file_range, file, from_ptr, to, to_ptr, 2, 0);
    let mut both = [0u8; 8];
    let n = guest::syscall4(__NR_pread64, to, both.as_mut_ptr() as u64, 8, 0);
    println!(
        "copy_file_range to an offset {more}: {:?}, the offset {to_off}",
        core::str::from_utf8(&both[..n.max(0) as usize])
    );
    // From a regular file on to the count in one call, as Linux's (cp
    // copies a file so): data/big's 64 pages and a bit, to its end.
    let big = guest::open(c"data/big", O_RDONLY) as u64;
    let whole = guest::open(c"data/whole", O_RDWR | O_CREAT | O_TRUNC) as u64;
    let n = guest::syscall6(__NR_copy_file_range, big, 0, whole, 0, 1 << 20, 0);
    let at = guest::syscall3(__NR_lseek, big, 0, SEEK_CUR as u64);
    let end = guest::syscall3(__NR_lseek, whole, 0, SEEK_CUR as u64);
    println!("copy_file_range of data/big: {n}, its position {at}, the out's {end}");
    // Within one file: ranges that overlap, the input's to its end, are
    // EINVAL (copied, the copy would read what it wrote, on to the count);
    // apart, the input's end ends the copy, though the copy grows the file
    // past it a page at a time.
    let one = guest::open(c"data/one", O_RDWR | O_CREAT | O_TRUNC) as u64;
    guest::write(one, &[b'x'; 5000]);
    let copy = |mut from: u64, mut to: u64| {
        let (from, to) = (&raw mut from as u64, &raw mut to as u64);
        guest::syscall6(__NR_copy_file_range, one, from, one, to, 1 << 20, 0)
    };
    let over = copy(0, 5);
    let size = guest::stat(c"data/one", 0).map(|st| st.st_size);
    let apart = copy(0, 6000);
    let grown = guest::stat(c"data/one", 0).map(|st| st.st_size);
    println!(
        "copy_file_range in one file, overlapping: {over}, {size:?}; apart: {apart}, {grown:?}"
    );
    guest::close(one);
    // Into a pipe no more than its room; from a sparse file of 1 TiB no
    // more than Linux's most a call, 2 GiB less a page, not without end.
    let (r, w) = guest::pipe(0);
    let mut from = 0u64;
    let piped = guest::syscall4(__NR_sendfile, w, big, &raw mut from as u64, 1 << 20);
    let sparse = guest::open(c"data/sparse", O_RDWR | O_CREAT | O_TRUNC) as u64;
    guest::syscall3(__NR_ftruncate, sparse, 1 << 40, 0);
    let null = guest::open(c"/dev/null", O_WRONLY) as u64;
    let most = guest::syscall4(__NR_sendfile, null, sparse, 0, 1 << 40);
    println!("sendfile of data/big into a pipe: {piped}; of 1 TiB of holes: {most:#x}");
    for fd in [r, w, sparse, null] {
        guest::close(fd);
    }
    guest::close(big);
    guest::close(whole);
    let at = AT_FDCWD as u64;
    let chmod = guest::syscall6(__NR_fchmodat2, at, c"data/copied".as_ptr() as u64, 0o600, 0, 0, 0);
    let mode = guest::stat(c"data/copied", 0).map(|st| st.st_mode & 0o777);
    // And on an fd itself (systemd-sysusers copies /etc/group's mode so).
    let empty = AT_EMPTY_PATH as u64;
    let on_fd = guest::syscall6(__NR_fchmodat2, to, c"".as_ptr() as u64, 0o640, empty, 0, 0);
    let fd_mode = guest::stat(c"data/copied", 0).map(|st| st.st_mode & 0o777);
    println!("fchmodat2 of an fd {on_fd}: {:o}", fd_mode.unwrap_or(0));
    // A symlink's own mode can't change: EOPNOTSUPP, its target untouched,
    // there or not (GNU tar -x chmods a link so, before its target may be
    // extracted, and ignores that error).
    let nofollow = AT_SYMLINK_NOFOLLOW as u64;
    for (link, target) in [(c"data/copied-link", c"copied"), (c"data/dangling", c"nowhere")] {
        let link = link.as_ptr() as u64;
        guest::syscall3(__NR_symlinkat, target.as_ptr() as u64, at, link);
        let r = guest::syscall6(__NR_fchmodat2, at, link, 0o777, nofollow, 0, 0);
        let mode = guest::stat(c"data/copied", 0).map(|st| st.st_mode & 0o777);
        println!(
            "fchmodat2 of a symlink: EOPNOTSUPP {}, {:o}",
            -r == EOPNOTSUPP as i64,
            mode.unwrap_or(0)
        );
    }
    const PR_SET_PDEATHSIG: u64 = 1;
    const PR_SET_NAME: u64 = 15;
    let named = guest::syscall3(__NR_prctl, PR_SET_NAME, c"worker".as_ptr() as u64, 0);
    let deathsig = guest::syscall3(__NR_prctl, PR_SET_PDEATHSIG, SIGTERM as u64, 0);
    // iputils' ping keeps its capabilities across a setuid.
    const PR_SET_KEEPCAPS: u64 = 8;
    let keepcaps = guest::syscall3(__NR_prctl, PR_SET_KEEPCAPS, 1, 0);
    println!(
        "copy_file_range {copied}: {:?}; fchmodat2 {chmod}: {mode:o}; prctl {named} {deathsig} {keepcaps}",
        core::str::from_utf8(&buf[..got.max(0) as usize]),
        mode = mode.unwrap_or(0)
    );
    // capget, libcap's (iputils' ping): version 3's sets, and for another
    // version EINVAL, the header then naming version 3. No CAP_NET_RAW
    // (bit 13) in the effective set: here a raw socket is missing, and
    // natively this user has none.
    const CAPABILITY_VERSION_3: u32 = 0x2008_0522;
    let mut header = [CAPABILITY_VERSION_3, 0];
    let mut sets = [0u32; 6];
    let got = guest::syscall3(__NR_capget, header.as_mut_ptr() as u64, sets.as_mut_ptr() as u64, 0);
    let net_raw = sets[0] & 1 << 13 != 0;
    header[0] = 1;
    let old = guest::syscall3(__NR_capget, header.as_mut_ptr() as u64, sets.as_mut_ptr() as u64, 0);
    let told = header[0];
    // With no data, the version asked: 0, the header saying version 3.
    header[0] = 1;
    let asked = guest::syscall3(__NR_capget, header.as_mut_ptr() as u64, 0, 0);
    println!(
        "capget {got} net_raw {net_raw}; an old version {old} {told:#x}; asked {asked} {:#x}",
        header[0]
    );
    // /dev/null seeks to 0, as Linux's does (Python's open(os.devnull,
    // "r+b") checks it can seek: dill, so HuggingFace's datasets, failed).
    let null = guest::open(c"/dev/null", O_RDWR) as u64;
    println!("/dev/null lseek: {}", guest::syscall3(__NR_lseek, null, 5, SEEK_SET as u64));
    // A named pipe (mkfifo; valgrind's vgdb): a FIFO file, and what one
    // end writes the other reads, whichever opens first.
    let at = AT_FDCWD as u64;
    let made = guest::syscall4(
        __NR_mknodat,
        at,
        c"data/fifo".as_ptr() as u64,
        (S_IFIFO | 0o644) as u64,
        0,
    );
    let fifo = guest::stat(c"data/fifo", 0).is_ok_and(|st| st.st_mode & S_IFMT == S_IFIFO);
    let r = guest::open(c"data/fifo", O_RDONLY | O_NONBLOCK) as u64;
    let w = guest::open(c"data/fifo", O_WRONLY) as u64;
    guest::write(w, b"hi");
    let mut buf = [0u8; 4];
    let n = guest::read(r, &mut buf);
    guest::close(w);
    guest::close(r);
    let pid = guest::fork();
    if pid == 0 {
        let w = guest::open(c"data/fifo", O_WRONLY) as u64;
        guest::write(w, b"x");
        guest::exit(0);
    }
    let r = guest::open(c"data/fifo", O_RDONLY) as u64;
    let m = guest::read(r, &mut buf[2..]);
    guest::wait(pid);
    guest::close(r);
    println!(
        "mknod fifo {made}, a fifo {fifo}: {:?}",
        core::str::from_utf8(&buf[..(n.max(0) + m.max(0)) as usize])
    );
    // The writer first (`echo hi > p & cat p`): in the VM it opens, writes,
    // and exits while the reader sleeps; on Linux its open waits for the
    // reader. Either way the reader reads what was written, then the end.
    let pid = guest::fork();
    if pid == 0 {
        let w = guest::open(c"data/fifo", O_WRONLY) as u64;
        guest::write(w, b"yo");
        guest::exit(0);
    }
    let ten_ms = [0u64, 10_000_000];
    guest::syscall6(__NR_nanosleep, ten_ms.as_ptr() as u64, 0, 0, 0, 0, 0);
    let r = guest::open(c"data/fifo", O_RDONLY) as u64;
    let n = guest::read(r, &mut buf);
    let end = guest::read(r, &mut buf[2..]);
    guest::wait(pid);
    guest::close(r);
    println!(
        "a fifo's writer first: {:?}, then {end}",
        core::str::from_utf8(&buf[..n.max(0) as usize])
    );
    // /proc/self/fd/N is fd N's file (bash's <(...) hands a pipe on so,
    // as /dev/fd/N); /dev/stdout is fd 1's.
    let (r, w) = guest::pipe(0);
    guest::write(w, b"abc");
    // The fd's number as a name, then a closed fd's (999), which isn't
    // there.
    let again = guest::open(guest::path!("/dev/fd/{r}").cstr(), O_RDONLY);
    let mut buf = [0u8; 3];
    let n = guest::read(again.max(0) as u64, &mut buf);
    let stdout = guest::open(c"/dev/stdout", O_WRONLY);
    let closed = guest::open(c"/dev/fd/999", O_RDONLY);
    println!(
        "/dev/fd/N of a pipe: {:?}; /dev/stdout opens {}; a closed fd's: {closed}",
        core::str::from_utf8(&buf[..n.max(0) as usize]),
        stdout >= 0
    );
    // stdin is empty in both runs (natively, so is the stderr pipe).
    let same_file = |fd: i64, as_fd: u64| {
        let mut a: stat = unsafe { core::mem::zeroed() };
        let mut b: stat = unsafe { core::mem::zeroed() };
        guest::syscall3(__NR_fstat, fd.max(0) as u64, &raw mut a as u64, 0);
        guest::syscall3(__NR_fstat, as_fd, &raw mut b as u64, 0);
        fd >= 0 && (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)
    };
    let stdin = guest::open(c"/dev/stdin", O_RDONLY);
    let stderr = guest::open(c"/dev/stderr", O_WRONLY);
    println!(
        "/dev/stdin fd 0's {}, reads {}; /dev/stderr fd 2's {}, writes {}",
        same_file(stdin, 0),
        guest::read(stdin.max(0) as u64, &mut buf),
        same_file(stderr, 2),
        guest::write(stderr.max(0) as u64, b"to stderr\n")
    );
    // stdout is a pipe (natively the test's own), its link pipe:[N].
    let mut st: stat = unsafe { core::mem::zeroed() };
    guest::syscall3(__NR_fstat, 1, &raw mut st as u64, 0);
    // In the VM a socket, the VMM's channel.
    let mut link = [0u8; 64];
    let link = fd_link(1, &mut link);
    let link = link.starts_with(b"pipe:[") || link.starts_with(b"socket:[");
    let mode = st.st_mode & S_IFMT;
    let fifo = mode == S_IFIFO || mode == S_IFSOCK;
    println!("stdout a FIFO {fifo}, its link a pipe's {link}");
    // Closed, for the listing below to fit its buffer.
    guest::close(stdin as u64);
    guest::close(stderr as u64);
    // Its link names the fd's file (systemd finds an fd's path so).
    let hello = guest::open(c"data/hello.txt", O_RDONLY);
    let mut target = [0u8; 256];
    let named = fd_link(hello, &mut target).ends_with(b"/data/hello.txt");
    let pipe = fd_link(r as i64, &mut target).starts_with(b"pipe:[");
    println!("/proc/self/fd/N links to its file: {named}, a pipe's: {pipe}");
    // An eventfd's number (st_dev and st_ino) is its dup's, its stat's
    // through /dev/fd, and another eventfd's (Linux's one anonymous inode),
    // not a file's; its link is an anonymous inode's; its /dev/fd doesn't
    // open (EACCES). (Its fchmod and fchown, Linux's EOPNOTSUPP, are 0
    // here, as a pipe's.)
    let id = |fd: u64| {
        let mut st: stat = unsafe { core::mem::zeroed() };
        guest::syscall3(__NR_fstat, fd, &raw mut st as u64, 0);
        (st.st_dev, st.st_ino)
    };
    let eventfd = guest::syscall3(__NR_eventfd2, 0, 0, 0) as u64;
    let other = guest::syscall3(__NR_eventfd2, 0, 0, 0) as u64;
    let dup = guest::syscall3(__NR_dup, eventfd, 0, 0) as u64;
    let path = guest::path!("/dev/fd/{eventfd}");
    let through = guest::stat(path.cstr(), 0).map(|st| (st.st_dev, st.st_ino)) == Ok(id(eventfd));
    println!(
        "an eventfd's number: its dup's {}, through /dev/fd {through}, another's {}, a file's {}",
        id(dup) == id(eventfd),
        id(other) == id(eventfd),
        id(hello as u64) == id(eventfd)
    );
    let anon = fd_link(eventfd as i64, &mut target).starts_with(b"anon_inode:");
    let opened = guest::open(path.cstr(), O_RDONLY);
    println!("its link anon_inode: {anon}; its /dev/fd opens {opened}");
    // An epoll's is the same anonymous inode's, as Linux's.
    let epoll = guest::syscall3(__NR_epoll_create1, 0, 0, 0) as u64;
    let link = fd_link(epoll as i64, &mut target).starts_with(b"anon_inode:");
    let opened = guest::open(guest::path!("/dev/fd/{epoll}").cstr(), O_RDONLY);
    println!(
        "an epoll's number the eventfd's {}, its link anon_inode: {link}, its /dev/fd opens {opened}",
        id(epoll) == id(eventfd)
    );
    // A pipe's number is its two ends' and its dup's, not another pipe's;
    // its fstat a FIFO's; its write end opened through /dev/fd to read is a
    // read end, as Linux's.
    let (r2, w2) = guest::pipe(0);
    let dup2 = guest::syscall3(__NR_dup, r2, 0, 0) as u64;
    let reader = guest::open(guest::path!("/dev/fd/{w2}").cstr(), O_RDONLY).max(0) as u64;
    guest::write(w2, b"x");
    let read = guest::read(reader, &mut [0u8; 4]);
    let mut st: stat = unsafe { core::mem::zeroed() };
    guest::syscall3(__NR_fstat, r2, &raw mut st as u64, 0);
    println!(
        "a pipe's number: its ends' one {}, its dup's {}, another pipe's {}; a FIFO {}; its write end read {read}",
        id(w2) == id(r2),
        id(dup2) == id(r2),
        id(r) == id(r2),
        st.st_mode & S_IFMT == S_IFIFO
    );
    // A pipe's number is no new file's: one counter numbers both.
    let numbered = guest::open(c"data/numbered", O_CREAT | O_WRONLY) as u64;
    let (r3, w3) = guest::pipe(0);
    println!("a new file's number a pipe's: {}", id(numbered).1 == id(r3).1);
    for fd in [numbered, r3, w3] {
        guest::close(fd);
    }
    guest::syscall3(__NR_unlinkat, AT_FDCWD as u64, c"data/numbered".as_ptr() as u64, 0);
    // Its mode, ids, and time change by AT_EMPTY_PATH as by its fd.
    let (empty, none) = (c"".as_ptr() as u64, u32::MAX as u64);
    let chmod = guest::syscall6(__NR_fchmodat2, r2, empty, 0o600, AT_EMPTY_PATH as u64, 0, 0);
    let chown = guest::syscall6(__NR_fchownat, r2, empty, none, none, AT_EMPTY_PATH as u64, 0);
    let utime = guest::syscall4(__NR_utimensat, r2, empty, 0, AT_EMPTY_PATH as u64);
    println!("a pipe's fchmodat2 {chmod}, fchownat {chown}, utimensat {utime} by AT_EMPTY_PATH");
    // And by its /proc/self/fd/N, walked through to the pipe.
    let path = guest::path!("/proc/self/fd/{r2}");
    let chmod =
        guest::syscall4(__NR_fchmodat, AT_FDCWD as u64, path.cstr().as_ptr() as u64, 0o600, 0);
    let utime = guest::syscall4(__NR_utimensat, AT_FDCWD as u64, path.cstr().as_ptr() as u64, 0, 0);
    println!("a pipe's chmod {chmod}, utimensat {utime} by /proc/self/fd/N");
    // A socket's number is its own, its dup's and its link's; its fstat a
    // socket's; its /dev/fd doesn't open (ENXIO), as Linux's.
    let mut pair = [0u32; 2];
    let (unix, stream) = (guest::net::AF_UNIX as u64, guest::net::SOCK_STREAM as u64);
    guest::syscall4(__NR_socketpair, unix, stream, 0, pair.as_mut_ptr() as u64);
    let (s0, s1) = (pair[0] as u64, pair[1] as u64);
    let dup3 = guest::syscall3(__NR_dup, s0, 0, 0) as u64;
    let linked =
        fd_link(s0 as i64, &mut target) == guest::path!("socket:[{}]", id(s0).1).cstr().to_bytes();
    let opened = guest::open(guest::path!("/dev/fd/{s0}").cstr(), O_RDONLY);
    guest::syscall3(__NR_fstat, s0, &raw mut st as u64, 0);
    let fchmod = guest::syscall3(__NR_fchmod, s0, 0o644, 0);
    println!(
        "a socket's number: its dup's {}, its peer's {}, its link's {linked}; a socket {}; its /dev/fd opens {opened}; fchmod {fchmod}",
        id(dup3) == id(s0),
        id(s1) == id(s0),
        st.st_mode & S_IFMT == S_IFSOCK
    );
    for fd in [eventfd, other, dup, epoll, r2, w2, dup2, reader, s0, s1, dup3] {
        guest::close(fd);
    }
    // From the fd directory itself; its "." is a directory, no link.
    let fds = guest::open(c"/proc/self/fd", O_RDONLY | O_DIRECTORY) as u64;
    let (ptr, len) = (target.as_mut_ptr() as u64, target.len() as u64);
    let n = guest::syscall4(
        __NR_readlinkat,
        fds,
        guest::path!("{hello}").cstr().as_ptr() as u64,
        ptr,
        len,
    );
    let named = target[..n.max(0) as usize].ends_with(b"/data/hello.txt");
    let dot = -guest::syscall4(__NR_readlinkat, fds, c".".as_ptr() as u64, ptr, len);
    println!(
        "from the fd directory: links to its file {named}, its \".\" EINVAL {}",
        dot == EINVAL as i64
    );
    // A directory's fd's entry with a trailing slash is the directory, no
    // link (EINVAL); a process's exe opens as its file.
    let dir = guest::open(c"data", O_RDONLY | O_DIRECTORY);
    let entry = guest::path!("/proc/self/fd/{dir}/");
    let slashed =
        -guest::syscall4(__NR_readlinkat, AT_FDCWD as u64, entry.cstr().as_ptr() as u64, ptr, len);
    // Without the slash, a link to the directory: lstat sees the link (find
    // descends no further), stat the directory, as /dev/fd/N's.
    let kind_of = |path: &str, flags| {
        guest::stat(guest::path!("{path}").cstr(), flags).map(|st| kind(st.st_mode))
    };
    for at in ["/proc/self/fd", "/dev/fd"] {
        let path = guest::path!("{at}/{dir}");
        let path = path.cstr().to_str().unwrap();
        let (l, s) = (kind_of(path, AT_SYMLINK_NOFOLLOW), kind_of(path, 0));
        println!("a dir's fd in {at}: lstat {l:?}, stat {s:?}");
    }
    println!("lstat /dev/stdin: {:?}", kind_of("/dev/stdin", AT_SYMLINK_NOFOLLOW));
    guest::close(fds);
    guest::close(dir as u64);
    let pid = guest::syscall3(__NR_getpid, 0, 0, 0);
    let exe = guest::open(guest::path!("/proc/{pid}/exe").cstr(), O_RDONLY);
    println!(
        "a dir's fd with a slash: EINVAL {}; /proc/<pid>/exe opens {}",
        slashed == EINVAL as i64,
        exe >= 0
    );
    guest::close(exe as u64);
    // nginx's master asks for SIGIO on its channel to a worker, and gives
    // up on the worker if it can't have it.
    let mut pair = [0u32; 2];
    guest::syscall4(
        __NR_socketpair,
        guest::net::AF_UNIX as u64,
        guest::net::SOCK_STREAM as u64,
        0,
        pair.as_mut_ptr() as u64,
    );
    let on = 1u32;
    let fioasync = guest::syscall3(
        __NR_ioctl,
        pair[0] as u64,
        guest::ioctl::FIOASYNC as u64,
        &on as *const u32 as u64,
    );
    let pid = guest::syscall3(__NR_getpid, 0, 0, 0);
    let setown = guest::syscall3(__NR_fcntl, pair[0] as u64, F_SETOWN as u64, pid as u64);
    println!("FIOASYNC {fioasync}, F_SETOWN {setown}");
    // The fds open, as /proc/self/fd lists them as it is read, its own fd
    // among them (Chromium's crash reporter lists it).
    let dir = guest::open(c"/proc/self/fd", O_RDONLY | O_DIRECTORY) as u64;
    let n = guest::syscall3(__NR_getdents64, dir, dents.as_mut_ptr() as u64, dents.len() as u64);
    let mut fds = [0usize; 32];
    let mut count = 0;
    let mut off = 0;
    while off < n.max(0) as usize {
        let reclen = u16::from_le_bytes([dents[off + 16], dents[off + 17]]) as usize;
        let name = &dents[off + 19..off + reclen];
        let name = &name[..name.iter().position(|&b| b == 0).unwrap()];
        if let Ok(fd) = core::str::from_utf8(name).unwrap().parse() {
            fds[count] = fd;
            count += 1;
        }
        off += reclen;
    }
    fds[..count].sort_unstable();
    println!("/proc/self/fd: {:?}", &fds[..count]);
    // A directory of /proc's is one: EISDIR to read, or to open to write.
    let read = guest::read(dir, &mut dents);
    let write = guest::open(c"/proc/self/fd", O_WRONLY);
    println!("/proc/self/fd's read {read}, open to write {write}");
    // F_GETFL: the access mode and status flags, not open's own (O_CREAT,
    // O_EXCL, O_TRUNC, O_NOCTTY, O_CLOEXEC), with O_LARGEFILE.
    let once = O_CREAT | O_EXCL | O_TRUNC | O_NOCTTY | O_CLOEXEC;
    let (path, flags) = (c"data/getfl".as_ptr() as u64, O_WRONLY | O_APPEND | once);
    let made = guest::syscall4(__NR_openat, AT_FDCWD as u64, path, flags as u64, 0o644) as u64;
    let read = guest::open(c"data/getfl", O_RDONLY | O_NOFOLLOW) as u64;
    let getfl = |fd| guest::syscall3(__NR_fcntl, fd, F_GETFL as u64, 0);
    println!("F_GETFL: made {:#o}, read {:#o}", getfl(made), getfl(read));
    guest::syscall3(__NR_unlinkat, AT_FDCWD as u64, path, 0);
    // utimes: the modification time from timevals (bullseye's apt sets
    // what it fetched so).
    let (path, fd) = (c"data/utimes", guest::open(c"data/utimes", O_CREAT | O_WRONLY));
    guest::close(fd as u64);
    let times = [timeval { tv_sec: 1000, tv_usec: 0 }, timeval { tv_sec: 2000, tv_usec: 5 }];
    let set = guest::syscall3(__NR_utimes, path.as_ptr() as u64, times.as_ptr() as u64, 0);
    let st = guest::stat(path, 0).unwrap();
    println!("utimes {set}: mtime {}.{:09}", st.st_mtime, st.st_mtime_nsec);
    // Timevals at the top of the address space: the second's address
    // wraps to 0, which a kernel must not take for "no times".
    let wraps = guest::syscall3(__NR_utimes, path.as_ptr() as u64, (-16i64) as u64, 0);
    println!("utimes at -16: {wraps}");
    // utimensat's nanoseconds 2^32 + UTIME_NOW are not UTIME_NOW: Linux's
    // EINVAL keeps the time, and here it is taken, so the time
    // is not now either way. Its return is not printed: they differ.
    let not_now = (1i64 << 32) + UTIME_NOW as i64;
    let times = [
        timespec { tv_sec: 0, tv_nsec: UTIME_OMIT as i64 },
        timespec { tv_sec: 0, tv_nsec: not_now },
    ];
    let (at, times) = (path.as_ptr() as u64, times.as_ptr() as u64);
    guest::syscall4(__NR_utimensat, AT_FDCWD as u64, at, times, 0);
    let mtime = guest::stat(path, 0).unwrap().st_mtime;
    println!("utimensat of nanoseconds 2^32 + UTIME_NOW: now {}", mtime > 2000);
    // utimes of NULL: now, not an omitted time.
    let now = guest::syscall3(__NR_utimes, path.as_ptr() as u64, 0, 0);
    let mtime = guest::stat(path, 0).unwrap().st_mtime;
    println!("utimes of NULL {now}: now {}", mtime > 2000);
    guest::syscall3(__NR_unlinkat, AT_FDCWD as u64, path.as_ptr() as u64, 0);
    // An image file's two names, nothing holding it: renaming one onto the
    // other does nothing, both stay. Execute permission of image files
    // nothing holds: a 0644 file's missing, a directory's there.
    let (one, two) = (c"data/one".as_ptr() as u64, c"data/two".as_ptr() as u64);
    let renamed = guest::syscall4(__NR_renameat, AT_FDCWD as u64, one, AT_FDCWD as u64, two);
    let both = guest::stat(c"data/one", 0).is_ok() && guest::stat(c"data/two", 0).is_ok();
    println!("rename onto its other name: {renamed}, both there: {both}");
    let x_ok =
        |path: &core::ffi::CStr| guest::syscall3(__NR_access, path.as_ptr() as u64, X_OK as u64, 0);
    println!("X_OK: hello.txt {}, sub {}", x_ok(c"data/hello.txt"), x_ok(c"data/sub"));
    // Image directories nothing holds: a cwd two deep, its path's end from
    // the record's parents (the host's path starts elsewhere), and its
    // parent's after ".."; a rename within one and between two.
    let mut cwd = [0u8; 4096];
    let mut cwd_ends = |path: &core::ffi::CStr, end: &[u8]| {
        guest::syscall3(__NR_chdir, path.as_ptr() as u64, 0, 0);
        let n = guest::syscall3(__NR_getcwd, cwd.as_mut_ptr() as u64, cwd.len() as u64, 0);
        cwd[..(n.max(1) - 1) as usize].ends_with(end)
    };
    let deep = cwd_ends(c"lower/sub", b"/lower/sub");
    let up = cwd_ends(c"..", b"/lower");
    guest::syscall3(__NR_chdir, c"..".as_ptr() as u64, 0, 0);
    println!("cwd lower/sub: {deep}, then ..: {up}");
    let rename = |from: &core::ffi::CStr, to: &core::ffi::CStr| {
        let (from, to) = (from.as_ptr() as u64, to.as_ptr() as u64);
        guest::syscall4(__NR_renameat, AT_FDCWD as u64, from, AT_FDCWD as u64, to)
    };
    let within = rename(c"lower/b", c"lower/b2");
    let between = rename(c"lower/f", c"lower/sub/f");
    let there = |path: &core::ffi::CStr| guest::stat(path, 0).is_ok();
    let (b2, f) = (there(c"lower/b2") && !there(c"lower/b"), there(c"lower/sub/f"));
    println!("rename within {within} ({b2}), between {between} ({f})");
    links_through_proc();
    negative_lengths();
    0
}

/// A file of /proc, or an object, linked into the tree through /proc is
/// EXDEV (/proc is another file system on Linux): a pipe's write end
/// named in a directory would stay open for good, its reader never at
/// end of file. A file of the tree's /proc/self/fd/N links (Linux's too).
fn links_through_proc() {
    let link = |from: &core::ffi::CStr, to: &core::ffi::CStr| {
        let (from, to) = (from.as_ptr() as u64, to.as_ptr() as u64);
        let follow = AT_SYMLINK_FOLLOW as u64;
        guest::syscall6(__NR_linkat, AT_FDCWD as u64, from, AT_FDCWD as u64, to, follow, 0)
    };
    let (r, w) = guest::pipe(0);
    let pipe = link(guest::path!("/proc/self/fd/{w}").cstr(), c"data/pipe");
    guest::close(w);
    let eof = guest::read(r, &mut [0u8; 1]);
    guest::close(r);
    let stat = link(c"/proc/self/stat", c"data/stat");
    let file = guest::open(c"data/hello.txt", O_RDONLY);
    let tree = link(guest::path!("/proc/self/fd/{file}").cstr(), c"data/hello2");
    let (from, to) = (guest::path!("/proc/self/fd/{file}"), c"data/hello3".as_ptr() as u64);
    let from = from.cstr().as_ptr() as u64;
    let unfollowed = guest::syscall6(__NR_linkat, AT_FDCWD as u64, from, AT_FDCWD as u64, to, 0, 0);
    guest::close(file as u64);
    println!(
        "linked through /proc: a pipe {pipe}, then its read {eof}; /proc/self/stat {stat}; a file {tree}, its link itself {unfollowed}"
    );
}

/// A negative length to truncate or ftruncate is EINVAL, the size kept.
fn negative_lengths() {
    let flags = (O_RDWR | O_CREAT) as u64;
    let path = c"data/sized";
    let fd = guest::syscall4(__NR_openat, AT_FDCWD as u64, path.as_ptr() as u64, flags, 0o644);
    guest::write(fd as u64, b"abc");
    let f = guest::syscall3(__NR_ftruncate, fd as u64, -1i64 as u64, 0);
    let t = guest::syscall3(__NR_truncate, path.as_ptr() as u64, -1i64 as u64, 0);
    let size = guest::stat(path, 0).map_or(-1, |st| st.st_size);
    guest::close(fd as u64);
    println!("truncate to -1: ftruncate {f}, truncate {t}, size {size}");
}
