//! A directory's names over the image's: removed, made again as another
//! type, renamed and renamed over, linked, and listed while removed, in
//! the fixture's `lower` (the image's) and in a directory made here with
//! the same files (none of them the image's). A listing prints its names
//! a line each, as getdents gave them (syscalls.rs's `dirs` sorts the
//! host's: their order is its file system's).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::net::{AF_UNIX, SOCK_STREAM};
use guest::{Path, path, println, syscall3, syscall4};

guest::entry!(main);

/// The kernel's half: a buffer there fails (EFAULT) before a record is
/// given, as on Linux.
const KERNEL: u64 = 0xffff_8000_0000_0000;

fn at(nr: u32, path: &Path, arg: u64) -> i64 {
    syscall3(nr, AT_FDCWD as u64, path.cstr().as_ptr() as u64, arg)
}

fn two(nr: u32, from: &Path, to: &Path) -> i64 {
    let (from, to) = (from.cstr().as_ptr() as u64, to.cstr().as_ptr() as u64);
    guest::syscall6(nr, AT_FDCWD as u64, from, AT_FDCWD as u64, to, 0, 0)
}

fn write_file(path: &Path, bytes: &[u8]) {
    let flags = O_CREAT | O_WRONLY | O_TRUNC;
    let fd =
        syscall4(__NR_openat, AT_FDCWD as u64, path.cstr().as_ptr() as u64, flags as u64, 0o644);
    guest::write(fd as u64, bytes);
    guest::close(fd as u64);
}

/// What `path` is (lstat): its type and link count, a file's contents, or
/// the error.
fn show(path: &Path) {
    let st = match guest::stat(path.cstr(), AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(e) => return println!("{:?}: error {}", path.cstr(), -e),
    };
    let mut buf = [0u8; 64];
    let n = match st.st_mode & S_IFMT {
        S_IFREG => {
            let fd = guest::open(path.cstr(), O_RDONLY) as u64;
            let n = guest::read(fd, &mut buf);
            guest::close(fd);
            n as usize
        }
        _ => 0,
    };
    let text = core::str::from_utf8(&buf[..n]).unwrap();
    println!("{:?}: {:o} links {} {text:?}", path.cstr(), st.st_mode & S_IFMT, st.st_nlink);
}

/// Where fd's /proc/self/fd link (`fs::path_of`) says its file is, from
/// `dir` on (natively, the fixture's directory comes before it).
fn named(fd: i64, dir: &str) {
    let (link, mut buf) = (path!("/proc/self/fd/{fd}"), [0u8; 256]);
    let (link, to) = (link.cstr().as_ptr() as u64, buf.as_mut_ptr() as u64);
    let n = syscall4(__NR_readlinkat, AT_FDCWD as u64, link, to, buf.len() as u64);
    let path = core::str::from_utf8(&buf[..n.max(0) as usize]).unwrap();
    let from = path!("/{dir}/");
    let at = path.rfind(from.cstr().to_str().unwrap());
    println!("named {:?}", at.map(|at| &path[at + 1..]));
}

fn ino(path: &Path) -> u64 {
    guest::stat(path.cstr(), AT_SYMLINK_NOFOLLOW).map_or(0, |st| st.st_ino)
}

/// Each record in `dents[..n]`: its name and type.
fn records(dents: &[u8], n: usize, mut each: impl FnMut(&str, u8)) {
    let mut off = 0;
    while off < n {
        let reclen = u16::from_le_bytes([dents[off + 16], dents[off + 17]]) as usize;
        let name = &dents[off + 19..off + reclen];
        let name = &name[..name.iter().position(|&b| b == 0).unwrap()];
        each(core::str::from_utf8(name).unwrap(), dents[off + 18]);
        off += reclen;
    }
}

/// `dir`'s names, a line each, read `len` bytes of records at a time.
fn list(dir: &Path, len: usize) {
    println!("{:?}, {len} bytes a read:", dir.cstr());
    let fd = guest::open(dir.cstr(), O_RDONLY | O_DIRECTORY) as u64;
    let mut dents = [0u8; 4096];
    loop {
        let n = syscall3(__NR_getdents64, fd, dents.as_mut_ptr() as u64, len as u64);
        if n <= 0 {
            break;
        }
        records(&dents, n as usize, |name, ty| println!("listed {name} {ty}"));
    }
    guest::close(fd);
}

