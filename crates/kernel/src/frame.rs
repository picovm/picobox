//! Physical memory: RAM, then the image, one pool of frames for the kernel
//! heap, programs, and files:
//!
//! ```text
//! 0 .. FRAME_LISTS  boot page tables, the kernel and its stack, the boot block
//! FRAME_LISTS ..    each frame's count, the free list, the image's inodes
//!                   (`fs::INODES`), then the kernel heap's frames, growing up
//!          .. RAM   page frames for programs, page tables, and files' copies
//!                   and new pages, growing down
//! RAM .. END        the image: its files' pages, never written
//! ```
//!
//! The heap is mapped at HEAP_VIRT a page at a time, from any free frame.
//! Frames are counted (fork shares them), freed ones are reused first, and
//! they go back to the host while the program waits for input
//! (`give_back`). docs/memory.md says why each is so.

use crate::{Global, paging, phys};
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};
use core::slice;
use kernook_abi::{FRAME_LIST_BYTES, FRAME_LISTS, INODE_SLOT_BYTES};
use linked_list_allocator::Heap;

pub const PAGE: u64 = kernook_abi::PAGE_SIZE;
/// Where the kernel heap is mapped: a top-level page table entry of its
/// own in the kernel's half, which every address space shares.
const HEAP_VIRT: u64 = 0xffff_c000_0000_0000;

/// The lowest frame handed out from the top so far.
static UNUSED_END: Global<u64> = Global::new(0);
/// The heap's next frame from the bottom: from it up to UNUSED_END, frames
/// never were handed out.
static UNUSED_START: Global<u64> = Global::new(0);
/// RAM's size, from the boot block: where the image starts.
static RAM: Global<u64> = Global::new(0);
/// The image's end, page-aligned.
static END: Global<u64> = Global::new(0);
static FREE: Global<FreeList> = Global::new(FreeList::new());
/// How many hold each frame, less one, from END down (the image's, then
/// programs' from RAM's top): a file's frame counts the file (`fs::Pages`)
/// and each mapping. Less one, so that an image page, held by its file
/// (or the image, once its file is copied: never freed) until a mapping
/// shares it, needs no count written: the host gave them all zero. At FRAME_LISTS, not on the
/// heap, which counts the frames it takes.
static EXTRA_REFS: Global<&mut [u32]> = Global::new(&mut []);
const _: () = assert!(size_of::<u64>() + size_of::<u32>() == FRAME_LIST_BYTES as usize);

/// Freed frames, reused last freed first.
struct FreeList {
    free: Vec<u64>,
    /// free[..released] went back to the host, lazily: they read as their
    /// old data or as zero.
    released: usize,
}

impl FreeList {
    const fn new() -> FreeList {
        FreeList { free: Vec::new(), released: 0 }
    }

    /// A freed frame, zeroed if `zero`: given back or not, it may hold
    /// old data.
    fn pop(&mut self, zero: bool) -> Option<u64> {
        let frame = self.free.pop()?;
        self.released = self.released.min(self.free.len());
        if zero {
            bytes(frame).fill(0);
        }
        Some(frame)
    }
}

fn extra_refs(frame: u64) -> &'static mut u32 {
    &mut EXTRA_REFS.get()[((*END.get() - frame) / PAGE - 1) as usize]
}

/// Small allocations come from a free list for their size class
/// (`CLASSES`), else cut from a page of its own; the rest, first fit from
/// the bottom (docs/memory.md says why).
struct KernelHeap {
    heap: Global<Heap>,
    /// Each class's free blocks, each holding the next's address.
    free: Global<[*mut u8; CLASSES]>,
    /// Each class's page being cut, as needed (threading a fresh page's
    /// blocks into the free list at once cost startup 3.3%): its next
    /// block and its end.
    fresh: Global<[(*mut u8, *mut u8); CLASSES]>,
}

/// Size classes: powers of two from SMALLEST to SMALLEST << (CLASSES - 1).
/// A block cut from a page is aligned to its size.
const CLASSES: usize = 9;
const SMALLEST: usize = 16;

/// `layout`'s size class, unless it is larger than the largest.
fn class(layout: Layout) -> Option<usize> {
    let size = layout.size().max(layout.align()).max(SMALLEST).next_power_of_two();
    let class = (size.trailing_zeros() - SMALLEST.trailing_zeros()) as usize;
    (class < CLASSES).then_some(class)
}

#[global_allocator]
static HEAP: KernelHeap = KernelHeap {
    heap: Global::new(Heap::empty()),
    free: Global::new([ptr::null_mut(); CLASSES]),
    fresh: Global::new([(ptr::null_mut(), ptr::null_mut()); CLASSES]),
};

impl KernelHeap {
    fn first_fit(&self, layout: Layout) -> *mut u8 {
        let heap = self.heap.get();
        loop {
            if let Ok(p) = heap.allocate_first_fit(layout) {
                return p.as_ptr();
            }
            let by = (layout.size() + layout.align()).next_multiple_of(PAGE as usize);
            map_heap(heap.top() as u64, by as u64);
            unsafe { heap.extend(by) };
        }
    }
}

