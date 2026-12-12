//! Physical memory: the kernel's first GiB, RAM, then the image; frames
//! for the kernel heap, programs, and files from RAM's two ends:
//!
//! ```text
//! 0 .. RAM_START    the kernel, its boot page tables and its stack, the boot
//!                   block, then each 2 MiB page's free frames, each
//!                   frame's count, the free lists, the image's inodes
//!                   (`fs::Fs.inodes`), each at abi's fixed base
//! RAM_START ..      files' pages and the kernel's page tables, and the
//!                   heap's frames in runs of their own, growing up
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
//! them, which takes back the pages all free (abi's `FREE_COUNTS`).
//! docs/memory.md says why each is so.

use crate::paging::phys;
use crate::{Global, OneCpu};
use core::ops::Range;
use core::{cell::Cell, slice};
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
    Programs,
    /// What outlives a program: files' pages and the kernel's page tables
    /// (the heap's large blocks', a few: taken from the kernel's runs, fork
    /// took 0.5% more guest instructions): the bottom. The heap's frames
    /// come from the bottom too, but in runs of their own (`kernel`).
    Kept,
}

/// The kernel's first run, at RAM's start: an idle shell's few frames,
/// beside files' first, in the 2 MiB page the host backs by 4 KiB pages.
const FIRST_KERNEL_RUN: u64 = 64 * PAGE;

/// The two ends, each frame's list.
const BOTTOM: usize = 0;
const TOP: usize = 1;

/// RAM's frames and their counts, from the boot block (`init`).
struct Frames {
    /// The frames never handed out: from the bottom's next up to the
    /// lowest the top has handed out (those past it are the top's).
    unused: Range<u64> = 0..0,
    /// The kernel's run's frames not yet taken (`kernel`).
    kernel: Range<u64> = 0..0,
    ram: u64 = 0,
    free: FreeLists,
    /// How many hold each frame, less one, RAM's and then the image's
    /// (`extra_refs`): a file's frame counts the file (`fs::Pages`) and
    /// each mapping. Less one, so that an image page, held by its file (or
    /// the image, once its file is copied: never freed) until a mapping
    /// shares it, needs no count written: the host gave them all zero. At
    /// abi's SHARE_COUNTS, not on the heap, which counts the frames it
    /// takes.
    extra_refs: &'static mut [u32],
}

// No RAM until boot's: every allocation fails as out of memory.
static FRAMES: Global<Frames> = Global::new(Frames {
    free: FreeLists { slots: &mut [], counts: &mut [], .. },
    extra_refs: &mut [],
    ..
});
const _: () = assert!(size_of::<u32>() == SHARE_COUNT_BYTES as usize);
const _: () = assert!(size_of::<u64>() == FREE_SLOT_BYTES as usize);
const _: () = assert!(size_of::<u16>() == FREE_COUNT_BYTES as usize);

/// The frames `take` handed out so far (not the kernel's runs'), counted
/// in debug builds only (0 in release), for the host's syscall trace (`picobox-host/src/profile.rs`),
/// whose lines the copyup test counts: a truncate of a file from the
/// image copies only what it keeps (files.md).
pub static FRAMES_TAKEN: OneCpu<Cell<u64>> = OneCpu(Cell::new(0));

/// Freed frames, each end's reused last freed first: two stacks in one
/// buffer with a slot for every frame of RAM, the bottom's from its start,
/// the top's from its end, so neither ever runs out of room.
struct FreeLists {
    /// Each a frame's address: a frame number would cost a shift at each
    /// push and pop.
    slots: &'static mut [u64],
    /// Each 2 MiB page of RAM's frames on the lists (abi's `FREE_COUNTS`).
    counts: &'static mut [u16],
    /// Each list's length, by end.
    len: [usize; 2] = [0; 2],
}

impl FreeLists {
    /// The slot of `end`'s list `i` from its bottom.
    fn slot(&mut self, end: usize, i: usize) -> &mut u64 {
        let at = if end == BOTTOM { i } else { self.slots.len() - 1 - i };
        &mut self.slots[at]
    }

    /// A frame freed at `end`, zeroed if `zero`: given back or not, it may
    /// hold old data.
    fn pop(&mut self, end: usize, zero: bool) -> Option<u64> {
        let len = self.len[end].checked_sub(1)?;
        self.len[end] = len;
        let frame = *self.slot(end, len);
        *self.count(frame) -= 1;
        if zero {
            bytes(frame).fill(0);
        }
        Some(frame)
    }

