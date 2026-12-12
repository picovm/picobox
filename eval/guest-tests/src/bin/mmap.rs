//! A mapping larger than the VM's RAM works as long as little of it is
//! touched: pages are allocated on first use.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;

guest::entry!(main);

const SIZE: u64 = 1 << 30;

fn main() -> u64 {
    let (prot, flags) = (PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS);
    let mmap =
        |len: u64| guest::syscall6(__NR_mmap, 0, len, prot as u64, flags as u64, u64::MAX, 0);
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

    // MADV_DONTNEED drops a private page: it is gone (mincore) and reads
    // as zero again. Past a mapping, mincore is ENOMEM.
    unsafe { again.write(9) };
    let advice = MADV_DONTNEED as u64;
    guest::syscall6(__NR_madvise, again as u64, 4096, advice, 0, 0, 0);
    let mut resident = [9u8];
    let mincore =
        |p: u64, v: &mut [u8; 1]| guest::syscall3(__NR_mincore, p, 4096, v.as_mut_ptr() as u64);
    mincore(again as u64, &mut resident);
    guest::println!("dropped page resident: {}", resident[0]);
    guest::println!("after MADV_DONTNEED: {}", unsafe { again.read() });
    mincore(again as u64, &mut resident);
    guest::println!("touched page resident: {}", resident[0]);
    let unmapped = -mincore(base as u64, &mut resident) == ENOMEM as i64;
    guest::println!("mincore past a mapping: ENOMEM {unmapped}");

    // sysinfo: as much RAM free as there is, or less (the values differ).
    let mut si = [0u64; 14];
    let ok = guest::syscall3(__NR_sysinfo, si.as_mut_ptr() as u64, 0, 0);
    let (total, free, unit) = (si[4], si[5], si[13] as u32 as u64);
    guest::println!("sysinfo {ok}: {}", free > 0 && free <= total && unit >= 1);

    // mremap: growing keeps the contents, wherever the mapping goes.
    unsafe { again.write(42) };
    let _blocker = mmap(4096); // likely right after, so it must move
    let grown = guest::syscall6(
        __NR_mremap,
        again as u64,
        4096,
        4 * 4096,
        MREMAP_MAYMOVE as u64,
        0,
        0,
    ) as *mut u64;
    let last = unsafe { grown.byte_add(3 * 4096) };
    unsafe { last.write(7) };
    guest::println!("grown: {} {}", unsafe { grown.read() }, unsafe {
        last.read()
    });
    let shrunk = guest::syscall6(__NR_mremap, grown as u64, 4 * 4096, 4096, 0, 0, 0);
    guest::println!(
        "shrunk in place: {}, still {}",
        shrunk == grown as i64,
        unsafe { grown.read() }
    );
    0
}
