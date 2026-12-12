//! The memory layout.
//!
//! Guest physical memory map: the first 2 MiB are the layout table below,
//! (start, end) pairs in order; then
//!
//! ```text
//! PUBLISHED       what the kernel publishes for the host (its clock)
//! FRAME_LISTS     the kernel's frame lists, its inode table, then its
//!                 heap and the rest, the kernel's to lay out (docs/memory.md)
//! Boot::ram       the image: its layers (picobox-image), then its metadata,
//!                 each from a HUGE_PAGE_SIZE boundary (the gaps between
//!                 never used), mapped read-only (a guest write ends
//!                 the run); a file's first change copies it into RAM
//!                 (docs/memory.md)
//! ```
//!
//! The kernel runs in the higher half: it is linked at
//! KERNEL_VIRT + KERNEL_SLOT's start, and reaches physical address p at
//! DIRECT_MAP + p. The lower half belongs to the program.

use crate::Shared;

/// The first 2 MiB, (start, end) of each part in the order they lie, each
/// ending at or before the next begins (asserted below): the boot page
/// tables, which the VMM writes (a PML4 and two PDPTs) and the kernel
/// extends; the kernel's one stack, down from the kernel; the kernel, a
/// flat binary linked at its slot's start (picobox-kernel/build.rs), all
/// of it and its bss within the slot (the host asserts it); and the call
/// area, `Shared`, which holds the boot block at boot.
pub const BOOT_PAGE_TABLES: (u64, u64) = (0x1000, 0x4000);
pub const KERNEL_STACK: (u64, u64) = (KERNEL_SLOT.0 - KERNEL_STACK_SIZE, KERNEL_SLOT.0);
pub const KERNEL_SLOT: (u64, u64) = (0x10_0000, 0x18_0000);
pub const HYPERCALL_AREA: (u64, u64) = (KERNEL_SLOT.1, PUBLISHED);
/// All the room below the kernel: the kernel recurses (an inode's parents
/// let go, a path's walk), and 20,000 nested directories once overflowed
/// a smaller one (tests/syscalls' deepdirs.rs).
const KERNEL_STACK_SIZE: u64 = KERNEL_SLOT.0 - BOOT_PAGE_TABLES.1;
const LAYOUT: [(u64, u64); 4] = [BOOT_PAGE_TABLES, KERNEL_STACK, KERNEL_SLOT, HYPERCALL_AREA];
const _: () = {
    let mut i = 1;
    while i < LAYOUT.len() {
        assert!(LAYOUT[i - 1].1 <= LAYOUT[i].0);
        i += 1;
    }
    assert!(HYPERCALL_AREA.0 + size_of::<Shared>() as u64 <= HYPERCALL_AREA.1);
};

pub const PAGE_SIZE: u64 = 4096;
/// The host's large pages, which back RAM above `small_pages_end`, and
/// what RELEASE gives back; RAM is a whole number of them, so each of the
/// image's files starts on one and the host and KVM map its page cache's
/// 2 MiB pieces whole.
pub const HUGE_PAGE_SIZE: u64 = 2 << 20;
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
/// Where the kernel's frame lists start, after what it publishes: each
/// frame's share count, then the free list's entries, then its table of
/// the lower inodes' slots, then its heap's frames.
pub const FRAME_LISTS: u64 = PUBLISHED + PUBLISHED_SIZE;
/// The frame lists' bytes for each frame of RAM and the image: a frame's
/// share count, and a free frame's address.
pub const SHARE_COUNT_BYTES: u64 = 4;
pub const FREE_ENTRY_BYTES: u64 = 8;
pub const FRAME_LIST_BYTES: u64 = SHARE_COUNT_BYTES + FREE_ENTRY_BYTES;
/// The inode table's bytes for each of the image metadata's inodes: a
/// pointer to the kernel's inode made of it, if one is.
pub const INODE_SLOT_BYTES: u64 = 8;

/// The host backs RAM above this with 2 MiB pages, below it with 4 KiB
/// ones: the kernel, its frame lists, its table of the metadata's `inodes`,
/// and the heap's next 2 MiB touch little of theirs.
pub const fn small_pages_end(ram_and_image: u64, inodes: u64) -> u64 {
    let tables = ram_and_image / PAGE_SIZE * FRAME_LIST_BYTES + inodes * INODE_SLOT_BYTES;
    (FRAME_LISTS + tables).next_multiple_of(HUGE_PAGE_SIZE) + HUGE_PAGE_SIZE
}

/// A page-table entry's bits, and the entries in a table.
pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
/// Kept in the TLB across CR3 switches (with CR4.PGE): the kernel's half,
/// the same in every address space.
pub const GLOBAL: u64 = 1 << 8;
pub const TABLE_ENTRIES: usize = 512;

/// RAM and the image together: the 512 GiB the kernel's direct map covers.
pub const MEMORY_MAX: u64 = 512 << 30;
pub const KERNEL_VIRT: u64 = 0xffff_ffff_8000_0000;
pub const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;
