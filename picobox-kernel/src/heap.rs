//! The kernel heap, a user of RAM's frames: its large blocks are mapped
//! at HEAP_VIRT. docs/memory.md says why.

use crate::arch::phys;
use crate::frame::{PAGE, kernel, out_of_memory};
use crate::{OneCpu, paging};
use core::alloc::{GlobalAlloc, Layout};
use core::{cell::Cell, ptr};
use picobox_abi::{BOOT_PAGE_TABLES, MEMORY_MAX};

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
    free: [Cell<*mut u8>; CLASSES] = [const { Cell::new(ptr::null_mut()) }; CLASSES],
    /// Each class's page being cut, as needed (threading a fresh page's
    /// blocks into the free list at once cost startup 3.3%): its next
    /// block and its end.
    cutting: [(Cell<*mut u8>, Cell<*mut u8>); CLASSES] =
        [const { (Cell::new(ptr::null_mut()), Cell::new(ptr::null_mut())) }; CLASSES],
    /// Where the next large block goes: past it, nothing is mapped.
    top: Cell<u64> = Cell::new(HEAP_VIRT),
}

/// The large blocks' tables, made once RAM has frames and before any
/// address space copies the top level: mapped later, they would be the
/// boot tables' alone.
pub fn init() {
    paging::leaf_table(BOOT_PAGE_TABLES.0, HEAP_VIRT).unwrap();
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

// SAFETY: a block is at least its layout's size and aligned to it (a
// class's size is a power of two at least both, and every block is aligned
// to its class's size), and no block is handed out twice before it is
// freed: a free list's blocks came back through `dealloc`, a fresh page's
// are cut once each.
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
            return self.large(size);
        }
        let (next, end) = &self.cutting[class];
        if next.get() == end.get() {
            next.set(phys(kernel()));
            end.set(next.get().wrapping_add(PAGE as usize));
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
    /// A new large block of `size` bytes, mapped at the top: apart from
    /// `alloc`, which is inlined at every allocation (inlined too, it made
    /// rm conda +0.4%).
    #[inline(never)]
    fn large(&self, size: u64) -> *mut u8 {
        let block = self.top.get().next_multiple_of(size);
        let top = block + size;
        self.top.set(top);
        if top > HEAP_END {
            out_of_memory();
        }
        paging::map_kernel(block, size / PAGE, &mut kernel);
        block as *mut u8
    }
}
