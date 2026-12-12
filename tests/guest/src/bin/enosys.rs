//! An unknown syscall must fail with -ENOSYS, each time: exits with 38.
//! A path under /proc that isn't there is asked for twice too.

#![no_std]
#![no_main]

guest::entry!(main);

fn main() -> u64 {
    let _ = guest::stat(c"/proc/no-such-file", 0);
    let _ = guest::stat(c"/proc/no-such-file", 0);
    guest::syscall3(999, 0, 0, 0);
    -guest::syscall3(999, 0, 0, 0) as u64
}
