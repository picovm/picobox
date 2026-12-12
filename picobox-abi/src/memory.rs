//! The memory layout.
//!
//! Guest physical memory map, the same whatever RAM's size or the image's:
//!
//! ```text
//! 0 .. RAM        the kernel's: the boot page tables, its stack, itself
//!                 and the call area in the first 2 MiB, then the page it
//!                 publishes (PUBLISHED), then its tables, each at a fixed
//!                 base (`LAYOUT` below)
//! RAM             RAM, Boot::ram long: its frames, the kernel's to hand
//!                 out (docs/memory.md)
//! RAM + Boot::ram the image: its layers (picobox-image), then its
//!                 metadata, each from a HUGE_PAGE_SIZE boundary (the gaps
//!                 between never used), mapped read-only (a guest write
//!                 ends the run); a file's first change copies it into RAM
//!                 (docs/memory.md)
//! ```
//!
//! The kernel runs in the higher half: it is linked at
//! KERNEL_VIRT + KERNEL_SLOT's start, and reaches physical address p at
//! DIRECT_MAP + p. The lower half belongs to the program.

use crate::Shared;

/// The kernel's part, (start, end) of each piece in the order they lie,
/// each ending at or before the next begins (asserted below). In the first
/// 2 MiB: the boot page tables, which the VMM writes (a PML4 and two
/// PDPTs) and the kernel extends; the kernel's one stack, down from the
/// kernel; the kernel, a flat binary linked at its slot's start
/// (picobox-kernel/build.rs), all of it and its bss within the slot (the
/// host asserts it); and the call area, `Shared`, which holds the boot
/// block at boot. Then, past the page the kernel publishes (`PUBLISHED`),
/// the kernel's tables of RAM's frames, off its heap,
/// which counts the frames it takes, and reached through the direct map,
/// so boot maps nothing for them; each has room for the limits, and the
/// host backs only the pages written.
pub const BOOT_PAGE_TABLES: (u64, u64) = (0x1000, 0x4000);
pub const KERNEL_STACK: (u64, u64) = (KERNEL_SLOT.0 - KERNEL_STACK_SIZE, KERNEL_SLOT.0);
pub const KERNEL_SLOT: (u64, u64) = (0x10_0000, 0x18_0000);
pub const HYPERCALL_AREA: (u64, u64) = (KERNEL_SLOT.1, PUBLISHED);
/// Each 2 MiB page of RAM's frames on the kernel's free lists, a u16 a
/// page, kept as frames are freed and taken: a page whose count is
/// `HUGE_PAGE_FRAMES` is all free, and the host takes it back while the
/// guest waits idle and before a branch (picobox-vmm's `give_back`),
/// reading the counts only while the vCPU is stopped at a call, never
/// inside an allocation. Read as the guest's words, never trusted.
pub const FREE_COUNTS: (u64, u64) =
    table(PUBLISHED + PUBLISHED_SIZE, RAM_MAX / HUGE_PAGE_SIZE, FREE_COUNT_BYTES);
/// How many hold each frame of RAM and then of the layers, less one
/// (picobox-kernel's frame.rs): RAM's from its first, the layers' right
/// after RAM's last.
pub const SHARE_COUNTS: (u64, u64) =
    table(4 << 20, RAM_FRAMES + LAYERS_MAX / PAGE_SIZE, SHARE_COUNT_BYTES);
