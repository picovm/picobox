//! An unknown syscall must fail with -ENOSYS: exits with 38.

#![no_std]
#![no_main]

tests::entry!(main);

fn main() -> u64 {
    tests::syscall3(999, 0, 0, 0).wrapping_neg()
}
