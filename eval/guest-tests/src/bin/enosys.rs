//! An unknown syscall must fail with -ENOSYS, each time: exits with 38.

#![no_std]
#![no_main]

guest::entry!(main);

fn main() -> u64 {
    guest::syscall3(999, 0, 0, 0);
    -guest::syscall3(999, 0, 0, 0) as u64
}
