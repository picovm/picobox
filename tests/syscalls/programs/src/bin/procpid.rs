//! /proc/<pid>, as procps's ps, pgrep, and pkill read it: a child's
//! directory is listed in /proc, its stat names it and says whether it is
//! a zombie (once it has exited, not yet reaped), its status its parent, its
//! cmdline its arguments, and its exe its program; once reaped, its
//! directory is gone, and the next child's is its own. /proc/self/stat
//! is the running process's. /proc/self is a link to the process's
//! number, and each /proc/<pid> lists its names and has the mount table
//! /proc has.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{path, println, syscall3, syscall4};

guest::entry!(main);

/// /proc/`pid`/`file`'s bytes, if it opens.
fn read<'a>(pid: i64, file: &str, buf: &'a mut [u8; 512]) -> Option<&'a [u8]> {
    let fd = guest::open(path!("/proc/{pid}/{file}").cstr(), O_RDONLY);
    if fd < 0 {
        return None;
    }
    let n = guest::read(fd as u64, buf);
    guest::close(fd as u64);
    Some(&buf[..n.max(0) as usize])
}

/// Whether /proc lists `name`.
fn is_listed(name: &[u8]) -> bool {
    has_entry(c"/proc", name)
}

/// Whether directory `dir` lists `name`.
fn has_entry(dir: &core::ffi::CStr, name: &[u8]) -> bool {
    let fd = guest::open(dir, O_RDONLY | O_DIRECTORY);
    if fd < 0 {
        return false;
    }
    let fd = fd as u64;
    let mut buf = [0u8; 8192];
    let mut found = false;
    loop {
        let n = syscall3(__NR_getdents64, fd, buf.as_mut_ptr() as u64, buf.len() as u64);
        if n <= 0 {
            break;
        }
        let mut at = 0;
        while at < n as usize {
            let len = u16::from_le_bytes([buf[at + 16], buf[at + 17]]) as usize;
            let entry = &buf[at + 19..at + len];
            found |= entry.split(|&b| b == 0).next() == Some(name);
            at += len;
        }
    }
    guest::close(fd);
    found
}

/// Whether `dir` lists each of `names`.
fn has_entries(dir: &core::ffi::CStr, names: &[&str]) -> bool {
    names.iter().all(|name| has_entry(dir, name.as_bytes()))
}

/// File `path`'s bytes, as many as `buf` holds, if it opens.
fn read_all<'a>(path: &core::ffi::CStr, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let fd = guest::open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut len = 0;
    loop {
        let n = guest::read(fd as u64, &mut buf[len..]);
        if n <= 0 {
            break;
        }
        len += n as usize;
    }
    guest::close(fd as u64);
    Some(&buf[..len])
}

/// Whether files `a` and `b` read the same, both opening.
fn is_same(a: &core::ffi::CStr, b: &core::ffi::CStr) -> bool {
    let (mut x, mut y) = ([0u8; 16384], [0u8; 16384]);
    let a = read_all(a, &mut x);
    a.is_some() && a == read_all(b, &mut y)
}

/// The names a process's directory lists, any process's.
const PID_NAMES: [&str; 7] = ["cmdline", "comm", "exe", "mountinfo", "mounts", "stat", "status"];

/// The state letter in a stat line, after its name in parentheses.
fn state(stat: &[u8]) -> char {
    let end = stat.iter().rposition(|&b| b == b')').unwrap();
    stat[end + 2] as char
}

/// Show what /proc says of `pid`.
fn show(pid: i64, when: &str) {
    let mut buf = [0u8; 512];
    // This program's name, as it was run (the VM runs it as another).
    let me = guest::args().next().unwrap().to_bytes();
    let name = me.rsplit(|&b| b == b'/').next().unwrap();
    // Its name only while it runs: pbox's is its threads', gone with them
    // (a known difference from Linux).
    let stat = read(pid, "stat", &mut buf).map(|s| {
        let named = path!("{pid} ({})", core::str::from_utf8(name).unwrap());
        let zombie = state(s) == 'Z';
        (
            s.starts_with(path!("{pid} (").cstr().to_bytes()),
            zombie,
            zombie || s.starts_with(named.cstr().to_bytes()),
        )
    });
    let status = read(pid, "status", &mut buf).map(|s| {
        let parent = path!("PPid:\t{}\n", syscall3(__NR_getpid, 0, 0, 0));
        s.windows(parent.cstr().to_bytes().len()).any(|w| w == parent.cstr().to_bytes())
    });
    let cmdline = read(pid, "cmdline", &mut buf).map(|s| s.ends_with(b"child\0"));
    let mut link = [0u8; 256];
    let exe = path!("/proc/{pid}/exe");
    let n = syscall4(
        __NR_readlinkat,
        AT_FDCWD as u64,
        exe.cstr().as_ptr() as u64,
        link.as_mut_ptr() as u64,
        256,
    );
    let exe = n > 0 && link[..n as usize].ends_with(name);
    let listed = is_listed(path!("{pid}").cstr().to_bytes());
    println!(
        "{when}: listed {listed}, stat {stat:?}, parent {status:?}, cmdline {cmdline:?}, exe {exe}"
    );
}