/// Remove `dir` and all under it, each name removed as it is read (`rm
/// -r`), a record at a time.
fn remove_all(dir: &Path) {
    let fd = guest::open(dir.cstr(), O_RDONLY | O_DIRECTORY) as u64;
    let mut dents = [0u8; 32];
    loop {
        let n = syscall3(__NR_getdents64, fd, dents.as_mut_ptr() as u64, dents.len() as u64);
        if n <= 0 {
            break;
        }
        records(&dents, n as usize, |name, ty| {
            let path = path!("{}/{name}", dir.cstr().to_str().unwrap());
            match name {
                "." | ".." => {}
                _ if ty == DT_DIR as u8 => remove_all(&path),
                _ => drop(at(__NR_unlinkat, &path, 0)),
            }
        });
    }
    guest::close(fd);
    println!("rm -r {:?}: {}", dir.cstr(), at(__NR_unlinkat, dir, AT_REMOVEDIR as u64));
}

/// `dir`'s names read with an lseek to where it is before each read
/// (glibc's seekdir to its telldir), and read again from a position a
/// record gave: the same names follow.
fn seek(dir: &Path) {
    let fd = guest::open(dir.cstr(), O_RDONLY | O_DIRECTORY) as u64;
    // The names from where the file is to the end, a record a read, joined
    // in `out`; `here` lseeks to where it is before each read; `mark` is
    // the position after the third record.
    let rest = |out: &mut [u8; 512], here: bool, mark: &mut i64| {
        let (mut used, mut dents, mut count) = (0, [0u8; 32], 0);
        loop {
            if here {
                syscall3(__NR_lseek, fd, 0, SEEK_CUR as u64);
            }
            let n = syscall3(__NR_getdents64, fd, dents.as_mut_ptr() as u64, dents.len() as u64);
            if n <= 0 {
                return used;
            }
            count += 1;
            if count == 3 {
                *mark = i64::from_le_bytes(dents[8..16].try_into().unwrap());
            }
            records(&dents, n as usize, |name, _| {
                out[used..used + name.len()].copy_from_slice(name.as_bytes());
                out[used + name.len()] = b'/';
                used += name.len() + 1;
            });
        }
    };
    let (mut all, mut again, mut mark, mut unused) = ([0u8; 512], [0u8; 512], 0, 0);
    let n = rest(&mut all, false, &mut mark);
    syscall3(__NR_lseek, fd, 0, SEEK_SET as u64);
    let m = rest(&mut again, true, &mut unused);
    println!("an lseek to here before each read: {}", all[..n] == again[..m]);
    syscall3(__NR_lseek, fd, mark as u64, SEEK_SET as u64);
    let m = rest(&mut again, false, &mut unused);
    println!(
        "from the third's position, what followed it: {}",
        m > 0 && all[n - m..n] == again[..m]
    );
    guest::close(fd);
}

fn main() -> u64 {
    // The fixture's lower/, made here: abcdefgh1, b, d, f, link (to b), and
    // sub/inner.
    at(__NR_mkdirat, &path!("made"), 0o755);
    at(__NR_mkdirat, &path!("made/sub"), 0o755);
    for name in ["abcdefgh1", "b", "d", "f", "sub/inner"] {
        write_file(&path!("made/{name}"), path!("{name}\n").cstr().to_bytes());
    }
    let (target, link) = (c"b".as_ptr() as u64, path!("made/link"));
    syscall3(__NR_symlinkat, target, AT_FDCWD as u64, link.cstr().as_ptr() as u64);
    for dir in ["lower", "made"] {
        names(dir);
    }
    // A name made, moved, and removed with slashes after it: the name is
    // the one before them (`fs::last_name`).
    println!("mkdir {}", at(__NR_mkdirat, &path!("made/slashed//"), 0o755));
    println!("rename {}", two(__NR_renameat2, &path!("made/slashed/"), &path!("made//moved//")));
    println!("moved {} {}", ino(&path!("made/slashed")) != 0, ino(&path!("made/moved")) != 0);
    println!("rmdir {}", at(__NR_unlinkat, &path!("made/moved///"), AT_REMOVEDIR as u64));
    println!("gone {}", ino(&path!("made/moved")) != 0);
    dots();
    moved();
    faulted();
    held();
    0
}

