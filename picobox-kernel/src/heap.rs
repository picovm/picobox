//! The kernel heap: abi's `HEAP`, in the kernel's first GiB, reached
//! through the direct map. docs/memory.md says why.

use crate::OneCpu;
use crate::arch::phys;
use crate::frame::{PAGE, out_of_memory};
use core::alloc::{GlobalAlloc, Layout};
use core::{cell::Cell, ptr};
use picobox_abi::{HEAP as ROOM, MEMORY_MAX};

/// Each allocation comes from a free list for its size class (`CLASSES`),
/// else is a new block: one of up to a page is cut from a page of its
/// class's own, a larger one is whole pages; both the next of the room
/// (`top`), never given back, a freed block staying on its class's list.
struct KernelHeap {
    /// Each class's free blocks, each holding the next's address.
    free: [Cell<*mut u8>; CLASSES] = [const { Cell::new(ptr::null_mut()) }; CLASSES],
    /// Each class's page being cut, as needed (threading a fresh page's
    /// blocks into the free list at once cost startup 3.3%): its next
    /// block, page-aligned (null at first) once the page is all cut: the
    /// page is aligned (`fresh`) and its blocks a power of two up to it.
    cutting: [Cell<*mut u8>; CLASSES] = [const { Cell::new(ptr::null_mut()) }; CLASSES],
    /// The room's first byte never handed out (a physical address).
    top: Cell<u64> = Cell::new(ROOM.0),
}

/// Size classes: powers of two from SMALLEST, up to all the memory the
/// kernel maps. The first SMALL, up to a page, are cut from a page; every
/// block is aligned to its size.
const SMALLEST: usize = 16;
const CLASSES: usize = (MEMORY_MAX.trailing_zeros() - SMALLEST.trailing_zeros() + 1) as usize;
const SMALL: usize = (PAGE.trailing_zeros() - SMALLEST.trailing_zeros() + 1) as usize;

#[global_allocator]
static HEAP: OneCpu<KernelHeap> = OneCpu(KernelHeap { .. });

/// The heap's allocations so far, counted in debug builds only (0 in
/// release): hot paths make none (memory.md), as the trace's lines show.
pub static HEAP_ALLOCS: OneCpu<Cell<u64>> = OneCpu(Cell::new(0));

/// The bytes of the heap's room handed out, its free blocks among them:
/// /proc/meminfo's Slab, as the heap is outside RAM (`MemFree`).
pub fn used() -> u64 {
    HEAP.top.get() - ROOM.0
}

/// The bytes of the heap's room never handed out.
pub fn left() -> u64 {
    ROOM.1 - HEAP.top.get()
}

// SAFETY: a block is at least its layout's size and aligned to it (a
// class's size is a power of two at least both, and every block is aligned
// to its class's size), and no block is handed out twice before it is
// freed: a free list's blocks came back through `dealloc`, a fresh page's
// are cut once each, and the room's are handed out once each.
unsafe impl GlobalAlloc for OneCpu<KernelHeap> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if cfg!(debug_assertions) {
            HEAP_ALLOCS.update(|n| n + 1);
        }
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
        if next.get().addr().is_multiple_of(PAGE as usize) {
            next.set(self.fresh(PAGE));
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
    /// to `size`; the run ends once the room is used up. Apart from
    /// `alloc`, which is inlined at every allocation (inlined too, it made
    /// rm conda +0.4%; `alloc` itself out of line, rm conda +1.63% and
    /// startup +1.16%, measured 2026-11-27).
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
