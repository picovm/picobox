//! execve replaces the program and closes the fds marked close-on-exec,
//! keeping the others. Runs itself again with an argument.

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
        return 0;
    }
    let cloexec = guest::open(c"data/hello.txt", O_RDONLY | O_CLOEXEC);
    let plain = guest::open(c"data/hello.txt", O_RDONLY);
    println!("before exec: fds {cloexec} and {plain}");
    let me = guest::args().next().unwrap();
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
