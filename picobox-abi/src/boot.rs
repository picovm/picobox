//! The boot block, and the state the kernel starts in.
//!
//! Boot information: a `Boot`, then CONTROL's first message (its length
//! in the block), our init's first EXEC (`/pbox-init`, a file of our
//! layer, which the kernel boots): what to run, its environment, its
//! directory; `boot_block` writes it, `read_boot` reads it, at
//! HYPERCALL_AREA's start, which the kernel reads before its first call.
//!
//! Last, the CPU state both sides set up: the kernel's segment selectors,
//! rflags' bits, the extended state (XCR0), and the MSRs the guest may
//! touch.

use alloc::vec::Vec;

/// The boot information's fixed part, at HYPERCALL_AREA's start: below
/// 2 MiB with the kernel, so that a run touches few of the host's 2 MiB
/// pages, each of which the host zeroes on first touch. In the block, its
/// fields in order, little-endian, a bool a byte, with the length of
/// CONTROL's first message, which follows, after `boot_time_ns`.
pub struct Boot {
    /// The wall clock at boot, in ns since 1970.
    pub boot_time_ns: u64,
    /// Whether the kernel writes its console on channel CONSOLE, so a run
    /// nobody watches spends nothing on it.
    pub console: bool,
    /// RAM, in bytes.
    pub ram: u64,
}

/// Override the console flag after the clock and CONTROL length.
pub fn set_console(boot: &mut [u8], console: bool) {
    boot[size_of::<u64>() + size_of::<u32>()] = console as u8;
}

/// The boot block: `head`, then `control`.
pub fn boot_block(head: Boot, control: &[u8]) -> Vec<u8> {
    let Boot { boot_time_ns, console, ram } = head;
    let len = control.len() as u32;
    let time = boot_time_ns.to_le_bytes();
    [&time[..], &len.to_le_bytes(), &[console as u8], &ram.to_le_bytes(), control].concat()
}

/// A boot block's head and CONTROL's first message.
pub fn read_boot(block: &[u8]) -> (Boot, &[u8]) {
    let (boot_time_ns, rest) = block.split_first_chunk().unwrap();
    let (len, rest) = rest.split_first_chunk().unwrap();
    let (console, rest) = rest.split_first().unwrap();
    let (ram, rest) = rest.split_first_chunk().unwrap();
    let head = Boot {
        boot_time_ns: u64::from_le_bytes(*boot_time_ns),
        console: *console != 0,
        ram: u64::from_le_bytes(*ram),
    };
    let len = u32::from_le_bytes(*len) as usize;
    (head, &rest[..len])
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

/// Our init's name (picobox-init's binary), a file in the root of our
/// layer over every image.
pub const INIT_NAME: &str = "pbox-init";

#[cfg(test)]
mod tests {
    use super::*;

    /// A boot block is its head's fields little-endian in order, then
    /// CONTROL's first message, and reads back as written.
    #[test]
    fn boot_block_round_trips() {
        let head =
            Boot { boot_time_ns: 0x0102_0304_0506_0708, console: true, ram: 0x1112_1314_1516_1718 };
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
        let (time, console, ram) = (boot.boot_time_ns, boot.console, boot.ram);
        assert_eq!((time, console, ram), (0x0102_0304_0506_0708, true, 0x1112_1314_1516_1718));
        assert_eq!(control, b"rx");
    }
}
