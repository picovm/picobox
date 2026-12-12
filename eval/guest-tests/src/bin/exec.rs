//! execve replaces the program and closes the fds marked close-on-exec,
//! keeping the others. Runs itself again with an argument, by a relative
//! path to a hard link: /proc/self/exe is still absolute (glibc's ld.so
//! asserts it).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

fn main() -> u64 {
    let fd_open = |fd| syscall3(__NR_fcntl, fd, F_GETFD as u64, 0) >= 0;
    if guest::args().count() > 1 {
        println!(
            "after exec: fd 3 open: {}, fd 4 open: {}",
            fd_open(3),
            fd_open(4)
        );
        let mut link = [0u8; 256];
        let exe = c"/proc/self/exe".as_ptr() as u64;
        let at = AT_FDCWD as u64;
        let n = guest::syscall4(__NR_readlinkat, at, exe, link.as_mut_ptr() as u64, 256);
        println!("exe absolute: {}", n > 0 && link[0] == b'/');
        return 0;
    }
    let cloexec = guest::open(c"data/hello.txt", O_RDONLY | O_CLOEXEC);
    let plain = guest::open(c"data/hello.txt", O_RDONLY);
    println!("before exec: fds {cloexec} and {plain}");
    // As ./b from its directory, b a hard link to a copy of this program
    // whose first name is gone: /proc/self/exe is still absolute, though no
    // directory lists the name the file was made with.
    let from = guest::open(guest::args().next().unwrap(), O_RDONLY) as u64;
    let to = guest::open(c"data/a", O_WRONLY | O_CREAT) as u64;
    syscall3(__NR_fchmod, to, 0o755, 0);
    let mut buf = [0u8; 4096];
    loop {
        let n = guest::read(from, &mut buf);
        if n <= 0 {
            break;
        }
        guest::write(to, &buf[..n as usize]);
    }
    guest::close(to);
    let at = AT_FDCWD as u64;
    let (a, b) = (c"data/a".as_ptr() as u64, c"data/sub/b".as_ptr() as u64);
    guest::syscall6(__NR_linkat, at, a, at, b, 0, 0);
    syscall3(__NR_unlinkat, at, a, 0);
    syscall3(__NR_chdir, c"data/sub".as_ptr() as u64, 0, 0);
    let me = c"./b";
    let argv = [me.as_ptr(), c"again".as_ptr(), core::ptr::null()];
    let envp = [core::ptr::null::<u8>()];
    let ret = syscall3(
        __NR_execve,
        me.as_ptr() as u64,
        argv.as_ptr() as u64,
        envp.as_ptr() as u64,
    );
    println!("execve failed: {ret}");
    1
}
