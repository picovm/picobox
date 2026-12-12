//! Physical memory: RAM, one pool for the kernel heap and page frames, and
//! the disk, for files' pages. RAM:
//!
//! ```text
//! 0 .. HEAP_START   boot page tables, the kernel and its stack, the boot block
//! HEAP_START ..     the kernel heap, first the frame lists, growing up as needed
//!          .. top   page frames for programs and page tables, growing down
//! ```
//!
//! They meet when RAM runs out. The host backs RAM with 2 MiB pages (above
//! `small_pages`) and zeroes each on first touch, so both regions stay
//! packed at their ends, and freed frames are reused first (LIFO): a run
//! touches few host pages, and addresses are the same every run. Freed
//! frames go back to the host (`give_back`) while the program waits for
//! input, so a live environment holds what it uses, not its peak. Frames
//! are counted: fork shares them until one side writes. The disk (DISK) is
//! the image, whose pages files are written in place and never counted or
//! freed, then frames for files' new pages, handed out from the image's
//! end up, counted, and given back as RAM's are.

use crate::{Global, phys};
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;
use linked_list_allocator::Heap;
use worldline_abi::{DISK, DISK_SIZE, FRAME_LIST_BYTES, HEAP_START, HUGE_PAGE_SIZE};

pub const PAGE: u64 = worldline_abi::PAGE_SIZE;
/// The heap grows a host page at a time.
const HEAP_GROWTH: usize = HUGE_PAGE_SIZE as usize;

/// The lowest frame handed out so far; below it, frames never were.
static NEXT: Global<u64> = Global::new(0);
/// RAM's size, from the boot block.
static RAM: Global<u64> = Global::new(0);
static FREE: Global<Pool> = Global::new(Pool::new());
/// How many mappings share each frame handed out, from the top of RAM
/// down.
static REFS: Global<Vec<u16>> = Global::new(Vec::new());
const _: () = assert!(size_of::<u64>() + size_of::<u16>() == FRAME_LIST_BYTES as usize);

/// The disk's first frame after the image, and the end of what the VMM
/// has mapped of it.
static DISK_START: Global<u64> = Global::new(0);
static DISK_END: Global<u64> = Global::new(0);
/// The least the disk grows by; it doubles.
const DISK_GROWTH: u64 = 64 << 20;
static DISK_FREE: Global<Pool> = Global::new(Pool::new());
/// As REFS, for the disk's frames from DISK_START up; a file's frame
/// counts one more, the file's own (`fs::Data`).
static DISK_REFS: Global<Vec<u16>> = Global::new(Vec::new());

/// Freed frames, reused last freed first.
struct Pool {
    free: Vec<u64>,
    /// free[..released] went back to the host, lazily: they read as their
    /// old data or as zero.
    released: usize,
}

impl Pool {
    const fn new() -> Pool {
        Pool { free: Vec::new(), released: 0 }
    }

    /// A freed frame, zeroed: given back or not, it may hold old data.
    fn pop(&mut self) -> Option<u64> {
        let frame = self.free.pop()?;
        self.released = self.released.min(self.free.len());
        bytes(frame).fill(0);
        Some(frame)
    }

    /// Give the host back the frames freed since the last time, but the
    /// last `keep`.
    fn give_back(&mut self, keep: usize) {
        let to = self.free.len().saturating_sub(keep).max(self.released);
        if to == self.released {
            return;
        }
        // The addresses as they are in memory (little-endian u64s): a copy
        // could take more than the reserve, after a process of GBs ended.
        let frames = &self.free[self.released..to];
        let bytes =
            unsafe { core::slice::from_raw_parts(frames.as_ptr().cast::<u8>(), frames.len() * 8) };
        crate::host::out(worldline_abi::RELEASE, 0, bytes);
        self.released = to;
    }
}

/// `frame`'s count, in REFS or DISK_REFS; None for the image's pages.
fn refs(frame: u64) -> Option<&'static mut u16> {
    let (refs, index) = match frame.checked_sub(*DISK_START.get()) {
        Some(on_disk) => (DISK_REFS.get(), on_disk / PAGE),
        None => (REFS.get(), RAM.get().checked_sub(frame + PAGE)? / PAGE),
    };
    refs.get_mut(index as usize)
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

pub fn init(ram: u64, image_len: u64) {
    *RAM.get() = ram;
    *NEXT.get() = ram;
    *DISK_START.get() = DISK + image_len.next_multiple_of(PAGE);
    *DISK_END.get() = *DISK_START.get();
    unsafe { HEAP.0.get().init(phys(HEAP_START), HEAP_GROWTH) };
    // Room for every frame, reserved now, on the heap where the VMM's
    // small_pages expects it (FRAME_LIST_BYTES a frame): growing by
    // doubling later would hold two buffers at once, more than the reserve
    // when a killed process frees GBs. The host backs only the pages that
    // fill.
    FREE.get().free.reserve_exact((ram / PAGE) as usize);
    REFS.get().reserve_exact((ram / PAGE) as usize);
}

pub fn ram() -> u64 {
    *RAM.get()
}

/// RAM kept for the kernel (page tables, its heap): programs may not have
/// it, so running out of memory ends a process, not the kernel.
const RESERVE: u64 = 16 << 20;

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

/// A zeroed frame on the disk, for a file's page; None if the disk is
/// full, or RAM down to the reserve (each frame's count and a file's map of
/// its pages are on the kernel heap).
pub fn alloc_disk() -> Option<u64> {
    if free_bytes() < RESERVE {
        return None;
    }
    let frame = match DISK_FREE.get().pop() {
        Some(frame) => frame,
        None => {
            let refs = DISK_REFS.get();
            let next = *DISK_START.get() + refs.len() as u64 * PAGE;
            let end = DISK_END.get();
            if next == *end {
                // Each GiB the VMM maps costs the host, used or not.
                if *end == DISK + DISK_SIZE {
                    return None;
                }
                *end = (*end + (*end - DISK).max(DISK_GROWTH)).min(DISK + DISK_SIZE);
                let _ = crate::host::call(worldline_abi::GROW, 0, &[&(*end - DISK).to_le_bytes()]);
            }
            refs.push(0);
            next
        }
    };
    *refs(frame).unwrap() = 1;
    Some(frame)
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
    *NEXT.get() - top + FREE.get().free.len() as u64 * PAGE
}

/// A zeroed frame, for the kernel (programs' pages: `alloc_user`).
/// Running out of the reserve too panics.
pub fn alloc() -> u64 {
    let frame = match FREE.get().pop() {
        Some(frame) => frame,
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
            let pool = if frame < DISK { FREE.get() } else { DISK_FREE.get() };
            pool.free.push(frame);
        }
    }
}

/// Free frames kept back from the host (32 MiB), the last freed, which are
/// reused first: a typical next step runs in them, without the host
/// faulting pages in again (giving all back cost a Python step 9%).
const KEEP: usize = 8192;

/// Give the host back the frames freed since the last time: RAM's but
/// `KEEP`, the disk's all.
pub fn give_back() {
    FREE.get().give_back(KEEP);
    DISK_FREE.get().give_back(0);
}
