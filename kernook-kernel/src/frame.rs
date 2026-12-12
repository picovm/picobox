//! Physical memory: RAM, then the image, frames for the kernel heap,
//! programs, and files from RAM's two ends:
//!
//! ```text
//! 0 .. FRAME_LISTS  boot page tables, the kernel and its stack, the boot block
//! FRAME_LISTS ..    each frame's count, the free lists, the image's inodes
//!                   (`fs::INODES`), then files' and the heap's frames, growing up
//!          .. RAM   programs' pages and page tables, growing down
//! RAM .. END        the image: its files' pages, never written
//! ```
//!
//! Files' pages outlive the programs that wrote them, so they are kept
//! apart, and what a step frees leaves whole 2 MiB pages to give back
//! The heap's large blocks are mapped at HEAP_VIRT. Frames are
//! counted (fork shares them), each end's freed ones reused first, and
//! they go back to the host while the program waits for input
//! (`give_back`). docs/memory.md says why each is so.

use crate::{Global, paging, phys};
use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use core::slice;
use kernook_abi::*;

pub const PAGE: u64 = kernook_abi::PAGE_SIZE;

// ## Frames

/// What a frame is for, which says its end of RAM.
#[derive(Clone, Copy, PartialEq)]
pub enum Pool {
    /// A program's pages and its page tables, which go with them: the top.
    Programs,
    /// Files' pages, and the heap's (which it never frees): the bottom.
    Files,
    Heap,
}

/// The two ends, each frame's list.
const BOTTOM: usize = 0;
const TOP: usize = 1;

/// The lowest frame handed out from the top so far: those past it are
/// the top's.
static UNUSED_END: Global<u64> = Global::new(0);
/// The next frame from the bottom: from it up to UNUSED_END, frames
/// never were handed out.
static UNUSED_START: Global<u64> = Global::new(0);
/// RAM's size, from the boot block: where the image starts.
static RAM: Global<u64> = Global::new(0);
/// The image's end, page-aligned.
static END: Global<u64> = Global::new(0);
static FREE: Global<FreeLists> = Global::new(FreeLists::new());
/// How many hold each frame, less one, from END down (the image's, then
/// programs' from RAM's top): a file's frame counts the file (`fs::Pages`)
/// and each mapping. Less one, so that an image page, held by its file
/// (or the image, once its file is copied: never freed) until a mapping
/// shares it, needs no count written: the host gave them all zero. At FRAME_LISTS, not on the
/// heap, which counts the frames it takes.
static EXTRA_REFS: Global<&mut [u32]> = Global::new(&mut []);
const _: () = assert!(size_of::<u64>() + size_of::<u32>() == FRAME_LIST_BYTES as usize);

/// The frames handed out but the heap's so far, counted in debug builds only (0 in
/// release), for the trace: a truncate of a file from the image copies only
/// what it keeps (files.md).
pub static FRAMES_TAKEN: Global<u64> = Global::new(0);

/// Freed frames, each end's reused last freed first: two stacks in one
/// buffer with a slot for every frame, the bottom's from its start, the
/// top's from its end, so neither ever runs out of room.
struct FreeLists {
    slots: &'static mut [u64],
    /// Each list's length, by end.
    len: [usize; 2],
    /// How many frames were free at the last give-back, or fewer since
    /// (taken again): those past it are `freed`.
    released: usize,
}

impl FreeLists {
    const fn new() -> FreeLists {
        FreeLists { slots: &mut [], len: [0; 2], released: 0 }
    }

    /// The slot of `end`'s list `i` from its bottom.
    fn slot(&mut self, end: usize, i: usize) -> &mut u64 {
        let at = if end == BOTTOM { i } else { self.slots.len() - 1 - i };
        &mut self.slots[at]
    }

    fn total(&self) -> usize {
        self.len[BOTTOM] + self.len[TOP]
    }

    /// A frame freed at `end`, zeroed if `zero`: given back or not, it may
    /// hold old data.
    fn pop(&mut self, end: usize, zero: bool) -> Option<u64> {
        let len = self.len[end].checked_sub(1)?;
        self.len[end] = len;
        let frame = *self.slot(end, len);
        self.released = self.released.min(self.total());
        if zero {
            bytes(frame).fill(0);
        }
        Some(frame)
    }

    /// `frame` freed: to the list of the end it came from.
    fn push(&mut self, frame: u64) {
        let end = (frame >= *UNUSED_END.get()) as usize;
        let len = self.len[end];
        *self.slot(end, len) = frame;
        self.len[end] = len + 1;
    }
}

