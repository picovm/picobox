//! A mapping larger than the VM's RAM works as long as little of it is
//! touched: pages are allocated on first use.

#![no_std]
#![no_main]

use guest::linux::*;

guest::entry!(main);

const SIZE: u64 = 1 << 30;

fn main() -> u64 {
    let (prot, flags) = (PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS);
    let mmap = |len: u64| unsafe {
        guest::syscall6(__NR_mmap, 0, len, prot as u64, flags as u64, u64::MAX, 0)
    };
    let base = mmap(SIZE) as *mut u64;
    let mut sum = 0;
    for i in 0..16 {
        let p = unsafe { base.byte_add((i * (SIZE / 16)) as usize) };
        unsafe { p.write(i) };
        sum += unsafe { p.read() } + unsafe { p.add(1).read() }; // the rest reads as zero
    }
    guest::println!("sum {sum}");
    guest::println!(
        "munmap {}",
        guest::syscall3(__NR_munmap, base as u64, SIZE, 0)
    );
    let again = mmap(4096) as *mut u64;
    guest::println!("fresh page reads {}", unsafe { again.read() });

    // mremap: growing keeps the contents, wherever the mapping goes.
    unsafe { again.write(42) };
    let blocker = mmap(4096); // likely right after, so it must move
    let grown = unsafe {
        guest::syscall6(
            __NR_mremap,
            again as u64,
            4096,
            4 * 4096,
            MREMAP_MAYMOVE as u64,
            0,
            0,
        )
    } as *mut u64;
    let last = unsafe { grown.byte_add(3 * 4096) };
    unsafe { last.write(7) };
    guest::println!("grown: {} {}", unsafe { grown.read() }, unsafe {
        last.read()
    });
    let shrunk = unsafe { guest::syscall6(__NR_mremap, grown as u64, 4 * 4096, 4096, 0, 0, 0) };
    guest::println!(
        "shrunk in place: {}, still {}",
        shrunk == grown as i64,
        unsafe { grown.read() }
    );
    let _ = blocker;
    0
}