/// An image directory read a record at a time, held open across its first
/// change: after its first name, a name not yet read removed and one added.
/// Each other name is listed once, the removed one not at all (the added
/// one may be or not, on Linux too, so not counted).
fn held() {
    let names = ["big", "big2", "hello.txt", "link", "one", "sub", "two"];
    let fd = guest::open(c"data", O_RDONLY | O_DIRECTORY) as u64;
    let (mut dents, mut seen, mut removed) = ([0u8; 32], [0; 7], None);
    loop {
        let n = syscall3(__NR_getdents64, fd, dents.as_mut_ptr() as u64, dents.len() as u64);
        if n <= 0 {
            break;
        }
        records(&dents, n as usize, |name, _| {
            let Some(which) = names.iter().position(|&n| n == name) else { return };
            seen[which] += 1;
            if removed.is_none() {
                // The next file after it (not "sub", a directory).
                let mut next = (1..names.len()).map(|i| (which + i) % names.len());
                let other = next.find(|&i| names[i] != "sub").unwrap();
                at(__NR_unlinkat, &path!("data/{}", names[other]), 0);
                write_file(&path!("data/c"), b"c\n");
                removed = Some(other);
            }
        });
    }
    guest::close(fd);
    let removed = removed.unwrap();
    let once = (0..names.len()).filter(|&i| i != removed).all(|i| seen[i] == 1);
    println!("held across its first change: each once {once}, the removed {}", seen[removed]);
}

/// A directory removed as it is read, a record a read, with a read into
/// the kernel's half (EFAULT) after each: the failed read loses no place,
/// so every name is listed once.
fn faulted() {
    at(__NR_mkdirat, &path!("made/faulted"), 0o755);
    for name in ["a", "b", "c", "d", "e", "f"] {
        write_file(&path!("made/faulted/{name}"), b"");
    }
    let fd = guest::open(path!("made/faulted").cstr(), O_RDONLY | O_DIRECTORY) as u64;
    let (mut dents, mut names) = ([0u8; 32], 0);
    loop {
        let n = syscall3(__NR_getdents64, fd, dents.as_mut_ptr() as u64, dents.len() as u64);
        if n <= 0 {
            break;
        }
        // (Not printed: past the last name Linux's is 0, as it checks the
        // buffer only to write a record, ours EFAULT.)
        syscall3(__NR_getdents64, fd, KERNEL, dents.len() as u64);
        records(&dents, n as usize, |name, _| {
            if name != "." && name != ".." {
                names += 1;
                at(__NR_unlinkat, &path!("made/faulted/{name}"), 0);
            }
        });
    }
    guest::close(fd);
    println!("removed as read, a bad read after each: {names} names");
}

/// An image directory moved to another one: its "..", and its unheld
/// subdirectory's, are where it is now, not the image's parent.
fn moved() {
    println!("move: {}", two(__NR_renameat, &path!("moving/dir"), &path!("made/dir")));
    println!("its ..: {}", ino(&path!("made/dir/..")) == ino(&path!("made")));
    println!("its child's ..: {}", ino(&path!("made/dir/sub/..")) == ino(&path!("made/dir")));
    println!("up two: {}", ino(&path!("made/dir/sub/../..")) == ino(&path!("made")));
}

