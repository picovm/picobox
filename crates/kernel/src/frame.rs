//! Physical memory, one pool for the kernel heap and page frames. RAM:
//!
//! ```text
//! 0 .. HEAP_START   boot page tables, the kernel and its stack, the boot block
//! HEAP_START ..     the kernel heap, first the frame lists, growing up as needed
//!          .. top   page frames for programs, files' data, and page tables,
//!                   growing down
//! ```
//!
//! They meet when RAM runs out. The host backs RAM with 2 MiB pages (above
//! `small_pages`) and zeroes each on first touch, so both regions stay
//! packed at their ends, and freed frames are reused first (LIFO): a run
//! touches few host pages, and addresses are the same every run. Freed
//! frames go back to the host (`give_back`) while the program waits for
//! input, so a live environment holds what it uses, not its peak. Frames
//! are counted: fork shares them until one side writes. The image's pages
//! (above RAM) are mapped in place, never counted or freed.

use crate::{Global, phys};
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;
use linked_list_allocator::Heap;
use worldline_abi::{FRAME_LIST_BYTES, HEAP_START, HUGE_PAGE_SIZE};

pub const PAGE: u64 = worldline_abi::PAGE_SIZE;
/// The heap grows a host page at a time.
const HEAP_GROWTH: usize = HUGE_PAGE_SIZE as usize;

/// The lowest frame handed out so far; below it, frames never were.
static NEXT: Global<u64> = Global::new(0);
/// RAM's size, from the boot block.
static RAM: Global<u64> = Global::new(0);
static FREE: Global<Vec<u64>> = Global::new(Vec::new());
/// FREE[..RELEASED] went back to the host, lazily: they read as their old
/// data or as zero.
static RELEASED: Global<usize> = Global::new(0);
/// How many mappings share each frame handed out, from the top of RAM
/// down; a file's frame counts one more, the file's own (`fs::Data`).
static REFS: Global<Vec<u16>> = Global::new(Vec::new());
const _: () = assert!(size_of::<u64>() + size_of::<u16>() == FRAME_LIST_BYTES as usize);

/// `frame`'s place in REFS; None above RAM (the image's pages).
fn refs(frame: u64) -> Option<&'static mut u16> {
    let below_top = RAM.get().checked_sub(frame + PAGE)?;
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

pub fn init(ram: u64) {
    *RAM.get() = ram;
    *NEXT.get() = ram;
    unsafe { HEAP.0.get().init(phys(HEAP_START), HEAP_GROWTH) };
    // Room for every frame, reserved now, on the heap where the VMM's
    // small_pages expects it (FRAME_LIST_BYTES a frame): growing by
    // doubling later would hold two buffers at once, more than the reserve
    // when a killed process frees GBs. The host backs only the pages that
    // fill.
    FREE.get().reserve_exact((ram / PAGE) as usize);
    REFS.get().reserve_exact((ram / PAGE) as usize);
}

pub fn ram() -> u64 {
    *RAM.get()
}

/// RAM kept for the kernel (page tables, its heap): programs and files
/// may not have it, so running out of memory ends a process or a write,
/// not the kernel.
const RESERVE: u64 = 16 << 20;
/// RAM files' data may not have either: a full file system is ENOSPC to
/// the write, as a full tmpfs answers, rather than killing the writer at
/// its next page.
const FILE_RESERVE: u64 = 2 * RESERVE;

/// A frame for the pages of processes out of memory, which die: below the
/// heap, so not counted (`refs` has none), however often it is mapped.
const SCRATCH: u64 = HEAP_START - PAGE;
/// The scratch frame was handed out since the last look (`out_of_memory`).
static OOM: Global<bool> = Global::new(false);

/// Whether a page fault just ran out of memory (and the look resets).
pub fn out_of_memory() -> bool {
    core::mem::take(OOM.get())
}

/// A frame's bytes.
pub fn bytes(frame: u64) -> &'static mut [u8] {
    unsafe { core::slice::from_raw_parts_mut(phys(frame), PAGE as usize) }
}

/// A frame for a file's page, unless RAM is down to `FILE_RESERVE`.
pub fn alloc_file() -> Option<u64> {
    (free_bytes() >= FILE_RESERVE).then(alloc)
}

/// A frame for a program's page. With RAM down to the reserve, the
/// process is out of memory (`killed`).
pub fn alloc_user() -> u64 {
    if free_bytes() >= RESERVE { alloc() } else { killed() }
}

/// The process is out of memory: it is killed, as Linux's OOM killer
/// would, and meanwhile gets the scratch frame, so that the fault (or the
/// kernel's copy into its memory) completes.
pub fn killed() -> u64 {
    crate::proc::out_of_memory();
    *OOM.get() = true;
    SCRATCH
}

/// RAM not in use: between the heap and the frames, and freed frames.
pub fn free_bytes() -> u64 {
    let top = HEAP.0.get().top() as u64 - worldline_abi::DIRECT_MAP;
    *NEXT.get() - top + FREE.get().len() as u64 * PAGE
}

/// A zeroed frame, for the kernel (programs' pages: `alloc_user`).
/// Running out of the reserve too panics.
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
pub fn needs_copy(frame: u64) -> bool {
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
    // The addresses as they are in memory (little-endian u64s): a copy
    // could take more than the reserve, after a process of GBs ended.
    let frames = &free[released..to];
    let bytes =
        unsafe { core::slice::from_raw_parts(frames.as_ptr().cast::<u8>(), frames.len() * 8) };
    crate::host::out(worldline_abi::RELEASE, 0, bytes);
    *RELEASED.get() = to;
}
