//! Physical memory: RAM, then the image, frames for the kernel heap,
//! programs, and files from RAM's two ends:
//!
//! ```text
//! 0 .. FRAME_LISTS  boot page tables, the kernel and its stack, the boot block
//! FRAME_LISTS ..    each 2 MiB page's free frames, each frame's count, the
//!                   free lists, the image's inodes (`fs::Fs.inodes`), then
//!                   files' and the heap's frames, growing up
//!          .. RAM   programs' pages and page tables, growing down
//! RAM .. END        the image: its files' pages, never written
//! ```
//!
//! Files' pages outlive the programs that wrote them, so they are kept
//! apart, and what a step frees leaves whole 2 MiB pages to give back.
//! The heap's large blocks are mapped at HEAP_VIRT. Frames are
//! counted (fork shares them), each end's freed ones reused first, and
//! each 2 MiB page's free ones counted where the host reads them, which
//! takes back the pages all free (abi's `FREE_COUNTS`). docs/memory.md
//! says why each is so.

use crate::Global;
use crate::paging::{self, phys};
use core::alloc::{GlobalAlloc, Layout};
use core::ops::Range;
use core::ptr;
use core::slice;
use picobox_abi::*;

pub const PAGE: u64 = picobox_abi::PAGE_SIZE;

/// The start of the page `addr` is in.
pub fn page_start(addr: u64) -> u64 {
    addr & !(PAGE - 1)
}

// ## Frames

/// What a frame is for, which says its end of RAM.
#[derive(Clone, Copy, PartialEq)]
pub enum Pool {
    /// A program's pages and its page tables, which go with them: the top.
    Programs,
    /// What outlives a program: files' pages, the heap's (which it never
    /// frees), the kernel's page tables, and the scratch frame an absorbed
    /// fault maps (`user::absorb`): the bottom.
    Kept,
}

/// The two ends, each frame's list.
const BOTTOM: usize = 0;
const TOP: usize = 1;

/// RAM's frames and their counts, from the boot block (`init`).
struct Frames {
    /// The frames never handed out: from the bottom's next up to the
    /// lowest the top has handed out (those past it are the top's).
    unused: Range<u64> = 0..0,
    /// RAM's size: where the image starts.
    ram: u64 = 0,
    /// The image's end, page-aligned.
    image_end: u64 = 0,
    free: FreeLists,
    /// How many hold each frame, less one, from `image_end` down (the image's,
    /// then programs' from RAM's top): a file's frame counts the file
    /// (`fs::Pages`) and each mapping. Less one, so that an image page,
    /// held by its file (or the image, once its file is copied: never
    /// freed) until a mapping shares it, needs no count written: the host
    /// gave them all zero. At FRAME_LISTS, not on the heap, which counts
    /// the frames it takes.
    extra_refs: &'static mut [u32],
}

// No RAM until boot's: every allocation fails as out of memory.
static FRAMES: Global<Frames> = Global::new(Frames {
    free: FreeLists { slots: &mut [], counts: &mut [], .. },
    extra_refs: &mut [],
    ..
});
const _: () = assert!(size_of::<u32>() == SHARE_COUNT_BYTES as usize);
const _: () = assert!(size_of::<u64>() == FREE_ENTRY_BYTES as usize);
const _: () = assert!(size_of::<u16>() == FREE_COUNT_BYTES as usize);

/// The frames handed out so far, counted in debug builds only (0 in
/// release), for the host's syscall trace (`picobox-host/src/profile.rs`),
/// whose lines the copyup test counts: a truncate of a file from the
/// image copies only what it keeps (files.md).
pub static FRAMES_TAKEN: Global<u64> = Global::new(0);

/// Freed frames, each end's reused last freed first: two stacks in one
/// buffer with a slot for every frame, the bottom's from its start, the
/// top's from its end, so neither ever runs out of room.
struct FreeLists {
    slots: &'static mut [u64],
    /// Each 2 MiB page of RAM's frames on the lists (abi's `FREE_COUNTS`).
    counts: &'static mut [u16],
    /// Each list's length, by end.
    len: [usize; 2] = [0; 2],
}