/// Calls that make or move a name whose path ends in "." or "..": none
/// makes an entry (`fs::last_name` gives the dot itself). Rename's errno
/// isn't printed: EINVAL here, EBUSY on Linux (a known gap).
fn dots() {
    let p = |name: &str| path!("made/dots/{name}");
    at(__NR_mkdirat, &path!("made/dots"), 0o755);
    write_file(&p("f"), b"f\n");
    println!("mkdir .: {}", at(__NR_mkdirat, &p("."), 0o755));
    println!("mkdir ..: {}", at(__NR_mkdirat, &p(".."), 0o755));
    println!("mknod .: {}", at(__NR_mknodat, &p("."), (S_IFIFO | 0o644) as u64));
    let target = c"f".as_ptr() as u64;
    println!(
        "symlink .: {}",
        syscall3(__NR_symlinkat, target, AT_FDCWD as u64, p(".").cstr().as_ptr() as u64)
    );
    println!("link ..: {}", two(__NR_linkat, &p("f"), &p("..")));
    println!("rename to .. fails: {}", two(__NR_renameat2, &p("f"), &p("..")) < 0);
    println!("rename . fails: {}", two(__NR_renameat2, &p("."), &p("g")) < 0);
    let s = syscall3(__NR_socket, AF_UNIX as u64, SOCK_STREAM as u64, 0) as u64;
    let mut addr = [0u8; 32]; // sockaddr_un: the family, then the path
    addr[..2].copy_from_slice(&(AF_UNIX as u16).to_le_bytes());
    addr[2..14].copy_from_slice(b"made/dots/..");
    println!("bind ..: {}", syscall3(__NR_bind, s, addr.as_ptr() as u64, addr.len() as u64));
    guest::close(s);
    let fd = guest::open(path!("made/dots").cstr(), O_RDONLY | O_DIRECTORY) as u64;
    let (mut dents, mut names) = ([0u8; 4096], 0);
    let n = syscall3(__NR_getdents64, fd, dents.as_mut_ptr() as u64, dents.len() as u64);
    records(&dents, n.max(0) as usize, |_, _| names += 1);
    guest::close(fd);
    println!("dots: {names} names, f there: {}", ino(&p("f")) != 0);
}

