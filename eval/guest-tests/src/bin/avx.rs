//! AVX, as on Linux: xgetbv reads which register sets the kernel enabled
//! (numpy's start-up does), and the upper halves of ymm registers survive a
//! syscall and another process using them (fork; the child overwrites ymm0
//! and exits, while the parent waits).

#![no_std]
#![no_main]

guest::entry!(main);

#[cfg(target_arch = "x86_64")]
fn main() -> u64 {
    let xcr0: u64;
    unsafe {
        core::arch::asm!("xgetbv", in("ecx") 0, out("eax") xcr0, out("edx") _);
    }
    guest::println!("xcr0 has SSE and AVX: {}", xcr0 & 0b110 == 0b110);

    let ours = [0x1111_1111_1111_1111u64, 2, 3, 0x4444_4444_4444_4444];
    let theirs = [9u64; 4];
    let mut after = [0u64; 4];
    unsafe {
        core::arch::asm!(
            "vmovdqu ymm0, [{ours}]",
            "mov eax, 39", // getpid
            "syscall",
            "mov eax, 57", // fork
            "syscall",
            "test eax, eax",
            "jnz 2f",
            "vmovdqu ymm0, [{theirs}]", // the child
            "mov eax, 60", // exit
            "xor edi, edi",
            "syscall",
            "2:",
            "mov edi, eax", // wait4(child, 0, 0, 0)
            "xor esi, esi",
            "xor edx, edx",
            "xor r10d, r10d",
            "mov eax, 61",
            "syscall",
            "vmovdqu [{after}], ymm0",
            "vzeroupper",
            ours = in(reg) ours.as_ptr(),
            theirs = in(reg) theirs.as_ptr(),
            after = in(reg) after.as_mut_ptr(),
            out("rax") _, out("rcx") _, out("rdx") _, out("rsi") _, out("rdi") _,
            out("r10") _, out("r11") _, out("xmm0") _,
        );
    }
    guest::println!("ymm0 survives a syscall and a fork: {}", after == ours);
    0
}

#[cfg(target_arch = "aarch64")]
fn main() -> u64 {
    0
}