impl FreeLists {
    /// The slot of `end`'s list `i` from its bottom.
    fn slot(&mut self, end: usize, i: usize) -> &mut u64 {
        let at = if end == BOTTOM { i } else { self.slots.len() - 1 - i };
        &mut self.slots[at]
    }

    /// A frame freed at `end`, zeroed if `zero`: given back or not, it may
    /// hold old data.
    fn pop(&mut self, end: usize, zero: bool) -> Option<u64> {
        let len = self.len[end].checked_sub(1)?;
        self.len[end] = len;
        let frame = *self.slot(end, len);
        *self.count(frame) -= 1;
        if zero {
            bytes(frame).fill(0);
        }
        Some(frame)
    }

    /// `frame` freed: to the list of the end it came from, the top's
    /// from `top` up.
    fn push(&mut self, frame: u64, top: u64) {
        let end = (frame >= top) as usize;
        let len = self.len[end];
        *self.slot(end, len) = frame;
        self.len[end] = len + 1;
        *self.count(frame) += 1;
    }

    /// The free count of the 2 MiB page `frame` is in. Unchecked, as it
    /// is on the paths that take and free every frame (fork, exit): a
    /// frame on the lists is RAM's (the image's are never freed: `put`),
    /// whose pages `counts` covers.
    fn count(&mut self, frame: u64) -> &mut u16 {
        let page = (frame / HUGE_PAGE_SIZE) as usize;
        debug_assert!(page < self.counts.len(), "{frame:#x} past RAM");
        // SAFETY: a frame on the lists is RAM's (above), and `counts` has
        // a u16 for each of RAM's 2 MiB pages (RAM is a whole number of
        // them: the host's).
        unsafe { self.counts.get_unchecked_mut(page) }
    }
}

/// RAM of `ram` bytes, then the image, `image_len` bytes, whose metadata has
/// `inodes` dinodes; returns their table's address and slot count
/// (`fs::Fs.inodes`, which `fs::init` makes), zeroed as the host left it.
pub fn init(ram: u64, image_len: u64, inodes: usize) -> (u64, usize) {
    let image_end = ram + image_len.next_multiple_of(PAGE);
    let frames = (image_end / PAGE) as usize;
    let at = frame_lists(ram, image_len, inodes as u64);
    let pages = (ram / HUGE_PAGE_SIZE) as usize;
    // Off the heap, which takes freed frames; the host backs only the
    // pages that fill.
    // SAFETY: of the tables here and the inodes' past them (which
    // `fs::init` makes), abi's `frame_lists`: RAM from FRAME_LISTS on is
    // the kernel's alone (picobox-abi's layout), below `first_frame`,
    // which the allocator never hands out; the ranges are disjoint,
    // aligned, each made once, at boot; zeros (as the host gave them) are
    // values.
    let counts = unsafe { slice::from_raw_parts_mut(phys(FREE_COUNTS).cast(), pages) };
    // SAFETY: as above.
    let extra_refs = unsafe { slice::from_raw_parts_mut(phys(at.share_counts).cast(), frames) };
    // SAFETY: as above.
    let slots = unsafe { slice::from_raw_parts_mut(phys(at.free_slots).cast(), frames) };
    let free = FreeLists { slots, counts, .. };
    *FRAMES.get() = Frames { unused: at.first_frame..ram, ram, image_end, free, extra_refs };
    // The large blocks' tables made before any address space copies the
    // top level: mapped later, they would be the boot tables' alone.
    paging::leaf_table(picobox_abi::BOOT_PAGE_TABLES.0, HEAP_VIRT).unwrap();
    (at.inode_slots, inodes)
}

pub fn ram() -> u64 {
    FRAMES.get().ram
}

/// Whether `frame` is the image's, which is never written (I1:
/// `docs/files.md`).
pub fn in_image(frame: u64) -> bool {
    frame >= ram()
}

/// Page `index` in the image of a lower file whose pages start at `first`.
pub fn image_page(first: u32, index: u64) -> u64 {
    ram() + (first as u64 + index) * PAGE
}