fn main() -> u64 {
    // The child, run again: until the pipe (fd 9) ends.
    if guest::args().nth(1).is_some_and(|a| a.to_bytes() == b"child") {
        guest::read(9, &mut [0]);
        return 0;
    }
    let mut buf = [0u8; 512];
    let me = syscall3(__NR_getpid, 0, 0, 0);
    let mine = read(-1, "", &mut buf).is_none(); // no /proc/-1
    let own = read(me, "stat", &mut [0; 512])
        .is_some_and(|s| s.starts_with(path!("{me} (").cstr().to_bytes()));
    let selfs = guest::open(c"/proc/self/stat", O_RDONLY) as u64;
    let n = guest::read(selfs, &mut buf);
    let selfs = buf[..n.max(0) as usize].starts_with(path!("{me} (").cstr().to_bytes());
    println!("no /proc/-1 {mine}; its own {own}; /proc/self/stat its own {selfs}");
    // Its names in the image too, beside the processes.
    println!("/proc lists self {}, cpuinfo {}", is_listed(b"self"), is_listed(b"cpuinfo"));
    // /proc/self: a link to the process's number, a directory through it.
    let mut link = [0u8; 32];
    let (at, path) = (AT_FDCWD as u64, c"/proc/self".as_ptr() as u64);
    let n = syscall4(__NR_readlinkat, at, path, link.as_mut_ptr() as u64, link.len() as u64);
    let its_pid = n > 0 && link[..n as usize] == *path!("{me}").cstr().to_bytes();
    let mode = |flags| guest::stat(c"/proc/self", flags).map_or(0, |st| st.st_mode & S_IFMT);
    let (dir, link) = (mode(0) == S_IFDIR, mode(AT_SYMLINK_NOFOLLOW) == S_IFLNK);
    println!("/proc/self links to its pid {its_pid}, a directory {dir}, itself a link {link}");
    let pids = path!("/proc/{me}/mounts");
    let mounts =
        is_same(c"/proc/mounts", c"/proc/self/mounts") && is_same(c"/proc/mounts", pids.cstr());
    let pids = path!("/proc/{me}/mountinfo");
    let mountinfo = is_same(c"/proc/self/mountinfo", pids.cstr());
    println!("/proc/mounts, self's, and <pid>'s the same {mounts}; mountinfo {mountinfo}");
    let own = ["fd", "maps", "task"];
    let names = has_entries(c"/proc/self", &PID_NAMES) && has_entries(c"/proc/self", &own);
    println!("/proc/self lists its names {names}");
    for round in ["first", "second"] {
        let (r, w) = guest::pipe(0);
        let child = guest::fork();
        if child == 0 {
            // Exec'd again as "procpid child", it waits for the pipe's end.
            let me = guest::args().next().unwrap();
            let argv = [me.as_ptr(), c"child".as_ptr(), core::ptr::null()];
            let envp = [core::ptr::null::<u8>()];
            syscall3(__NR_dup2, r, 9, 0);
            guest::close(w);
            syscall3(__NR_execve, me.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64);
            guest::exit(1);
        }
        guest::close(r);
        // Its exec done once its cmdline says so.
        // Its exec done once its cmdline is its arguments (a while: if it
        // never is, the lines below say so).
        let me = guest::args().next().unwrap().to_bytes();
        let argv =
            |s: &[u8]| s.len() == me.len() + 7 && s.starts_with(me) && s.ends_with(b"\0child\0");
        for _ in 0..100_000 {
            if read(child, "cmdline", &mut buf).is_some_and(argv) {
                break;
            }
            syscall3(__NR_sched_yield, 0, 0, 0);
        }
        show(child, round);
        let names = has_entries(path!("/proc/{child}").cstr(), &PID_NAMES);
        let mounts = is_same(c"/proc/mounts", path!("/proc/{child}/mounts").cstr());
        println!("{round}: lists its names {names}, its mounts /proc's {mounts}");
        guest::close(w);
        let mut info = [0u8; 128];
        let (flags, id) = (WEXITED | WNOWAIT, child as u64);
        syscall4(__NR_waitid, P_PID as u64, id, info.as_mut_ptr() as u64, flags as u64);
        show(child, "exited");
        let names = has_entries(path!("/proc/{child}").cstr(), &PID_NAMES);
        println!("exited: lists its names {names}");
        guest::wait(child);
        let gone = guest::stat(path!("/proc/{child}").cstr(), 0).is_err();
        let listed = is_listed(path!("{child}").cstr().to_bytes());
        println!("reaped: /proc/<pid> gone {gone}, listed {listed}");
    }
    0
}
