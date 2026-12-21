//! The memory layout.
//!
//! Guest physical memory map, the same whatever RAM's size or the image's:
//!
//! ```text
//! 0 .. RAM_START  the kernel's: the boot page tables, its stack, itself
//!                 and the call area in the first 2 MiB, then its tables,
//!                 one after another, then its heap (`LAYOUT` below)
//! RAM_START       RAM, Boot::ram long: its frames, the kernel's to hand
//!                 out (docs/memory.md)
//! META            the image's metadata (`image`), mapped read-only
//! LAYERS          the image's layers, each from a HUGE_PAGE_SIZE boundary
//!                 (the gaps between never used), mapped read-only (a
//!                 guest write ends the run); a file's first change copies
//!                 it into RAM (docs/memory.md)
//! ```
//!
//! The kernel runs in the higher half: it is linked at
//! KERNEL_VIRT + KERNEL_SLOT's start, and reaches physical address p at
//! DIRECT_MAP + p. The lower half belongs to the program.

use crate::CallArea;

/// The kernel's part, (start, end) of each piece in the order they lie
/// (asserted below). In the first 2 MiB, above the kernel's stack: the
/// kernel, a flat binary linked at its slot's start, with its boot page
/// tables; and the call area, which holds the boot block at boot. Then,
/// from 2 MiB, the kernel's tables, each from a page of its own, sized for
/// the limits (the host backs only the pages written). Then the heap up to
/// RAM's start, so the stack and the heap grow from the ends.
pub const KERNEL_SLOT: (u64, u64) = (0x10_0000, 0x18_0000);
/// Inside the kernel's slot, past `_start`'s page: the kernel's file
/// holds them (picobox-kernel's paging.rs).
pub const BOOT_PAGE_TABLES: (u64, u64) = (KERNEL_SLOT.0 + PAGE_SIZE, KERNEL_SLOT.0 + 4 * PAGE_SIZE);
pub const HYPERCALL_AREA: (u64, u64) = (KERNEL_SLOT.1, HUGE_PAGES.0);
/// A record for each 2 MiB page of RAM (`HugePage`). A page whose count is
/// 0 is all free (an untouched one reads so too), and the host takes it
/// back while the guest waits idle and before a branch, reading the counts
/// only while the vCPU is stopped at a call. The guest's words, never
/// trusted.
pub const HUGE_PAGES: (u64, u64) = table(2 << 20, RAM_MAX / HUGE_PAGE_SIZE, HUGE_PAGE_BYTES);
/// A 2 MiB page of RAM's record: its count of frames allocated and its
/// free frames' list, together as taking and freeing a frame use both. The
/// host reads `allocated`, and of RAM's top page `head` too. Each link is a
/// place plus one: 0, as the host gave it, is none.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HugePage {
    /// The frames allocated.
    pub allocated: u16,
    /// Its first freed frame's place in it, plus one (0 for none).
    pub head: u16,
    /// The pages before and after it on its list of pages, each its index
    /// plus one (0 for none).
    pub prev: u16,
    pub next: u16,
}

/// The guest's count of live frames in 2 MiB page `page` of RAM.
/// Give-back and checkpointing can both skip the contents at zero.
pub fn allocated_frames(memory: &[u8], page: usize) -> u16 {
    let record = HUGE_PAGES.0 as usize + page * HUGE_PAGE_BYTES as usize;
    let at = record + core::mem::offset_of!(HugePage, allocated);
    u16::from_le_bytes([memory[at], memory[at + 1]])
}

/// A u32 for each of RAM's frames, by its place past RAM's start
/// (picobox-kernel's frame.rs): a held frame's holders less one, a free
/// frame's the next freed frame's place in its 2 MiB page plus one (0 for
/// none). The image's frames, never freed, have none.
pub const FRAMES: (u64, u64) = table(HUGE_PAGES.1, RAM_MAX / PAGE_SIZE, FRAME_BYTES);
/// A slot for each of the metadata's inodes, by its number: a pointer to
/// the vnode made of it while one lives (picobox-kernel's
/// `fs::Fs.image_vnodes`), not the vnodes themselves, which are on the
/// heap.
pub const IMAGE_VNODES: (u64, u64) = table(FRAMES.1, INODES_MAX, IMAGE_VNODES_BYTES);
/// The kernel heap (picobox-kernel's heap.rs): the rest of the kernel's
/// part, outside RAM, so `-m` doesn't bound it.
pub const HEAP: (u64, u64) = (IMAGE_VNODES.1, RAM_START);
const LAYOUT: [(u64, u64); 6] =
    [KERNEL_SLOT, HYPERCALL_AREA, HUGE_PAGES, FRAMES, IMAGE_VNODES, HEAP];
const _: () = {
    let mut i = 1;
    while i < LAYOUT.len() {
        assert!(LAYOUT[i - 1].1 <= LAYOUT[i].0);
        i += 1;
    }
    assert!(LAYOUT[LAYOUT.len() - 1].1 <= RAM_START);
    // The heap starts past the tables' end: past RAM's start, the tables
    // would overlap RAM.
    assert!(HEAP.0 < HEAP.1);
    assert!(HYPERCALL_AREA.0 + size_of::<CallArea>() as u64 <= HYPERCALL_AREA.1);
    assert!(LAYERS + LAYERS_MAX <= MEMORY_MAX);
};

/// A table of `entries` entries of `bytes` each, from the first page
/// boundary at or past `after`.
const fn table(after: u64, entries: u64, bytes: u64) -> (u64, u64) {
    let start = after.next_multiple_of(PAGE_SIZE);
    (start, start + entries * bytes)
}

/// Where RAM starts: past the kernel's part, the 1 GiB the boot page
/// tables' kernel window maps at KERNEL_VIRT.
pub const RAM_START: u64 = 1 << 30;
/// Where the image's metadata and its layers start, whatever RAM's size,
/// each past the room before it: a file's first page is LAYERS plus its
/// page number.
pub const META: u64 = RAM_START + RAM_MAX;
pub const LAYERS: u64 = META + META_MAX;
/// The limits: RAM and the metadata's inodes, which the kernel's tables
/// have room for, and the image's layers and its metadata (each as it
/// lies in guest memory), which the address space has room for; the host
/// checks the first three before a boot, and picobox-oci counts the
/// inodes as it makes the metadata.
pub const RAM_MAX: u64 = 63 << 30;
pub const LAYERS_MAX: u64 = 128 << 30;
pub const META_MAX: u64 = 1 << 30;
pub const INODES_MAX: u64 = 4 << 20;

pub const PAGE_SIZE: u64 = 4096;
/// A 2 MiB page's size: the host's unit, which backs RAM but its first
/// and last, and what the host takes back; RAM is a whole number of
/// them, and each of the image's files starts on one, so the host and
/// KVM map its page cache's 2 MiB pieces whole.
pub const HUGE_PAGE_SIZE: u64 = 2 << 20;
/// A 2 MiB page's frames, which the kernel lists and the host gives back.
pub const HUGE_PAGE_FRAMES: usize = (HUGE_PAGE_SIZE / PAGE_SIZE) as usize;
pub const HUGE_PAGE_BYTES: u64 = size_of::<HugePage>() as u64;
pub const FRAME_BYTES: u64 = 4;
pub const IMAGE_VNODES_BYTES: u64 = 8;

/// All of guest memory: the 512 GiB the kernel's direct map covers.
pub const MEMORY_MAX: u64 = 512 << 30;
pub const KERNEL_VIRT: u64 = 0xffff_ffff_8000_0000;
pub const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;