/// A frame's bytes, for its owner (the entry or table that holds it, the
/// heap, the scratch page) to use while it holds the frame.
pub fn bytes(frame: u64) -> &'static mut [u8] {
    // SAFETY: a frame is a page of RAM in the direct map; its owner
    // doesn't keep two of these at once.
    unsafe { slice::from_raw_parts_mut(phys(frame), PAGE as usize) }
}

/// RAM not in use: never handed out, and freed.
pub fn free_bytes() -> u64 {
    let Frames { unused, free, .. } = FRAMES.get();
    let listed = free.len[BOTTOM] + free.len[TOP];
    unused.end - unused.start + listed as u64 * PAGE
}

/// A frame for `pool`, zeroed if `zero`; a caller that writes it whole
/// (copy-on-write's copy) passes false, so one reused isn't zeroed first.
pub fn alloc(pool: Pool, zero: bool) -> u64 {
    take(pool, zero).unwrap_or_else(|| out_of_memory())
}

/// A frame from `pool`'s end, zeroed if `zero`: one freed there, else one
/// never handed out, else (the ends met) one freed at the other end; none
/// once RAM is all used.
pub fn take(pool: Pool, zero: bool) -> Option<u64> {
    if cfg!(debug_assertions) {
        *FRAMES_TAKEN.get() += 1;
    }
    let end = if pool == Pool::Programs { TOP } else { BOTTOM };
    // Its count is 0 (one holder) either way: never written, or set back
    // when freed.
    FRAMES.get().free.pop(end, zero).or_else(|| fresh(end, zero))
}

/// None freed at `end`: apart from `take`, so that the common case stays
/// small where it is inlined.
#[inline(never)]
fn fresh(end: usize, zero: bool) -> Option<u64> {
    let other = || FRAMES.get().free.pop(1 - end, zero);
    unused(end).or_else(other)
}

/// A frame never handed out, so still zero, as the host gave it, from
/// `end`; none once the ends meet.
fn unused(end: usize) -> Option<u64> {
    let unused = &mut FRAMES.get().unused;
    if unused.is_empty() {
        return None;
    }
    if end == TOP {
        unused.end -= PAGE;
        return Some(unused.end);
    }
    unused.start += PAGE;
    Some(unused.start - PAGE)
}

/// One more mapping of `frame`.
pub fn get(frame: u64) {
    *extra_refs(frame) += 1;
}

/// Whether a write must copy `frame` first (a shared mapping's never is).
pub fn held_elsewhere(frame: u64) -> bool {
    *extra_refs(frame) > 0
}

/// One holder of `frame` fewer; the last frees it.
pub fn put(frame: u64) {
    let refs = extra_refs(frame);
    // Subtract in place, then branch on the wrap, and set the count back
    // to 0 for the frame's next user: testing for 0 first, or
    // `overflowing_sub`, compiles to a load, test, branch, and store where
    // this is one subtract and branch (fork +0.56% guest instructions).
    *refs = refs.wrapping_sub(1);
    if *refs == u32::MAX {
        *refs = 0;
        let Frames { free, unused, .. } = FRAMES.get();
        free.push(frame, unused.end);
    }
}

fn extra_refs(frame: u64) -> &'static mut u32 {
    let Frames { image_end, extra_refs, .. } = FRAMES.get();
    &mut extra_refs[((*image_end - frame) / PAGE - 1) as usize]
}

/// RAM is all used, by the kernel (its heap, page tables made outside a
/// fault: fork's, exec's, mremap's), in kernel mode (a syscall's copy,
/// which can't be abandoned half done), or by pid 1: the run ends, killed
/// (137, as Docker's OOM killer), not a panic. Another process's own page
/// fault ends that process instead (`mm::page_frame`). The limit is the
/// VM's: a harness that needs more raises `-m`.
pub fn out_of_memory() -> ! {
    log!("out of memory: the run ends, killed");
    crate::hypercall::exit(128 + linux_raw_sys::general::SIGKILL as u64)
}

// ## The kernel heap

