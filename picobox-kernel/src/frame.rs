//! Physical memory: the kernel's first GiB, RAM, then the image; frames
//! for the kernel heap, programs, and files from RAM's two ends:
//!
//! ```text
//! 0 .. RAM_START    the kernel, its boot page tables and its stack, the boot
//!                   block, then each 2 MiB page's free frames, each
//!                   frame's count (a free one's link in its free list),
//!                   the slots of image files' vnodes (`fs::Fs.vnode_of`), each at abi's
//!                   fixed base
//! RAM_START ..      files' pages and the kernel's page tables, and the
//!                   heap's own frames, growing up
//!   .. RAM_START + ram  programs' pages and page tables, growing down
//! META ..           the image's metadata
//! LAYERS ..         its layers: its files' pages, never written
//! ```
//!
//! Files' pages outlive the programs that wrote them, so they are kept
//! apart, and what a step frees leaves whole 2 MiB pages to give back;
//! the heap's frames, never freed, are kept apart from files' for the
//! same reason.
//! Frames are counted (fork shares them), each end's freed ones reused
//! first, and each 2 MiB page's free ones counted where the host reads
//! them, which takes back the pages all free (abi's `HUGE_FREE`).
//! docs/memory.md says why each is so.

use crate::paging::phys;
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
    /// What outlives a program: files' pages and the kernel's page tables
    /// (the heap's large blocks', a few: taken among the heap's own
    /// frames, fork took 0.5% more guest instructions): the bottom. The
    /// heap's frames come from the bottom too, but apart (`kernel`).
    Lasting,
}

/// The heap's first frames, at RAM's start: an idle shell's few,
/// beside files' first, in the 2 MiB page the host backs by 4 KiB pages.
const HEAP_FIRST_FRAMES: u64 = 64 * PAGE;

/// The two ends, each frame's list.
const BOTTOM: usize = 0;
const TOP: usize = 1;

/// RAM's frames and their counts, from the boot block (`init`).
struct Frames {
    /// The frames never handed out: from the bottom's next up to the
    /// lowest the top has handed out (those past it are the top's).
    unused: Range<u64> = 0..0,
    /// The heap's own frames not yet taken (`kernel`).
    heap_frames: Range<u64> = 0..0,
    ram: u64 = 0,
    free: FreeLists,
    /// How many hold each frame, less one, RAM's and then the image's
    /// (`refs`): a file's frame counts the file (`fs::Pages`) and
    /// each mapping. Less one, so that an image page, held by its file (or
    /// the image, once its file is copied: never freed) until a mapping
    /// shares it, needs no count written: the host gave them all zero. At
    /// abi's FRAME_REFS, not on the heap, which counts the frames it
    /// takes. A free frame's is its link in its free list (`FreeLists`).
    refs: &'static mut [u32],
}

// No RAM until boot's: every allocation fails as out of memory.
static FRAMES: Unchecked<Frames> =
    Unchecked::new(Frames { free: FreeLists { counts: &mut [], .. }, refs: &mut [], .. });
const _: () = assert!(size_of::<u32>() == FRAME_REF_BYTES as usize);
const _: () = assert!(size_of::<u16>() == HUGE_FREE_BYTES as usize);

/// The frames `take` handed out so far (not the heap's own), counted
/// in debug builds only (0 in release), for the host's syscall trace (`picobox-host/src/profile.rs`),
/// whose lines the copyup test counts: a truncate of a file from the
/// image copies only what it keeps (files.md).
pub static FRAMES_TAKEN: OneCpu<Cell<u64>> = OneCpu(Cell::new(0));

/// Freed frames, each end's reused last freed first: a list linked
/// through the frames' counts (`refs`), which a free frame doesn't use,
/// each entry the next frame's index; not through the frames themselves,
/// which give-back zeroes.
struct FreeLists {
    /// Each 2 MiB page of RAM's frames on the lists (abi's `HUGE_FREE`).
    counts: &'static mut [u16],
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
        // The link out, and the count back to 0 (one holder) for its taker.
        self.free.head[end] = mem::take(&mut self.refs[index as usize]);
        let frame = RAM_START + index as u64 * PAGE;
        *self.count(frame) -= 1;
        if zero {
            bytes(frame).fill(0);
        }
        Some(frame)
    }

    /// `frame` freed: to the list of the end it came from, the top's
    /// from the lowest frame the top handed out up.
    fn push(&mut self, frame: u64) {
        let end = (frame >= self.unused.end) as usize;
        let index = ref_index(frame);
        self.refs[index] = self.free.head[end];
        self.free.head[end] = index as u32;
        self.free.len[end] += 1;
        *self.count(frame) += 1;
    }

    /// The free count of the 2 MiB page `frame` is in. Unchecked, as it
    /// is on the paths that take and free every frame (fork, exit): a
    /// frame on the lists is RAM's (the image's are never freed: `release`),
    /// whose pages `counts` covers.
    fn count(&mut self, frame: u64) -> &mut u16 {
        let page = ((frame - RAM_START) / HUGE_PAGE_SIZE) as usize;
        debug_assert!(page < self.free.counts.len(), "{frame:#x} past RAM");
        // SAFETY: a frame on the lists is RAM's (above), and `counts` has
        // a u16 for each of RAM's 2 MiB pages (RAM is a whole number of
        // them: the host's).
        unsafe { self.free.counts.get_unchecked_mut(page) }
    }
}

