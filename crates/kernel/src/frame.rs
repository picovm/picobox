//! Physical memory. RAM:
//!
//! ```text
//! 0 .. HEAP_START   boot page tables, the kernel and its stack, the boot block
//! HEAP_START        the kernel heap, HEAP_SIZE bytes
//! FRAMES ..         page frames for programs and page tables
//! ```
//!
//! The host backs RAM with 2 MiB pages and zeroes each on first touch, so
//! frames are handed out from the bottom up, and freed ones again first
//! (LIFO): a run touches few host pages, and addresses are the same every
//! run. Frames are counted: fork shares them until one side writes. The
//! image's pages (above RAM) are mapped in place, never counted or freed.

use crate::{Global, phys};
use alloc::vec;
use alloc::vec::Vec;

pub const PAGE: u64 = 4096;
pub const HEAP_START: u64 = 2 << 20;
pub const HEAP_SIZE: u64 = 256 << 20;
const FRAMES: u64 = HEAP_START + HEAP_SIZE;
const RAM_PAGES: usize = (worldline_abi::RAM_SIZE / PAGE) as usize;

/// Frames from here up have never been handed out.
static NEXT: Global<u64> = Global::new(FRAMES);
static FREE: Global<Vec<u64>> = Global::new(Vec::new());
/// How many mappings share each frame of RAM.
static REFS: Global<Vec<u16>> = Global::new(Vec::new());

pub fn init() {
    *REFS.get() = vec![0; RAM_PAGES];
}

/// A zeroed frame. Running out panics (there is no OOM killer).
pub fn alloc() -> u64 {
    let frame = match FREE.get().pop() {
        Some(frame) => {
            unsafe { phys(frame).write_bytes(0, PAGE as usize) };
            frame
        }
        // Never used, so still zero, as the host gave it.
        None => {
            let next = NEXT.get();
            assert!(*next < worldline_abi::RAM_SIZE, "out of memory");
            *next += PAGE;
            *next - PAGE
        }
    };
    REFS.get()[(frame / PAGE) as usize] = 1;
    frame
}

/// One more mapping of `frame`.
pub fn share(frame: u64) {
    if let Some(refs) = REFS.get().get_mut((frame / PAGE) as usize) {
        *refs += 1;
    }
}

/// Whether a write must copy `frame` first.
pub fn shared(frame: u64) -> bool {
    REFS.get()
        .get((frame / PAGE) as usize)
        .is_none_or(|&r| r > 1)
}

/// One mapping of `frame` fewer; the last frees it.
pub fn release(frame: u64) {
    if let Some(refs) = REFS.get().get_mut((frame / PAGE) as usize) {
        *refs -= 1;
        if *refs == 0 {
            FREE.get().push(frame);
        }
    }
}