/// Where the kernel heap is mapped: a top-level page table entry of its
/// own in the kernel's half, which every address space shares.
const HEAP_VIRT: u64 = 0xffff_c000_0000_0000;
/// That entry's end (it maps 512 GiB).
const HEAP_END: u64 = HEAP_VIRT + (1 << 39);

/// Each allocation comes from a free list for its size class (`CLASSES`),
/// else is a new block: one of up to a page is cut from a page of its
/// class's own, a frame reached through the direct map; a larger one is
/// whole pages mapped at the heap's top, kept mapped when it is freed
/// (unmapped, a directory's listing copying its names cost rm conda 0.8%:
/// docs/memory.md says why).
struct KernelHeap {
    /// Each class's free blocks, each holding the next's address.
    free: Global<[*mut u8; CLASSES]> = Global::new([ptr::null_mut(); CLASSES]),
    /// Each class's page being cut, as needed (threading a fresh page's
    /// blocks into the free list at once cost startup 3.3%): its next
    /// block and its end.
    cutting: Global<[(*mut u8, *mut u8); CLASSES]> =
        Global::new([(ptr::null_mut(), ptr::null_mut()); CLASSES]),
    /// Where the next large block goes: past it, nothing is mapped.
    top: Global<u64> = Global::new(HEAP_VIRT),
}

/// Size classes: powers of two from SMALLEST, up to all the memory the
/// kernel maps. The first SMALL, up to a page, are cut from a page; every
/// block is aligned to its size.
const SMALLEST: usize = 16;
const CLASSES: usize = (MEMORY_MAX.trailing_zeros() - SMALLEST.trailing_zeros() + 1) as usize;
const SMALL: usize = (PAGE.trailing_zeros() - SMALLEST.trailing_zeros() + 1) as usize;

#[global_allocator]
static HEAP: KernelHeap = KernelHeap { .. };

/// The heap's allocations so far, counted in debug builds only (0 in
/// release): hot paths make none (memory.md), as the trace's lines show.
pub static HEAP_ALLOCS: Global<u64> = Global::new(0);

// SAFETY: a block is at least its layout's size and aligned to it (a
// class's size is a power of two at least both, and every block is aligned
// to its class's size), and no block is handed out twice before it is
// freed: a free list's blocks came back through `dealloc`, a fresh page's
// are cut once each.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if cfg!(debug_assertions) {
            *HEAP_ALLOCS.get() += 1;
        }
        let class = class(layout);
        let free = &mut self.free.get()[class];
        if !free.is_null() {
            let block = *free;
            // SAFETY: a free block holds the next's address (`dealloc`).
            *free = unsafe { block.cast::<*mut u8>().read() };
            return block;
        }
        let size = (SMALLEST << class) as u64;
        if class >= SMALL {
            return self.large(size);
        }
        let (next, end) = &mut self.cutting.get()[class];
        if *next == *end {
            *next = phys(heap_frame());
            *end = next.wrapping_add(PAGE as usize);
        }
        let block = *next;
        *next = next.wrapping_add(size as usize);
        block
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let free = &mut self.free.get()[class(layout)];
        // SAFETY: `ptr` is a block of this class (`alloc`'s), now unused,
        // and at least SMALLEST bytes, room for the address.
        unsafe { ptr.cast::<*mut u8>().write(*free) };
        *free = ptr;
    }
}

fn class(layout: Layout) -> usize {
    let size = layout.size().max(layout.align()).max(SMALLEST).next_power_of_two();
    (size.trailing_zeros() - SMALLEST.trailing_zeros()) as usize
}

impl KernelHeap {
    /// A new large block of `size` bytes, mapped at the top: apart from
    /// `alloc`, which is inlined at every allocation (inlined too, it made
    /// rm conda +0.4%).
    #[inline(never)]
    fn large(&self, size: u64) -> *mut u8 {
        let top = self.top.get();
        let block = top.next_multiple_of(size);
        *top = block + size;
        if *top > HEAP_END {
            out_of_memory();
        }
        paging::map_kernel(block, size / PAGE, &mut heap_frame);
        block as *mut u8
    }
}

/// A frame for the heap, which needn't be zeroed.
fn heap_frame() -> u64 {
    alloc(Pool::Kept, false)
}