/// RAM of `ram` bytes (within abi's limits, which the host checks), and
/// its tables, zeroed as the host left them.
pub fn init(ram: u64) {
    let pages = (ram / HUGE_PAGE_SIZE) as usize;
    let all_counted = ((FRAME_REFS.1 - FRAME_REFS.0) / FRAME_REF_BYTES) as usize;
    // Off the heap, which takes freed frames; the host backs only the
    // pages that fill.
    // SAFETY: each table within its room in abi's layout, the kernel's
    // alone below RAM; the rooms are disjoint, aligned, each made once, at
    // boot; zeros (as the host gave them) are values.
    let counts = unsafe { slice::from_raw_parts_mut(phys(HUGE_FREE.0).cast(), pages) };
    // SAFETY: as above.
    let refs = unsafe { slice::from_raw_parts_mut(phys(FRAME_REFS.0).cast(), all_counted) };
    let free = FreeLists { counts, .. };
    let heap_frames = RAM_START..RAM_START + HEAP_FIRST_FRAMES;
    let unused = heap_frames.end..RAM_START + ram;
    *FRAMES.get() = Frames { unused, heap_frames, ram, free, refs };
}

/// RAM's size.
pub fn ram() -> u64 {
    FRAMES.get().ram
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
/// heap, the scratch page) to use while it holds the frame.
pub fn bytes(frame: u64) -> &'static mut [u8] {
    // SAFETY: a frame is a page of RAM in the direct map; its owner
    // doesn't keep two of these at once.
    unsafe { slice::from_raw_parts_mut(phys(frame), PAGE as usize) }
}

/// RAM a file or program can have: never handed out, and freed (not the
/// heap's own, which only the kernel takes).
pub fn free_bytes() -> u64 {
    let Frames { unused, free, .. } = FRAMES.get();
    let listed = free.len[BOTTOM] + free.len[TOP];
    unused.end - unused.start + listed as u64 * PAGE
}

/// A frame for `pool`, zeroed if `zero`; a caller that writes it whole
/// (copy-on-write's copy) passes false, so one reused isn't zeroed first.
pub fn alloc(pool: Pool, zero: bool) -> u64 {
    take(pool, zero).unwrap_or_else(|| out_of_memory())
}

/// A frame from `pool`'s end, zeroed if `zero`: one freed there, else one
/// never handed out, else (the ends met) one freed at the other end; none
/// once RAM is all used.
pub fn take(pool: Pool, zero: bool) -> Option<u64> {
    if cfg!(debug_assertions) {
        FRAMES_TAKEN.update(|n| n + 1);
    }
    let end = if pool == Pool::Program { TOP } else { BOTTOM };
    // Its count is 0 (one holder) either way: never written, or its link
    // set back as it is taken.
    FRAMES.get().pop(end, zero).or_else(|| fresh(end, zero))
}

/// None freed at `end`: apart from `take`, so that the common case stays
/// small where it is inlined.
#[inline(never)]
fn fresh(end: usize, zero: bool) -> Option<u64> {
    let other = || FRAMES.get().pop(1 - end, zero);
    unused(end).or_else(other)
}

/// A frame for the kernel's own, never freed: mostly the heap's, and the
/// scratch frame an absorbed fault maps. Apart from files', so that files
/// removed leave their 2 MiB pages whole: from the heap's own frames, never
/// handed out, so zero, from their end down; once they are used up, the
/// next are the rest of the 2 MiB page `unused` starts in and the whole
/// page after it (files take theirs past them), so that the page files
/// share is the last taken. Once the ends meet, a frame as files take one,
/// zeroed; the VM's run ends once RAM is all used.
pub fn kernel() -> u64 {
    let Frames { unused, heap_frames, .. } = FRAMES.get();
    if heap_frames.is_empty() {
        let page_end = unused.start.next_multiple_of(HUGE_PAGE_SIZE);
        let end = (page_end + HUGE_PAGE_SIZE).min(unused.end);
        *heap_frames = unused.start..end;
        unused.start = end;
    }
    if heap_frames.is_empty() {
        return alloc(Pool::Lasting, true);
    }
    heap_frames.end -= PAGE;
    heap_frames.end
}

/// A frame never handed out, so still zero, as the host gave it, from
/// `end`; none once the ends meet.
fn unused(end: usize) -> Option<u64> {
    let unused = &mut FRAMES.get().unused;
    if unused.is_empty() {
        return None;
    }
    if end == TOP {
        unused.end -= PAGE;
        return Some(unused.end);
    }
    unused.start += PAGE;
    Some(unused.start - PAGE)
}

/// One more mapping of `frame`.
pub fn hold(frame: u64) {
    *refs(frame) += 1;
}

/// Whether a write must copy `frame` first (a shared mapping's never is).
pub fn held_elsewhere(frame: u64) -> bool {
    *refs(frame) > 0
}

/// One holder of `frame` fewer; the last frees it.
pub fn release(frame: u64) {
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

/// `frame`'s reference count, less one, RAM's or a layer's: by its place past RAM's
/// start (abi's FRAME_REFS), no compare on the paths that take and free
/// every frame (a compare cost fork 4% in guest instructions).
fn refs(frame: u64) -> &'static mut u32 {
    &mut FRAMES.get().refs[ref_index(frame)]
}

/// `frame`'s place in `refs`.
fn ref_index(frame: u64) -> usize {
    ((frame - RAM_START) / PAGE) as usize
}

/// RAM is all used, by the kernel (its heap, page tables made outside a
/// fault: fork's, exec's, mremap's), in kernel mode (a syscall's copy,
/// which can't be abandoned half done), or by pid 1: the run ends, killed
/// (137, as Docker's OOM killer), not a panic. Another process's own page
/// fault ends that process instead (`mm::page_frame`). The limit is the
/// VM's: a harness that needs more raises `-m`.
pub fn out_of_memory() -> ! {
    log!("out of memory: the run ends, killed");
    crate::hypercall::exit(128 + linux_raw_sys::general::SIGKILL as u64)
}
