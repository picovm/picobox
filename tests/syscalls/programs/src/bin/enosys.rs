//! An unknown syscall must fail with -ENOSYS, each time: exits with 38.
//! A path under /proc that isn't there is asked for twice too, and a
//! socket of a family not there, an arch_prctl code not there, and the
//! options, flags, and commands of other calls that aren't there.

#![no_std]
#![no_main]

use linux_raw_sys::general::*;
use linux_raw_sys::net::{AF_PACKET, SOCK_RAW};

guest::entry!(main);

fn main() -> u64 {
    let _ = guest::stat(c"/proc/no-such-file", 0);
    let _ = guest::stat(c"/proc/no-such-file", 0);
    // No terminals: tmux and expect would fail here.
    let _ = guest::stat(c"/dev/ptmx", 0);
    let _ = guest::syscall3(__NR_socket, AF_PACKET as u64, SOCK_RAW as u64, 0);
    let _ = guest::syscall3(__NR_arch_prctl, 0x9999, 0, 0);
    let _ = guest::syscall6(__NR_futex, 0, 99, 0, 0, 0, 0);
    let dir = guest::open(c"/", O_RDONLY) as u64;
    let _ = guest::syscall3(__NR_lseek, dir, 0, 99);
    let _ = guest::syscall3(__NR_fcntl, dir, 9999, 0);
    const PR_CAP_AMBIENT: u64 = 47;
    let _ = guest::syscall3(__NR_prctl, PR_CAP_AMBIENT, 0, 0);
    let (old, new) = (c"/no-such-file", c"/no-such-file-either");
    let at = AT_FDCWD as u64;
    let exchange = RENAME_EXCHANGE as u64;
    let _ = guest::syscall6(
        __NR_renameat2,
        at,
        old.as_ptr() as u64,
        at,
        new.as_ptr() as u64,
        exchange,
        0,
    );
    // Its directory isn't there, so the host makes no device either.
    let _ = guest::syscall3(
        __NR_mknod,
        c"/no-such-dir/dev".as_ptr() as u64,
        (S_IFCHR | 0o600) as u64,
        0,
    );
    guest::syscall3(999, 0, 0, 0);
    -guest::syscall3(999, 0, 0, 0) as u64
}
