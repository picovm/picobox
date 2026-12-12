//! The boot block, and the state the kernel starts in.
//!
//! Boot information: a `Boot`, then CONTROL's first message (`Boot::control`
//! long), our init's first EXEC (`/pbox-init`, a file of our layer, which the
//! kernel boots): what to run, its environment, its directory;
//! `boot_block` writes it, `read_boot` reads it, at HYPERCALL_AREA's
//! start, which the kernel reads before its first call.
//!
//! Last, the CPU state both sides set up: the kernel's segment selectors,
//! rflags' bits, the extended state (XCR0), and the MSRs the guest may
//! touch.

use alloc::vec::Vec;

/// The boot information's fixed part, at HYPERCALL_AREA's start, made by
/// the CLI (`Run::boot_block`) and copied in by the VMM: below 2 MiB with
/// the kernel, so that a run touches few of the host's 2 MiB pages, each of
/// which the host zeroes on first touch.
#[repr(C, packed)]
pub struct Boot {
    /// Where in the image its metadata is: after its layers, which lie
    /// oldest first from the end of RAM, each from a 2 MiB boundary.
    pub meta: u64,
    /// The wall clock at boot, in ns since 1970.
    pub boot_time_ns: u64,
    /// The random stream's seed (`pbox run --seed`); 0, the default,
    /// leaves the kernel's fixed state as it is.
    pub seed: u32,
    /// The length of CONTROL's first message, after it.
    pub control: u32,
    /// Whether the kernel writes its console on channel CONSOLE (`pbox run --console`):
    /// only someone reading it asks, so a run nobody watches spends nothing
    /// on it. 1 or 0: a byte, not a bool, as the host reads a boot block
    /// back from a journal's bytes, where a bool's other values are UB.
    pub console: u8,
    /// RAM, in bytes.
    pub ram: u64,
}

/// The boot block: `head`, then `control` (`head` gives its length).
pub fn boot_block(head: Boot, control: &[u8]) -> Vec<u8> {
    let mut block = alloc::vec![0; size_of::<Boot>()];
    // SAFETY: a Boot is integers alone (packed: no padding; `console` a byte).
    unsafe { write_head(&mut block, head) };
    [&block[..], control].concat()
}

/// A boot block's head and CONTROL's first message.
pub fn read_boot(block: &[u8]) -> (Boot, &[u8]) {
    // SAFETY: a Boot is integers alone (packed: no padding; `console` a byte).
    let head = unsafe { read_head::<Boot>(block) };
    let rest = &block[size_of::<Boot>()..];
    let control = &rest[..head.control as usize];
    (head, control)
}

/// The head at the start of `buf`.
///
/// # Safety
/// T is integers alone: no padding, bool, or references.
pub unsafe fn read_head<T>(buf: &[u8]) -> T {
    // SAFETY: the slice is `T`'s size (or the index panics), read
    // unaligned; any bytes are a `T` (the caller's).
    unsafe { buf[..size_of::<T>()].as_ptr().cast::<T>().read_unaligned() }
}

/// Put `head` at the start of `buf`; its data follows.
///
/// # Safety
/// T is integers alone: no padding, bool, or references.
pub unsafe fn write_head<T>(buf: &mut [u8], head: T) {
    // SAFETY: the slice is `T`'s size (or the index panics), written
    // unaligned; with no padding, every byte is set (the caller's).
    unsafe { buf[..size_of::<T>()].as_mut_ptr().cast::<T>().write_unaligned(head) }
}

/// The kernel's code and data segment selectors, Linux's: the VMM starts
/// the vCPU in them, and the kernel's GDT has them.
pub const KERNEL_CS: u64 = 0x10;
pub const KERNEL_DS: u64 = 0x18;
/// The base of the user selectors `sysret` sets (STAR's, which the VMM
/// sets): the 32-bit code segment, then the kernel's user data and code
/// (its arch.rs).
pub const USER32_CS: u64 = 0x23;
/// The exception the VMM raises in a thread that ran on in user mode
/// without a call to the host (its watchdog): one of the vectors Intel
/// reserves, so no CPU raises it; the kernel switches threads there.
pub const PREEMPT_VECTOR: u8 = 22;

/// rflags' bit 1, always set: the VMM starts the vCPU with it, the kernel
/// a program.
pub const RFLAGS_RESERVED: u64 = 1 << 1;
/// rflags bits: TF single-steps (a trap after each instruction); IF lets
/// interrupts in; DF makes string instructions run backwards; IOPL is a
/// program's I/O privilege; NT a 32-bit task switch's leftover; AC turns
/// on alignment checks. `syscall` clears them all (SFMASK, the VMM's).
pub const RFLAGS_TF: u64 = 1 << 8;
pub const RFLAGS_IF: u64 = 1 << 9;
pub const RFLAGS_DF: u64 = 1 << 10;
pub const RFLAGS_IOPL: u64 = 3 << 12;
pub const RFLAGS_NT: u64 = 1 << 14;
pub const RFLAGS_AC: u64 = 1 << 18;

/// The extended state the VMM enables (XCR0: x87, SSE, and AVX), all
/// the guest's CPU has (the VMM's CPUID), and the size of its xsave area:
/// the legacy area and header, 576 bytes, and AVX's 256.
pub const XCR0: u64 = 0b111;
pub const XSAVE_SIZE: usize = 832;

/// The MSRs that syscall uses: the VMM sets STAR and SFMASK, the kernel
/// LSTAR (where it enters).
pub const MSR_STAR: u32 = 0xc000_0081;
pub const MSR_LSTAR: u32 = 0xc000_0082;
pub const MSR_SFMASK: u32 = 0xc000_0084;
/// The syscall MSRs, which a copy of the vCPU must keep (EFER and the FS
/// and GS bases are in KVM's special registers).
pub const KERNEL_MSRS: [u32; 3] = [MSR_STAR, MSR_LSTAR, MSR_SFMASK];
/// All the MSRs the guest may read or write, those the kernel writes (the
/// VMM's filter refuses any other): LSTAR, and the FS and GS bases.
pub const MSR_FS_BASE: u32 = 0xc000_0100;
pub const MSR_GS_BASE: u32 = 0xc000_0101;
pub const GUEST_MSRS: [u32; 3] = [MSR_LSTAR, MSR_FS_BASE, MSR_GS_BASE];

#[cfg(test)]
mod tests {
    use super::*;

    /// A boot block reads back as written: its head and CONTROL's first
    /// message.
    #[test]
    fn boot_block_round_trips() {
        let head = Boot { meta: 1, boot_time_ns: 2, seed: 3, control: 2, console: 1, ram: 5 };
        let block = boot_block(head, b"rx");
        let (boot, control) = read_boot(&block);
        let (meta, time, seed, console, ram) =
            (boot.meta, boot.boot_time_ns, boot.seed, boot.console, boot.ram);
        assert_eq!((meta, time, seed, console, ram), (1, 2, 3, 1, 5));
        assert_eq!(control, b"rx");
    }
}
