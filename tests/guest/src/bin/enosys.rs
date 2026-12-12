//! An unknown syscall must fail with -ENOSYS, each time: exits with 38.
//! A path under /proc that isn't there is asked for twice too, and a
//! socket of a family not there, and an arch_prctl code not there.

#![no_std]
#![no_main]

use linux_raw_sys::general::{__NR_arch_prctl, __NR_socket};
use linux_raw_sys::net::{AF_PACKET, SOCK_RAW};

guest::entry!(main);

fn main() -> u64 {
    let _ = guest::stat(c"/proc/no-such-file", 0);
    let _ = guest::stat(c"/proc/no-such-file", 0);
    // No terminals: tmux and expect would fail here.
    let _ = guest::stat(c"/dev/ptmx", 0);
    let _ = guest::syscall3(__NR_socket, AF_PACKET as u64, SOCK_RAW as u64, 0);
    let _ = guest::syscall3(__NR_arch_prctl, 0x9999, 0, 0);
    guest::syscall3(999, 0, 0, 0);
    -guest::syscall3(999, 0, 0, 0) as u64
}