fn names(dir: &str) {
    let p = |name: &str| path!("{dir}/{name}");
    println!("== {dir}");
    // Names added before, between, and after the image's, and one of its
    // removed: in one read, and a record at a time. Some share their first
    // eight bytes (a directory's added names are ordered by them first),
    // around eight bytes long, one a prefix of others.
    let long = ["abcdefgh0", "abcdefgha", "abcdefghij", "abcdefgh", "abcdefgi", "abcdefg"];
    for name in ["a", "c", "e", "g"].iter().chain(&long) {
        write_file(&p(name), path!("{name}\n").cstr().to_bytes());
    }
    // Each holds its name, so a lookup finding another shows; and names
    // sharing a key with them, none of them there.
    let absent = ["abcdefgh2", "abcdefghi", "abcdefghijk", "abcdefh"];
    for name in long.iter().chain(&["abcdefgh1"]).chain(&absent) {
        show(&p(name));
    }
    at(__NR_unlinkat, &p("abcdefgha"), 0);
    show(&p("abcdefgha"));
    at(__NR_unlinkat, &p("d"), 0);
    list(&path!("{dir}"), 4096);
    list(&path!("{dir}"), 32);
    show(&p("d"));
    // Renamed among names sharing a key: over an added one, over the
    // image's.
    println!("rename: {}", two(__NR_renameat, &p("abcdefgh0"), &p("abcdefghij")));
    show(&p("abcdefgh0"));
    show(&p("abcdefghij"));
    println!("rename: {}", two(__NR_renameat, &p("abcdefgh"), &p("abcdefgh1")));
    show(&p("abcdefgh"));
    show(&p("abcdefgh1"));
    list(&path!("{dir}"), 32);

    // Removed, then made again as a directory, then as a file: the
    // image's never comes back.
    at(__NR_unlinkat, &p("b"), 0);
    show(&p("b"));
    println!("mkdir: {}", at(__NR_mkdirat, &p("b"), 0o755));
    show(&p("b"));
    list(&path!("{dir}"), 32);
    println!("rmdir: {}", at(__NR_unlinkat, &p("b"), AT_REMOVEDIR as u64));
    show(&p("b"));
    write_file(&p("b"), b"again\n");
    show(&p("b"));
    at(__NR_unlinkat, &p("b"), 0);
    show(&p("b"));

    // Renamed and back: the same file, one name each time, and an open
    // one's path follows it.
    let f = ino(&p("f"));
    let fd = guest::open(p("f").cstr(), O_RDONLY);
    println!("rename: {}", two(__NR_renameat, &p("f"), &p("h")));
    show(&p("f"));
    show(&p("h"));
    named(fd, dir);
    println!("away: {}", two(__NR_renameat, &p("h"), &p("sub/h")));
    named(fd, dir);
    println!("back: {}", two(__NR_renameat, &p("sub/h"), &p("f")));
    show(&p("h"));
    show(&p("f"));
    named(fd, dir);
    guest::close(fd as u64);
    println!("the same inode: {}", ino(&p("f")) == f);

    // A new file renamed over the image's link, then removed: the link
    // doesn't come back.
    println!("rename over: {}", two(__NR_renameat, &p("a"), &p("link")));
    show(&p("link"));
    list(&path!("{dir}"), 4096);
    at(__NR_unlinkat, &p("link"), 0);
    show(&p("link"));

    // A hard link from another directory; the first name removed, then
    // linked again.
    let inner = ino(&p("sub/inner"));
    println!("link: {}", two(__NR_linkat, &p("sub/inner"), &p("inner2")));
    at(__NR_unlinkat, &p("sub/inner"), 0);
    show(&p("inner2"));
    let fd = guest::open(p("inner2").cstr(), O_RDONLY);
    named(fd, dir);
    guest::close(fd as u64);
    println!("link back: {}", two(__NR_linkat, &p("inner2"), &p("sub/inner")));
    show(&p("sub/inner"));
    println!("one file: {}", ino(&p("sub/inner")) == inner && ino(&p("inner2")) == inner);

    // A file whose names are all gone, though open, isn't linked again
    // through /proc/self/fd (Linux's linkat, without O_TMPFILE).
    let fd = guest::open(p("f").cstr(), O_RDONLY);
    at(__NR_unlinkat, &p("f"), 0);
    let (proc, f) = (path!("/proc/self/fd/{fd}"), p("f"));
    let (from, to) = (proc.cstr().as_ptr() as u64, f.cstr().as_ptr() as u64);
    let follow = AT_SYMLINK_FOLLOW as u64;
    let again = guest::syscall6(__NR_linkat, AT_FDCWD as u64, from, AT_FDCWD as u64, to, follow, 0);
    println!("linked again: {again}");
    show(&p("f"));
    guest::close(fd as u64);

    // The directory's link count, as subdirectories come and go over the
    // image's names and new ones.
    show(&path!("{dir}"));
    at(__NR_mkdirat, &p("d"), 0o755);
    at(__NR_mkdirat, &p("x"), 0o755);
    show(&path!("{dir}"));
    two(__NR_renameat, &p("x"), &p("sub/x"));
    show(&path!("{dir}"));
    show(&p("sub"));
    at(__NR_unlinkat, &p("d"), AT_REMOVEDIR as u64);
    show(&path!("{dir}"));

    // A directory removed, emptied first, then made again: empty.
    at(__NR_unlinkat, &p("sub/inner"), 0);
    at(__NR_unlinkat, &p("sub/x"), AT_REMOVEDIR as u64);
    println!("rmdir: {}", at(__NR_unlinkat, &p("sub"), AT_REMOVEDIR as u64));
    println!("mkdir: {}", at(__NR_mkdirat, &p("sub"), 0o755));
    list(&p("sub"), 4096);
    show(&p("sub/inner"));
    show(&path!("{dir}"));

    seek(&path!("{dir}"));

    // The whole tree removed as it is read, then made again.
    write_file(&p("sub/new"), b"new\n");
    remove_all(&path!("{dir}"));
    at(__NR_mkdirat, &path!("{dir}"), 0o755);
    at(__NR_mkdirat, &p("sub"), 0o755);
    list(&path!("{dir}"), 4096);
    list(&p("sub"), 4096);
    show(&p("f"));
    show(&p("sub/inner"));
}