/// The heap's allocations so far, counted in debug builds only (0 in
/// release): hot paths make none (memory.md), as the trace's lines show.
pub static HEAP_ALLOCS: Global<u64> = Global::new(0);

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if cfg!(debug_assertions) {
            *HEAP_ALLOCS.get() += 1;
        }
        let Some(class) = class(layout) else { return self.first_fit(layout) };
        let free = &mut self.free.get()[class];
        if !free.is_null() {
            let block = *free;
            *free = unsafe { block.cast::<*mut u8>().read() };
            return block;
        }
        let (next, end) = &mut self.fresh.get()[class];
        if *next == *end {
            *next = self.first_fit(Layout::from_size_align(PAGE as usize, PAGE as usize).unwrap());
            *end = unsafe { next.add(PAGE as usize) };
        }
        let block = *next;
        *next = unsafe { next.add(SMALLEST << class) };
        block
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let Some(class) = class(layout) else {
            return unsafe { self.heap.get().deallocate(NonNull::new_unchecked(ptr), layout) };
        };
        let free = &mut self.free.get()[class];
        unsafe { ptr.cast::<*mut u8>().write(*free) };
        *free = ptr;
    }
}

/// Map [addr, addr + len) of the heap, each page to a freed frame, else the
/// next from the bottom.
fn map_heap(addr: u64, len: u64) {
    paging::map_kernel(addr, len / PAGE, &mut || {
        FREE.get().pop(true).unwrap_or_else(|| {
            let bottom = UNUSED_START.get();
            if *bottom == *UNUSED_END.get() {
                out_of_memory();
            }
            *bottom += PAGE;
            *bottom - PAGE
        })
    });
}

/// RAM of `ram` bytes, then the image, `image_len` bytes, whose metadata has
/// `inodes` dinodes; returns their table (`fs::INODES`), zeroed as the host
/// left it.
pub fn init(ram: u64, image_len: u64, inodes: usize) -> &'static mut [Option<crate::fs::InodeRef>] {
    *RAM.get() = ram;
    *UNUSED_END.get() = ram;
    *END.get() = ram + image_len.next_multiple_of(PAGE);
    let frames = (*END.get() / PAGE) as usize;
    *EXTRA_REFS.get() = unsafe { slice::from_raw_parts_mut(phys(FRAME_LISTS).cast(), frames) };
    // The free list after the counts (FRAME_LIST_BYTES a frame in all,
    // which the VMM's small_pages_end counts on), off the heap too: it takes
    // freed frames. A Vec over memory the allocator never gave, with room
    // for every frame, so it never grows (which would free it to the
    // heap). The host backs only the pages that fill.
    let list = FRAME_LISTS + (frames * size_of::<u32>()).next_multiple_of(size_of::<u64>()) as u64;
    FREE.get().free = unsafe { Vec::from_raw_parts(phys(list).cast(), 0, frames) };
    let table = list + (frames * size_of::<u64>()) as u64;
    *UNUSED_START.get() = (table + inodes as u64 * INODE_SLOT_BYTES).next_multiple_of(PAGE);
    map_heap(HEAP_VIRT, PAGE);
    unsafe { HEAP.heap.get().init(HEAP_VIRT as *mut u8, PAGE as usize) };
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

/// RAM is all used, by programs or the kernel: the run ends, killed (137,
/// as Docker's OOM killer), not a panic. The limit is the VM's: a harness
/// that needs more raises `-m`.
pub fn out_of_memory() -> ! {
    crate::log!("out of memory: the run ends, killed");
    crate::vmm::exit(128 + linux_raw_sys::general::SIGKILL as u64)
}

pub fn bytes(frame: u64) -> &'static mut [u8] {
    unsafe { slice::from_raw_parts_mut(phys(frame), PAGE as usize) }
}

/// RAM not in use: never handed out, and freed.
pub fn free_bytes() -> u64 {
    *UNUSED_END.get() - *UNUSED_START.get() + FREE.get().free.len() as u64 * PAGE
}

/// A zeroed frame, for the kernel or a program.
pub fn alloc() -> u64 {
    take(true)
}

/// A frame its caller writes whole (copy-on-write's copy), so one reused
/// isn't zeroed first.
pub fn alloc_to_overwrite() -> u64 {
    take(false)
}

/// The frames handed out so far, counted in debug builds only (0 in
/// release), for the trace: a truncate of a file from the image copies only
/// what it keeps (files.md).
pub static FRAMES_TAKEN: Global<u64> = Global::new(0);

fn take(zero: bool) -> u64 {
    if cfg!(debug_assertions) {
        *FRAMES_TAKEN.get() += 1;
    }
    // Or one never used, so still zero, as the host gave it. Its count is
    // 0 (one holder) either way: never written, or set back when freed.
    FREE.get().pop(zero).unwrap_or_else(|| {
        let next = UNUSED_END.get();
        if *next == *UNUSED_START.get() {
            out_of_memory();
        }
        *next -= PAGE;
        *next
    })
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
        FREE.get().free.push(frame);
    }
}

/// Free frames kept back from the host (32 MiB), the last freed, which are
/// reused first: a typical next step runs in them, without the host
/// faulting pages in again (giving all back cost a Python step 9%, and a
/// step writing and deleting a 32 MiB file 2x).
const KEEP: usize = 8192;

/// Give the host back the frames freed since the last time, but `KEEP`.
pub fn give_back() {
    let pool = FREE.get();
    let to = pool.free.len().saturating_sub(KEEP).max(pool.released);
    if to == pool.released {
        return;
    }
    // The addresses as they are in memory (little-endian u64s), not a
    // copy: after a process of GBs ends, that would be MBs of heap.
    let frames = &pool.free[pool.released..to];
    let bytes = unsafe { slice::from_raw_parts(frames.as_ptr().cast::<u8>(), frames.len() * 8) };
    crate::vmm::give_back(bytes);
    pool.released = to;
}
