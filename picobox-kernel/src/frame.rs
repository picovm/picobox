//! Physical memory: the kernel's first GiB, RAM, then the image; frames
//! for programs and files from RAM's two ends:
//!
//! ```text
//! 0 .. RAM_START    the kernel, its boot page tables and its stack, the boot
//!                   block, then each 2 MiB page's frames taken, each
//!                   frame's ref count (a free one's link in its free list),
//!                   the slots of image files' vnodes (`fs::Fs.image_vnodes`),
//!                   then the kernel heap (`heap.rs`), as abi's layout
//! RAM_START ..      files' pages, growing up
//!   .. RAM_START + ram  programs' pages and page tables, growing down
//! META ..           the image's metadata
//! LAYERS ..         its layers: its files' pages, never written
//! ```
//!
//! Files' pages outlive the programs that wrote them, so they are kept
//! apart, and what a step frees leaves whole 2 MiB pages to give back.
//! Frames are counted (fork shares them), each end's freed ones reused
//! first, and each 2 MiB page's taken ones counted where the host reads
//! them, which takes back the pages with none taken (abi's `HUGE_USED`).
//! docs/memory.md says why each is so.

use crate::arch::phys;
use crate::{OneCpu, Unchecked};
use core::ops::Range;
use core::{cell::Cell, mem, slice};
use picobox_abi::*;

pub const PAGE: u64 = picobox_abi::PAGE_SIZE;

/// The start of the page `addr` is in.
pub fn page_start(addr: u64) -> u64 {
    addr & !(PAGE - 1)
}

/// What a frame is for, which says its end of RAM.
#[derive(Clone, Copy, PartialEq)]
pub enum Pool {
    /// A program's pages and its page tables, which go with them: the top.
    Program,
    /// What outlives a program, files' pages: the bottom.
    Lasting,
}

/// The two ends, each frame's list.
const BOTTOM: usize = 0;
const TOP: usize = 1;

/// RAM's frames and their counts, from the boot block (`init`).
struct Frames {
    /// The frames never handed out, by index: from the bottom's next up
    /// to the lowest the top has handed out (those from `unused.end` up
    /// are the top's).
    unused: Range<usize> = 0..0,
    free: FreeLists,
    /// Each 2 MiB page's frames handed out and not freed (abi's
    /// `HUGE_USED`): 0 once all are free, or none was ever taken.
    used: &'static mut [u16],
    /// How many hold each of RAM's frames, less one (`refs`): a file's
    /// frame counts the file (`fs::Pages`) and each mapping; a new one,
    /// zero, as the host gave them. At abi's FRAME_REFS, one for each of
    /// RAM's frames: none grows. A free frame's is its link in its free
    /// list (`FreeLists`). The image's frames have none: never freed,
    /// their counts were only ever written (`hold`).
    refs: &'static mut [u32],
}

// No RAM until boot's: every allocation fails as out of memory.
static FRAMES: Unchecked<Frames> =
    Unchecked::new(Frames { free: FreeLists { .. }, used: &mut [], refs: &mut [], .. });
const _: () = assert!(size_of::<u32>() == FRAME_REF_BYTES as usize);
const _: () = assert!(size_of::<u16>() == HUGE_USED_BYTES as usize);

/// The frames `try_alloc` handed out so far, counted
/// in debug builds only (0 in release), for the host's syscall trace (`picobox-host/src/profile.rs`),
/// whose lines the copyup test counts: a truncate of a file from the
/// image copies only what it keeps (files.md).
pub static FRAMES_TAKEN: OneCpu<Cell<u64>> = OneCpu(Cell::new(0));

/// Freed frames, each end's reused last freed first: a list linked
/// through the frames' counts (`refs`), which a free frame doesn't use,
/// each entry the next frame's index; not through the frames themselves,
/// which give-back zeroes.
struct FreeLists {
    /// Each list's first frame's index, by end, if its length isn't 0.
    head: [u32; 2] = [0; 2],
    /// Each list's length, by end.
    len: [usize; 2] = [0; 2],
}

impl Frames {
    /// A frame freed at `end`, zeroed if `zero`: given back or not, it may
    /// hold old data.
    fn pop(&mut self, end: usize, zero: bool) -> Option<u64> {
        let len = self.free.len[end].checked_sub(1)?;
        self.free.len[end] = len;
        let index = self.free.head[end];
        // The link out, and the ref count back to 0 (one holder) for its taker.
        self.free.head[end] = mem::take(&mut self.refs[index as usize]);
        let frame = RAM_START + index as u64 * PAGE;
        if zero {
            bytes(frame).fill(0);
        }
        Some(frame)
    }

    /// `frame` freed: to the list of the end it came from, the top's
    /// from the lowest frame the top handed out up.
    fn push(&mut self, frame: u64) {
        let index = ref_index(frame);
        let end = (index >= self.unused.end) as usize;
        self.refs[index] = self.free.head[end];
        self.free.head[end] = index as u32;
        self.free.len[end] += 1;
        *self.used(frame) -= 1;
    }

    /// The count of frames handed out of the 2 MiB page `frame` is in.
    /// Unchecked, as it is on the paths that take and free every frame
    /// (fork, exit): a frame taken or freed is RAM's (the image's are
    /// never freed: `release`), whose pages `used` covers.
    fn used(&mut self, frame: u64) -> &mut u16 {
        let page = ((frame - RAM_START) / HUGE_PAGE_SIZE) as usize;
        debug_assert!(page < self.used.len(), "{frame:#x} past RAM");
        // SAFETY: a frame taken or freed is RAM's (above), and `used` has
        // a u16 for each of RAM's 2 MiB pages (RAM is a whole number of
        // them: the host's).
        unsafe { self.used.get_unchecked_mut(page) }
    }
}

