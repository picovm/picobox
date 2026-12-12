//! Physical memory, one pool for the kernel heap and page frames. RAM:
//!
//! ```text
//! 0 .. HEAP_START   boot page tables, the kernel and its stack, the boot block
//! HEAP_START ..     the kernel heap, growing up as needed
//!          .. top   page frames for programs and page tables, growing down
//! ```
//!
//! They meet when RAM runs out. The host backs RAM with 2 MiB pages (above
//! its first 4 MiB) and zeroes each on first touch, so both stay packed at their ends, and freed
//! frames are reused first (LIFO): a run touches few host pages, and
//! addresses are the same every run. Freed frames go back to the host
//! (`give_back`) while the program waits for input, so a live environment
//! holds the memory it uses, not the most it ever used. Frames are counted: fork shares them
//! until one side writes. The image's pages (above RAM) are mapped in
//! place, never counted or freed.

use crate::{Global, phys};
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;
use linked_list_allocator::Heap;

pub const PAGE: u64 = 4096;
const HEAP_START: u64 = 2 << 20;
/// The heap grows a host page at a time.
const HEAP_GROWTH: usize = 2 << 20;

/// The lowest frame handed out so far; below it, frames never were.
static NEXT: Global<u64> = Global::new(worldline_abi::RAM_SIZE);
static FREE: Global<Vec<u64>> = Global::new(Vec::new());
/// FREE[..RELEASED] went back to the host, lazily: they read as their old
/// data or as zero.
static RELEASED: Global<usize> = Global::new(0);
/// How many mappings share each frame handed out, from the top of RAM down
/// (it grows as they do, not with RAM's size); a file's frame for shared
/// mappings counts one more, the file's own (see `Node::pages`).
static REFS: Global<Vec<u16>> = Global::new(Vec::new());

/// `frame`'s place in REFS; None above RAM (the image's pages).
fn refs(frame: u64) -> Option<&'static mut u16> {
    let below_top = worldline_abi::RAM_SIZE.checked_sub(frame + PAGE)?;
    REFS.get().get_mut((below_top / PAGE) as usize)
}

/// It carves allocations from the bottom, which touches few host pages (a
/// buddy allocator writes into each half it splits).
struct KernelHeap(Global<Heap>);

#[global_allocator]
static HEAP: KernelHeap = KernelHeap(Global::new(Heap::empty()));

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let heap = self.0.get();
        loop {
            if let Ok(p) = heap.allocate_first_fit(layout) {
                return p.as_ptr();
            }
            let by = (layout.size() + layout.align()).next_multiple_of(HEAP_GROWTH);
            let top = heap.top() as u64 - worldline_abi::DIRECT_MAP;
            assert!(top + by as u64 <= *NEXT.get(), "out of memory");
            unsafe { heap.extend(by) };
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { self.0.get().deallocate(NonNull::new_unchecked(ptr), layout) };
    }
}

pub fn init() {
    unsafe { HEAP.0.get().init(phys(HEAP_START), HEAP_GROWTH) };
}

/// RAM not in use: between the heap and the frames, and freed frames.
pub fn free_bytes() -> u64 {
    let top = HEAP.0.get().top() as u64 - worldline_abi::DIRECT_MAP;
    *NEXT.get() - top + FREE.get().len() as u64 * PAGE
}

/// A zeroed frame. Running out panics (there is no OOM killer).
pub fn alloc() -> u64 {
    let frame = match FREE.get().pop() {
        // Given back or not, it may hold old data (see give_back).
        Some(frame) => {
            let released = RELEASED.get();
            *released = (*released).min(FREE.get().len());
            unsafe { phys(frame).write_bytes(0, PAGE as usize) };
            frame
        }
        // Never used, so still zero, as the host gave it.
        None => {
            let next = NEXT.get();
            *next -= PAGE;
            let top = HEAP.0.get().top() as u64 - worldline_abi::DIRECT_MAP;
            assert!(*next >= top, "out of memory");
            REFS.get().push(0);
            *next
        }
    };
    *refs(frame).unwrap() = 1;
    frame
}

/// One more mapping of `frame`.
pub fn share(frame: u64) {
    if let Some(refs) = refs(frame) {
        *refs += 1;
    }
}

/// Whether a write must copy `frame` first (a shared mapping's never is).
pub fn shared(frame: u64) -> bool {
    refs(frame).is_none_or(|r| *r > 1)
}

/// One mapping of `frame` fewer; the last frees it.
pub fn release(frame: u64) {
    if let Some(refs) = refs(frame) {
        *refs -= 1;
        if *refs == 0 {
            FREE.get().push(frame);
        }
    }
}

/// Free frames kept back from the host (32 MiB), the last freed, which are
/// reused first: a typical next step runs in them, without the host
/// faulting pages in again (giving all back cost a Python step 9%).
const KEEP: usize = 8192;

/// Give the host back the frames freed since the last time, but `KEEP`.
pub fn give_back() {
    let free = FREE.get();
    let released = *RELEASED.get();
    let to = free.len().saturating_sub(KEEP).max(released);
    let bytes: Vec<u8> = free[released..to].iter().flat_map(|f| f.to_le_bytes()).collect();
    if !bytes.is_empty() {
        crate::out(crate::RELEASE, &bytes);
    }
    *RELEASED.get() = to;
}