/// The free lists' slots, a frame's address each, one for each frame of RAM.
pub const FREE_SLOTS: (u64, u64) = table(256 << 20, RAM_FRAMES, FREE_SLOT_BYTES);
/// The image's inodes' slots, one for each of the metadata's: a pointer
/// to the kernel's inode made of it, if one is (picobox-kernel's
/// `fs::Fs.inodes`).
pub const INODE_SLOTS: (u64, u64) = table(512 << 20, INODES_MAX, INODE_SLOT_BYTES);
/// All the room below the kernel: the kernel recurses (an inode's parents
/// let go, a path's walk), and 20,000 nested directories once overflowed
/// a smaller one (tests/syscalls' deepdirs.rs).
const KERNEL_STACK_SIZE: u64 = KERNEL_SLOT.0 - BOOT_PAGE_TABLES.1;
const LAYOUT: [(u64, u64); 8] = [
    BOOT_PAGE_TABLES,
    KERNEL_STACK,
    KERNEL_SLOT,
    HYPERCALL_AREA,
    FREE_COUNTS,
    SHARE_COUNTS,
    FREE_SLOTS,
    INODE_SLOTS,
];
const _: () = {
    let mut i = 1;
    while i < LAYOUT.len() {
        assert!(LAYOUT[i - 1].1 <= LAYOUT[i].0);
        i += 1;
    }
    assert!(LAYOUT[LAYOUT.len() - 1].1 <= RAM);
    assert!(HYPERCALL_AREA.0 + size_of::<Shared>() as u64 <= HYPERCALL_AREA.1);
    assert!(RAM + RAM_MAX + LAYERS_MAX + META_MAX <= MEMORY_MAX);
};

/// A table at `start` of `entries` entries of `bytes` each.
const fn table(start: u64, entries: u64, bytes: u64) -> (u64, u64) {
    (start, start + entries * bytes)
}

/// Where RAM starts: past the kernel's part, the 1 GiB the boot page
/// tables' kernel window maps at KERNEL_VIRT.
pub const RAM: u64 = 1 << 30;
/// The limits the kernel's tables have room for, which the host checks
/// before a boot: RAM, the image's layers and its metadata (each as it
/// lies in guest memory), and the metadata's inodes.
pub const RAM_MAX: u64 = 64 << 30;
pub const LAYERS_MAX: u64 = 128 << 30;
pub const META_MAX: u64 = 128 << 30;
pub const INODES_MAX: u64 = 64 << 20;
const RAM_FRAMES: u64 = RAM_MAX / PAGE_SIZE;

pub const PAGE_SIZE: u64 = 4096;
/// What the kernel publishes for the host, after the first 2 MiB, in
/// whole pages of its own (the host reads them while the guest runs, the
/// call area only while it is stopped): `CLOCK`, its clock.
pub const PUBLISHED: u64 = 2 << 20;
const PUBLISHED_SIZE: u64 = PAGE_SIZE;
/// The kernel's time since boot, in ns, a u64: its counter itself
/// (picobox-kernel's time.rs), which every syscall moves, so a host's
/// watchdog sees a program running on without one (picobox-host's
/// preempt.rs). Read as the guest's word alone, never trusted.
pub const CLOCK: u64 = PUBLISHED;
/// The host's large pages, which back RAM but its first and last, and
/// what the host takes back; RAM is a whole number of them, so each of the
/// image's files starts on one and the host and KVM map its page cache's
/// 2 MiB pieces whole.
pub const HUGE_PAGE_SIZE: u64 = 2 << 20;
pub const FREE_COUNT_BYTES: u64 = 2;
pub const HUGE_PAGE_FRAMES: u16 = (HUGE_PAGE_SIZE / PAGE_SIZE) as u16;
pub const SHARE_COUNT_BYTES: u64 = 4;
pub const FREE_SLOT_BYTES: u64 = 8;
pub const INODE_SLOT_BYTES: u64 = 8;

/// A page-table entry's bits, and the entries in a table.
pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
/// Kept in the TLB across CR3 switches (with CR4.PGE): the kernel's half,
/// the same in every address space.
pub const GLOBAL: u64 = 1 << 8;
pub const TABLE_ENTRIES: usize = 512;

/// All of guest memory: the 512 GiB the kernel's direct map covers.
pub const MEMORY_MAX: u64 = 512 << 30;
pub const KERNEL_VIRT: u64 = 0xffff_ffff_8000_0000;
pub const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;