/// RAM of `ram` bytes, then the image, `image_len` bytes, whose metadata has
/// `inodes` dinodes; returns their table (`fs::INODES`), zeroed as the host
/// left it.
pub fn init(ram: u64, image_len: u64, inodes: usize) -> &'static mut [crate::fs::Slot] {
    *RAM.get() = ram;
    *UNUSED_END.get() = ram;
    *END.get() = ram + image_len.next_multiple_of(PAGE);
    let frames = (*END.get() / PAGE) as usize;
    *EXTRA_REFS.get() = unsafe { slice::from_raw_parts_mut(phys(FRAME_LISTS).cast(), frames) };
    // The free lists after the counts (FRAME_LIST_BYTES a frame in all,
    // which the VMM's small_pages_end counts on), off the heap too: it takes
    // freed frames. A slot for every frame, in memory the allocator never
    // gave. The host backs only the pages that fill.
    let list = FRAME_LISTS + (frames * size_of::<u32>()).next_multiple_of(size_of::<u64>()) as u64;
    FREE.get().slots = unsafe { slice::from_raw_parts_mut(phys(list).cast(), frames) };
    let table = list + (frames * size_of::<u64>()) as u64;
    *UNUSED_START.get() = (table + inodes as u64 * INODE_SLOT_BYTES).next_multiple_of(PAGE);
    // The large blocks' tables made before any address space copies the
    // top level: mapped later, they would be the boot tables' alone.
    #[cfg(debug_assertions)]
    crate::alloc_trace::boot(*UNUSED_START.get(), ram);
    paging::leaf_table(kernook_abi::BOOT_PAGE_TABLES, HEAP_VIRT);
    unsafe { slice::from_raw_parts_mut(phys(table).cast(), inodes) }
}

pub fn ram() -> u64 {
    *RAM.get()
}

/// Whether `frame` is the image's, which is never written (I1:
/// `docs/files.md`).
pub fn in_image(frame: u64) -> bool {
    frame >= ram()
}

pub fn bytes(frame: u64) -> &'static mut [u8] {
    unsafe { slice::from_raw_parts_mut(phys(frame), PAGE as usize) }
}

/// RAM not in use: never handed out, and freed.
pub fn free_bytes() -> u64 {
    *UNUSED_END.get() - *UNUSED_START.get() + FREE.get().total() as u64 * PAGE
}

/// A zeroed frame for `pool`.
#[cfg_attr(debug_assertions, track_caller)]
pub fn alloc(pool: Pool) -> u64 {
    take(pool, true)
}

/// A frame its caller writes whole (copy-on-write's copy), so one reused
/// isn't zeroed first.
#[cfg_attr(debug_assertions, track_caller)]
pub fn alloc_to_overwrite(pool: Pool) -> u64 {
    take(pool, false)
}

/// A frame from `pool`'s end: one freed there, else one never handed
/// out, else (the ends met) one freed at the other end.
#[cfg_attr(debug_assertions, track_caller)]
fn take(pool: Pool, zero: bool) -> u64 {
    if cfg!(debug_assertions) && pool != Pool::Heap {
        *FRAMES_TAKEN.get() += 1;
    }
    let end = if pool == Pool::Programs { TOP } else { BOTTOM };
    // Its count is 0 (one holder) either way: never written, or set back
    // when freed.
    let frame = FREE.get().pop(end, zero).unwrap_or_else(|| fresh(end, zero));
    #[cfg(debug_assertions)]
    crate::alloc_trace::taken(frame, zero, pool == Pool::Heap, core::panic::Location::caller());
    frame
}

/// None freed at `end`: one never handed out, else (the ends met) one
/// freed at the other end. Apart from `take`, so that the common case
/// stays small where it is inlined.
#[inline(never)]
fn fresh(end: usize, zero: bool) -> u64 {
    let other = || FREE.get().pop(1 - end, zero);
    unused(end).or_else(other).unwrap_or_else(|| out_of_memory())
}

/// A frame never handed out, so still zero, as the host gave it, from
/// `end`; none once the ends meet.
fn unused(end: usize) -> Option<u64> {
    let (start, top) = (UNUSED_START.get(), UNUSED_END.get());
    if *start == *top {
        return None;
    }
    if end == TOP {
        *top -= PAGE;
        return Some(*top);
    }
    *start += PAGE;
    Some(*start - PAGE)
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
        FREE.get().push(frame);
        #[cfg(debug_assertions)]
        crate::alloc_trace::put(frame);
    }
}

fn extra_refs(frame: u64) -> &'static mut u32 {
    &mut EXTRA_REFS.get()[((*END.get() - frame) / PAGE - 1) as usize]
}

