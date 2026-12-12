//! The kernel heap: abi's `HEAP`, in the kernel's first GiB, reached
//! through the direct map. docs/memory.md says why.

use crate::OneCpu;
use crate::arch::phys;
use crate::frame::out_of_memory;
use core::alloc::{GlobalAlloc, Layout};
use core::{cell::Cell, ptr};
use picobox_abi::{HEAP as ROOM, MEMORY_MAX, PAGE_SIZE};

/// Each allocation comes from the free list for its size class
/// (`CLASSES`), or else is a new block. A new block of up to a page is cut
/// from a page of its class's own, and a larger one is whole pages; both
/// come from the room's next unused bytes (`top`), which are never given
/// back. A freed block stays on its class's list.
struct KernelHeap {
    /// Each class's free blocks, each holding the next's address.
    free: [Cell<*mut u8>; CLASSES] = [const { Cell::new(ptr::null_mut()) }; CLASSES],
    /// For each small class, the next block to cut from the page it is
    /// cutting up. Blocks are cut one at a time as they are needed;
    /// threading a fresh page's blocks onto the free list all at once cost
    /// startup 3.3%. A page-aligned pointer (null at first) means the page
    /// is all cut and the next block needs a fresh page: pages are aligned
    /// (`fresh`) and block sizes are powers of two up to a page, so the
    /// last block ends exactly on the page's end.
    cutting: [Cell<*mut u8>; CLASSES] = [const { Cell::new(ptr::null_mut()) }; CLASSES],
    /// The room's first byte never handed out (a physical address).
    top: Cell<u64> = Cell::new(ROOM.0),
}

/// Size classes: powers of two from SMALLEST up to all the memory the
/// kernel maps. The first SMALL classes, up to a page, are cut from a page.
/// Every block is aligned to its size.
const SMALLEST: usize = 16;
const CLASSES: usize = (MEMORY_MAX.trailing_zeros() - SMALLEST.trailing_zeros() + 1) as usize;
const SMALL: usize = (PAGE_SIZE.trailing_zeros() - SMALLEST.trailing_zeros() + 1) as usize;

#[global_allocator]
static HEAP: OneCpu<KernelHeap> = OneCpu(KernelHeap { .. });

/// The bytes of the heap's room handed out, counting its free blocks. This
/// is /proc/meminfo's Slab, because the heap is outside RAM (`MemFree`).
pub fn used() -> u64 {
    HEAP.top.get() - ROOM.0
}

/// The bytes of the heap's room never handed out.
pub fn left() -> u64 {
    ROOM.1 - HEAP.top.get()
}

// SAFETY: a block is at least its layout's size and aligned to it, because
// a class's size is a power of two at least both, and every block is
// aligned to its class's size. No block is handed out twice before it is
// freed: a free list's blocks came back through `dealloc`, a fresh page's
// blocks are cut once each, and the room's bytes are handed out once each.
unsafe impl GlobalAlloc for OneCpu<KernelHeap> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let class = class(layout);
        let free = &self.free[class];
        let block = free.get();
        if !block.is_null() {
            // SAFETY: a free block holds the next's address (`dealloc`).
            free.set(unsafe { block.cast::<*mut u8>().read() });
            return block;
        }
        let size = (SMALLEST << class) as u64;
        if class >= SMALL {
            return self.fresh(size);
        }
        let next = &self.cutting[class];
        if next.get().addr().is_multiple_of(PAGE_SIZE as usize) {
            next.set(self.fresh(PAGE_SIZE));
        }
        let block = next.get();
        next.set(block.wrapping_add(size as usize));
        block
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let free = &self.free[class(layout)];
        // SAFETY: `ptr` is a block of this class (`alloc`'s), now unused,
        // and at least SMALLEST bytes, room for the address.
        unsafe { ptr.cast::<*mut u8>().write(free.get()) };
        free.set(ptr);
    }
}

fn class(layout: Layout) -> usize {
    let size = layout.size().max(layout.align()).max(SMALLEST).next_power_of_two();
    (size.trailing_zeros() - SMALLEST.trailing_zeros()) as usize
}

impl KernelHeap {
    /// `size` bytes (a power of two) of the room never handed out, aligned
    /// to `size`; the run ends once the room is used up. This is kept apart
    /// from `alloc`, which is inlined at every allocation: inlining this too
    /// made fork +0.12%, and putting `alloc` itself out of line made rm
    /// conda +1.63% and startup +1.16%.
    #[inline(never)]
    fn fresh(&self, size: u64) -> *mut u8 {
        let block = self.top.get().next_multiple_of(size);
        let top = block + size;
        if top > ROOM.1 {
            out_of_memory();
        }
        self.top.set(top);
        phys(block)
    }
}