    /// `frame` freed: to the list of the end it came from, the top's
    /// from `top` up.
    fn push(&mut self, frame: u64, top: u64) {
        let end = (frame >= top) as usize;
        let len = self.len[end];
        *self.slot(end, len) = frame;
        self.len[end] = len + 1;
        *self.count(frame) += 1;
    }

    /// The free count of the 2 MiB page `frame` is in. Unchecked, as it
    /// is on the paths that take and free every frame (fork, exit): a
    /// frame on the lists is RAM's (the image's are never freed: `put`),
    /// whose pages `counts` covers.
    fn count(&mut self, frame: u64) -> &mut u16 {
        let page = ((frame - RAM_START) / HUGE_PAGE_SIZE) as usize;
        debug_assert!(page < self.counts.len(), "{frame:#x} past RAM");
        // SAFETY: a frame on the lists is RAM's (above), and `counts` has
        // a u16 for each of RAM's 2 MiB pages (RAM is a whole number of
        // them: the host's).
        unsafe { self.counts.get_unchecked_mut(page) }
    }
}

/// RAM of `ram` bytes (within abi's limits, which the host checks), and
/// its tables, zeroed as the host left them.
pub fn init(ram: u64) {
    let frames = (ram / PAGE) as usize;
    let pages = (ram / HUGE_PAGE_SIZE) as usize;
    let all_counted = ((SHARE_COUNTS.1 - SHARE_COUNTS.0) / SHARE_COUNT_BYTES) as usize;
    // Off the heap, which takes freed frames; the host backs only the
    // pages that fill.
    // SAFETY: each table within its room in abi's layout, the kernel's
    // alone below RAM; the rooms are disjoint, aligned, each made once, at
    // boot; zeros (as the host gave them) are values.
    let counts = unsafe { slice::from_raw_parts_mut(phys(FREE_COUNTS.0).cast(), pages) };
    // SAFETY: as above.
    let extra_refs = unsafe { slice::from_raw_parts_mut(phys(SHARE_COUNTS.0).cast(), all_counted) };
    // SAFETY: as above.
    let slots = unsafe { slice::from_raw_parts_mut(phys(FREE_SLOTS.0).cast(), frames) };
    let free = FreeLists { slots, counts, .. };
    let kernel = RAM_START..RAM_START + FIRST_KERNEL_RUN;
    let unused = kernel.end..RAM_START + ram;
    *FRAMES.get() = Frames { unused, kernel, ram, free, extra_refs };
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

/// Page `index` in the image of a lower file whose pages start at `first`.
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
/// kernel's run's, which only the kernel takes).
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
    let end = if pool == Pool::Programs { TOP } else { BOTTOM };
    // Its count is 0 (one holder) either way: never written, or set back
    // when freed.
    FRAMES.get().free.pop(end, zero).or_else(|| fresh(end, zero))
}

/// None freed at `end`: apart from `take`, so that the common case stays
/// small where it is inlined.
#[inline(never)]
fn fresh(end: usize, zero: bool) -> Option<u64> {
    let other = || FRAMES.get().free.pop(1 - end, zero);
    unused(end).or_else(other)
}

/// A frame for the kernel's own, never freed (the heap's, and the scratch
/// frame an absorbed fault maps), apart from files', so that files removed
/// leave their 2 MiB pages whole. From the kernel's run, never
/// handed out, so zero, from its end down; a new run once it is used up:
/// the rest of the 2 MiB page `unused` starts in and the whole page after
/// it (files take theirs past them), so that the page files share is the
/// run's last taken. Once the ends meet, a frame as files take one,
/// zeroed; the VM's run ends once RAM is all used.
pub fn kernel() -> u64 {
    let Frames { unused, kernel, .. } = FRAMES.get();
    if kernel.is_empty() {
        let page_end = unused.start.next_multiple_of(HUGE_PAGE_SIZE);
        let end = (page_end + HUGE_PAGE_SIZE).min(unused.end);
        *kernel = unused.start..end;
        unused.start = end;
    }
    if kernel.is_empty() {
        return alloc(Pool::Kept, true);
    }
    kernel.end -= PAGE;
    kernel.end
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
        let Frames { free, unused, .. } = FRAMES.get();
        free.push(frame, unused.end);
    }
}

/// `frame`'s share count, RAM's or a layer's: by its place past RAM's
/// start (abi's SHARE_COUNTS), no compare on the paths that take and free
/// every frame (a compare cost fork 4% in guest instructions).
fn extra_refs(frame: u64) -> &'static mut u32 {
    let index = (frame - RAM_START) / PAGE;
    &mut FRAMES.get().extra_refs[index as usize]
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