/// RAM is all used, by programs or the kernel: the run ends, killed (137,
/// as Docker's OOM killer), not a panic. The limit is the VM's: a harness
/// that needs more raises `-m`.
pub fn out_of_memory() -> ! {
    crate::log!("out of memory: the run ends, killed");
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
pub struct KernelHeap {
    /// Each class's free blocks, each holding the next's address.
    free: Global<[*mut u8; CLASSES]>,
    /// Each class's page being cut, as needed (threading a fresh page's
    /// blocks into the free list at once cost startup 3.3%): its next
    /// block and its end.
    fresh: Global<[(*mut u8, *mut u8); CLASSES]>,
    /// Where the next large block goes: past it, nothing is mapped.
    top: Global<u64>,
}

/// Size classes: powers of two from SMALLEST, up to all the memory the
/// kernel maps. The first SMALL, up to a page, are cut from a page; every
/// block is aligned to its size.
const SMALLEST: usize = 16;
const CLASSES: usize = (MEMORY_MAX.trailing_zeros() - SMALLEST.trailing_zeros() + 1) as usize;
const SMALL: usize = (PAGE.trailing_zeros() - SMALLEST.trailing_zeros() + 1) as usize;

#[cfg_attr(not(debug_assertions), global_allocator)]
pub static HEAP: KernelHeap = KernelHeap {
    free: Global::new([ptr::null_mut(); CLASSES]),
    fresh: Global::new([(ptr::null_mut(), ptr::null_mut()); CLASSES]),
    top: Global::new(HEAP_VIRT),
};

/// The heap's allocations so far, counted in debug builds only (0 in
/// release): hot paths make none (memory.md), as the trace's lines show.
pub static HEAP_ALLOCS: Global<u64> = Global::new(0);

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if cfg!(debug_assertions) {
            *HEAP_ALLOCS.get() += 1;
        }
        let class = class(layout);
        let free = &mut self.free.get()[class];
        if !free.is_null() {
            let block = *free;
            *free = unsafe { block.cast::<*mut u8>().read() };
            return block;
        }
        let size = (SMALLEST << class) as u64;
        if class >= SMALL {
            return self.large(size);
        }
        let (next, end) = &mut self.fresh.get()[class];
        if *next == *end {
            *next = phys(heap_frame());
            *end = unsafe { next.add(PAGE as usize) };
        }
        let block = *next;
        *next = unsafe { next.add(size as usize) };
        block
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let free = &mut self.free.get()[class(layout)];
        unsafe { ptr.cast::<*mut u8>().write(*free) };
        *free = ptr;
    }
}

pub fn class(layout: Layout) -> usize {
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
        map_heap(block, size);
        block as *mut u8
    }
}

/// A frame for the heap, which needn't be zeroed.
fn heap_frame() -> u64 {
    take(Pool::Heap, false)
}

/// Map [addr, addr + len) of the heap, each page to a heap frame.
fn map_heap(addr: u64, len: u64) {
    paging::map_kernel(addr, len / PAGE, &mut heap_frame);
}

// ## Giving frames back

/// The frames freed since the last give-back, less those taken again
/// since: what a give-back now could return that the last didn't, which
/// each WAIT tells the host (its policy decides when: docs/memory.md).
/// Only the kernel sees a frame reused between two WAITs.
pub fn freed() -> usize {
    let free = FREE.get();
    free.total() - free.released
}

/// The host's 2 MiB pages, what give-back gives back whole.
const HUGE: u64 = HUGE_PAGE_SIZE;
const HUGE_FRAMES: u16 = (HUGE / PAGE) as u16;

/// Give the host back each 2 MiB page whose frames are all free: giving
/// back part of one splits the host's page, and the next step pays an EPT
/// fault for each 4 KiB of it (a 300 MiB toucher's 70,000); a page
/// given back whole costs it one. Again each time, those given back before
/// too: the host may hold them again since (a frame reused, then freed).
/// The free lists stay as they were, and nothing comes from the heap: which
/// frames the heap gets moves its blocks' addresses, and a run's journal
/// must not depend on them (the kernel showed them, in wait keys and
/// pipes' numbers, until both were counted: `file::object_ino`).
pub fn give_back() {
    #[cfg(debug_assertions)]
    crate::alloc_trace::give_back();
    let lists = FREE.get();
    let pages = ram().div_ceil(HUGE) as usize;
    // Each page's free frames, counted in the room between the two lists
    // (`ROOM_SUFFICES`).
    let () = ROOM_SUFFICES;
    let (bottom, rest) = lists.slots.split_at_mut(lists.len[BOTTOM]);
    let (room, top) = rest.split_at_mut(rest.len() - lists.len[TOP]);
    let free = unsafe { slice::from_raw_parts_mut(room.as_mut_ptr().cast::<u16>(), pages) };
    free.fill(0);
    for &frame in bottom.iter().chain(top.iter()) {
        free[(frame / HUGE) as usize] += 1;
    }
    // Sent a batch at a time, from the stack.
    let mut batch = [0u64; 64];
    let mut n = 0;
    for (page, _) in free.iter().enumerate().filter(|(_, count)| **count == HUGE_FRAMES) {
        batch[n] = page as u64 * HUGE;
        n += 1;
        if n == batch.len() {
            send(&batch);
            n = 0;
        }
    }
    send(&batch[..n]);
    lists.released = lists.total();
}

/// The free lists have a slot for every frame, and the frames the lists
/// themselves take (`FRAME_LIST_BYTES` a frame) are never on them: their
/// slots alone hold a count for every 2 MiB page, whatever RAM's size and
/// however much of it is free.
const ROOM_SUFFICES: () = {
    let list_frames_per_page = FRAME_LIST_BYTES * HUGE_FRAMES as u64 / PAGE;
    assert!(list_frames_per_page * size_of::<u64>() as u64 >= size_of::<u16>() as u64);
};

/// RELEASE `pages` (2 MiB pages' addresses).
fn send(pages: &[u64]) {
    let bytes = unsafe { slice::from_raw_parts(pages.as_ptr().cast::<u8>(), size_of_val(pages)) };
    crate::hypercall::give_back(bytes);
}