/// RAM of `ram` bytes (within abi's limits, which the host checks), and
/// its tables, zeroed as the host left them.
pub fn init(ram: u64) {
    let pages = (ram / HUGE_PAGE_SIZE) as usize;
    let frames = (ram / PAGE) as usize;
    // At fixed places with room for the limits; the host backs only the
    // pages that fill.
    // SAFETY: each table within its room in abi's layout, the kernel's
    // alone below RAM; the rooms are disjoint, aligned, each made once, at
    // boot; zeros (as the host gave them) are values.
    let used = unsafe { slice::from_raw_parts_mut(phys(HUGE_USED.0).cast(), pages) };
    // SAFETY: as above.
    let refs = unsafe { slice::from_raw_parts_mut(phys(FRAME_REFS.0).cast(), frames) };
    *FRAMES.get() = Frames { unused: 0..frames, free: FreeLists { .. }, used, refs };
}

/// RAM's size.
pub fn ram() -> u64 {
    FRAMES.get().refs.len() as u64 * PAGE
}

/// Whether `frame` is the image's, which is never written (I1:
/// `docs/files.md`).
pub fn in_image(frame: u64) -> bool {
    frame >= LAYERS
}

/// Page `index` of a file still the image's, whose pages start at `first`.
pub fn image_page(first: u32, index: u64) -> u64 {
    LAYERS + (first as u64 + index) * PAGE
}

/// A frame's bytes, for its owner (the entry or table that holds it, the
/// scratch page) to use while it holds the frame.
pub fn bytes(frame: u64) -> &'static mut [u8] {
    // SAFETY: a frame is a page of RAM in the direct map; its owner
    // doesn't keep two of these at once.
    unsafe { slice::from_raw_parts_mut(phys(frame), PAGE as usize) }
}

/// RAM a file or program can have: never handed out, and freed.
pub fn free_bytes() -> u64 {
    let Frames { unused, free, .. } = FRAMES.get();
    let listed = free.len[BOTTOM] + free.len[TOP];
    (unused.len() + listed) as u64 * PAGE
}

/// A frame for `pool`, zeroed if `zero`; a caller that writes it whole
/// (copy-on-write's copy) passes false, so one reused isn't zeroed first.
pub fn alloc(pool: Pool, zero: bool) -> u64 {
    try_alloc(pool, zero).unwrap_or_else(|| out_of_memory())
}

/// A frame from `pool`'s end, zeroed if `zero`: one freed there, else one
/// never handed out, else (the ends met) one freed at the other end; none
/// once RAM is all used.
pub fn try_alloc(pool: Pool, zero: bool) -> Option<u64> {
    if cfg!(debug_assertions) {
        FRAMES_TAKEN.update(|n| n + 1);
    }
    let end = if pool == Pool::Program { TOP } else { BOTTOM };
    // Its ref count is 0 (one holder) either way: never written, or its
    // link set back as it is taken.
    let frame = FRAMES.get().pop(end, zero).or_else(|| fresh(end, zero))?;
    *FRAMES.get().used(frame) += 1;
    Some(frame)
}

/// None freed at `end`: one never handed out, so still zero, as the host
/// gave it, from `end`, else (the ends met) one freed at the other end.
/// Apart from `try_alloc`, so that the common case stays small where it is
/// inlined.
#[inline(never)]
fn fresh(end: usize, zero: bool) -> Option<u64> {
    let frames = FRAMES.get();
    let index = if end == TOP { frames.unused.next_back() } else { frames.unused.next() };
    let Some(index) = index else { return frames.pop(1 - end, zero) };
    Some(RAM_START + index as u64 * PAGE)
}

/// One more mapping of `frame`. The image's frames are never freed, so
/// they need no count: the image holds each for good.
pub fn hold(frame: u64) {
    if !in_image(frame) {
        *refs(frame) += 1;
    }
}

/// Whether a write must copy `frame` first (a shared mapping's never is):
/// an image frame always, the image holding it.
pub fn has_other_holders(frame: u64) -> bool {
    in_image(frame) || *refs(frame) > 0
}

/// One holder of `frame` fewer; the last frees it (never the image's).
pub fn release(frame: u64) {
    if in_image(frame) {
        return;
    }
    let count = refs(frame);
    // Subtract in place, then branch on the wrap (the free list's link
    // takes the count's place, set back to 0 as it is taken): testing for
    // 0 first, or `overflowing_sub`, compiles to a load, test, branch, and
    // store where this is one subtract and branch (fork +0.56% guest
    // instructions).
    *count = count.wrapping_sub(1);
    if *count == u32::MAX {
        FRAMES.get().push(frame);
    }
}

/// RAM's `frame`'s reference count, less one: by its place past RAM's
/// start (abi's FRAME_REFS).
fn refs(frame: u64) -> &'static mut u32 {
    &mut FRAMES.get().refs[ref_index(frame)]
}

/// `frame`'s place in `refs`.
fn ref_index(frame: u64) -> usize {
    ((frame - RAM_START) / PAGE) as usize
}

/// RAM is all used, by the kernel (page tables made outside a fault:
/// fork's, exec's, mremap's) or in kernel mode (a syscall's copy, which
/// can't be abandoned half done); or the heap's room is (`heap.rs`): the
/// run ends, killed (137, as Docker's OOM killer), not a panic. A
/// process's own page fault, pid 1's too, ends that process instead
/// (`mm::page_frame`). RAM's limit is the VM's: a harness that needs more
/// raises `-m`.
pub fn out_of_memory() -> ! {
    log!("out of memory: the run ends, killed");
    crate::hypercall::exit(128 + linux_raw_sys::general::SIGKILL as u64)
}
