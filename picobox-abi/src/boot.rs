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
use core::mem::offset_of;

/// The boot information's fixed part, at HYPERCALL_AREA's start: below
/// 2 MiB with the kernel, so that a run touches few of the host's 2 MiB
/// pages, each of which the host zeroes on first touch. Its fields lie
/// little-endian at their offsets here (packed: none between them).
#[repr(C, packed)]
pub struct Boot {
    /// The wall clock at boot, in ns since 1970.
    pub boot_time_ns: u64,
    /// The length of CONTROL's first message, after it.
    pub control: u32,
    /// Whether the kernel writes its console on channel CONSOLE, so a run
    /// nobody watches spends nothing on it. A byte, not a bool, as the host
    /// reads a boot block back from a journal, where a bool's other values
    /// are UB.
    pub console: u8,
    /// RAM, in bytes.
    pub ram: u64,
}

/// The boot block: `head`, then `control` (`head` gives its length).
pub fn boot_block(head: Boot, control: &[u8]) -> Vec<u8> {
    let Boot { boot_time_ns, control: len, console, ram } = head;
    let mut block = alloc::vec![0; size_of::<Boot>()];
    let mut put = |at: usize, field: &[u8]| block[at..][..field.len()].copy_from_slice(field);
    put(offset_of!(Boot, boot_time_ns), &boot_time_ns.to_le_bytes());
    put(offset_of!(Boot, control), &len.to_le_bytes());
    put(offset_of!(Boot, console), &[console]);
    put(offset_of!(Boot, ram), &ram.to_le_bytes());
    [&block[..], control].concat()
}

/// A boot block's head and CONTROL's first message.
pub fn read_boot(block: &[u8]) -> (Boot, &[u8]) {
    let u32_at = |at| u32::from_le_bytes(*block[at..].first_chunk().unwrap());
    let u64_at = |at| u64::from_le_bytes(*block[at..].first_chunk().unwrap());
    let head = Boot {
        boot_time_ns: u64_at(offset_of!(Boot, boot_time_ns)),
        control: u32_at(offset_of!(Boot, control)),
        console: block[offset_of!(Boot, console)],
        ram: u64_at(offset_of!(Boot, ram)),
    };
    let rest = &block[size_of::<Boot>()..];
    let control = &rest[..head.control as usize];
    (head, control)
}

/// The kernel's code and data segment selectors, Linux's: the VMM starts
/// the vCPU in them, and the kernel's GDT has them.
pub const KERNEL_CS: u64 = 0x10;
pub const KERNEL_DS: u64 = 0x18;
/// The base of the user selectors `sysret` sets (STAR's, which the VMM
/// sets): the 32-bit code segment, then the kernel's user data and code
/// (its arch.rs).
pub const USER32_CS: u64 = 0x23;

/// rflags' bit 1, always set: the VMM starts the vCPU with it, the kernel
/// a program.
pub const RFLAGS_RESERVED: u64 = 1 << 1;
/// rflags bits: IF lets interrupts in; DF makes string instructions run
/// backwards. `syscall` clears both (SFMASK, the VMM's).
pub const RFLAGS_IF: u64 = 1 << 9;
pub const RFLAGS_DF: u64 = 1 << 10;

/// The extended state the VMM enables (XCR0: x87, SSE, and AVX), all
/// the guest's CPU has (the VMM's CPUID), and the size of its xsave area:
/// the legacy area and header, 576 bytes, and AVX's 256.
pub const XCR0: u64 = 0b111;
pub const XSAVE_SIZE: usize = 832;

/// Where `syscall` enters, which the kernel sets.
pub const MSR_LSTAR: u32 = 0xc000_0082;
/// All the MSRs the guest may read or write, those the kernel writes (the
/// VMM's filter refuses any other): LSTAR, and the FS and GS bases.
pub const MSR_FS_BASE: u32 = 0xc000_0100;
pub const MSR_GS_BASE: u32 = 0xc000_0101;
pub const GUEST_MSRS: [u32; 3] = [MSR_LSTAR, MSR_FS_BASE, MSR_GS_BASE];

#[cfg(test)]
mod tests {
    use super::*;

    /// A boot block is its head's fields little-endian in order, then
    /// CONTROL's first message, and reads back as written.
    #[test]
    fn boot_block_round_trips() {
        let head = Boot {
            boot_time_ns: 0x0102_0304_0506_0708,
            control: 2,
            console: 1,
            ram: 0x1112_1314_1516_1718,
        };
        let block = boot_block(head, b"rx");
        let fields = [
            &0x0102_0304_0506_0708_u64.to_le_bytes()[..],
            &2_u32.to_le_bytes(),
            &[1],
            &0x1112_1314_1516_1718_u64.to_le_bytes(),
            b"rx",
        ];
        assert_eq!(block, fields.concat());
        let (boot, control) = read_boot(&block);
        let (time, len, console, ram) = (boot.boot_time_ns, boot.control, boot.console, boot.ram);
        assert_eq!((time, len, console, ram), (0x0102_0304_0506_0708, 2, 1, 0x1112_1314_1516_1718));
        assert_eq!(control, b"rx");
    }
}
