//! Physical memory: the kernel's first GiB, RAM, then the image; frames
//! for programs and files from RAM's two ends:
//!
//! ```text
//! 0 .. RAM_START    the kernel, its boot page tables and its stack, the boot
//!                   block, then each 2 MiB page's frames allocated, its
//!                   freed frames' list, each frame's ref count (a freed
//!                   one's link in its page's list),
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
//! A frame is untouched (never allocated, so still zero), allocated, or
//! freed. Each frame has a reference count, since fork shares frames. Each
//! end reuses its freed frames before it takes an untouched one, and prefers
//! a 2 MiB page that still has frames allocated over one that has none.
//! Each 2 MiB page's count of allocated frames is kept where the host reads
//! it (abi's `HUGE_PAGES`), so the host can take back the pages with none.
//! docs/memory.md says why each is so.

use crate::Unchecked;
use crate::arch::phys;
use core::ops::Range;
use core::{mem, slice};
use picobox_abi::*;

/// The start of the page `addr` is in.
pub fn page_start(addr: u64) -> u64 {
    addr & !(PAGE_SIZE - 1)
}

/// What a frame is for, which says its end of RAM; its value is the
/// index of that end's list of 2 MiB pages (`Frames.lists`).
#[derive(Clone, Copy, PartialEq)]
pub enum Lifetime {
    /// What outlives a program, files' pages: the bottom.
    Lasting = 0,
    /// A program's pages and its page tables, which go with them: the top.
    Program = 1,
}

/// The link that names the bottom end's own list record (`Frames.lists`);
/// the next value names the top's. It is past every page's index.
const LIST: u16 = u16::MAX - 1;
// A page's index, and a frame's place in its page plus one, fit in a u16
// below the values that name the lists (`HugePage`).
const _: () = assert!(RAM_MAX / HUGE_PAGE_SIZE < LIST as u64);

/// RAM's frames and their counts, from the boot block (`init`).
struct Frames {
    /// The untouched frames, by index: from the bottom end's next frame up
    /// to the lowest frame the top end has allocated (the frames from
    /// `untouched.end` up belong to the top).
    untouched: Range<usize> = 0..0,
    /// For each end, the head record of a circular list of the 2 MiB pages
    /// that have a freed frame. Links name these heads as `LIST + end`
    /// (`linked`), so a page can leave the list by updating its neighbours
    /// alone; an empty list's head points at itself.
    ///
    /// Pages that still have frames allocated come first and are reused
    /// first; pages with none allocated come after them, since the host may
    /// have taken those back. So a frame comes from a page that is already
    /// backed while there is one. (Where the two ends meet, a page among the
    /// ones with none may have had a frame taken by `fresh`; only the choice
    /// is off then.)
    ///
    /// The heads live here, not in abi's `HUGE_PAGES`: placed after RAM's
    /// pages there, they would need a host page of their own (an idle shell
    /// would grow from 176 to 180 KiB).
    lists: [HugePage; 2] = [
        HugePage { allocated: 0, head: 0, prev: LIST, next: LIST },
        HugePage { allocated: 0, head: 0, prev: LIST + 1, next: LIST + 1 },
    ],
    /// Each 2 MiB page's record (abi's `HUGE_PAGES`): how many of its frames
    /// are allocated (`allocated`: 0 once all are freed, or while all are
    /// untouched), its first freed frame (freed frames are reused last
    /// freed first), and its place on its end's list of pages.
    huge_pages: &'static mut [HugePage],
    /// For each of RAM's frames, how many hold it, less one (`refs`). A
    /// file's frame counts the file (`fs::Pages`) and each mapping; a new
    /// frame's count is zero, as the host gave it. The counts are at abi's
    /// `FRAMES`, one for each of RAM's frames, so none grows. A freed
    /// frame's count is its link in its page's free list instead: the next
    /// freed frame's place in the page, plus one. The link is kept in the
    /// counts, which a freed frame doesn't use, rather than in the frames,
    /// which give-back zeroes. The image's frames have no count: they are
    /// never freed, so their counts would only ever be written (`hold`).
    frames: &'static mut [u32],
}

/// RAM's frames and their counts. There are none until boot sets them up,
/// so until then every allocation fails as out of memory.
static RAM: Unchecked<Frames> = Unchecked::new(Frames { huge_pages: &mut [], frames: &mut [], .. });
const _: () = assert!(size_of::<u32>() == FRAME_BYTES as usize);

impl Frames {
    /// A frame freed at `end`, taken from the first page on its list, and
    /// zeroed if `zero`, because whether or not it was given back, it may
    /// hold old data.
    fn pop(&mut self, end: Lifetime, zero: bool) -> Option<u64> {
        let page = self.lists[end as usize].next;
        if page >= LIST {
            return None;
        }
        let page = page as usize;
        let place = self.record(page).head as usize - 1;
        let index = page * HUGE_PAGE_FRAMES + place;
        // The link out, and the ref count back to 0 (one holder) for its taker.
        let next = mem::take(&mut self.frames[index]) as u16;
        self.record(page).head = next;
        // The page stays first: if it had no frames allocated, no page after
        // it has any either (except where the ends met: see `lists`).
        if next == 0 {
            self.unlink(page);
        }
        let frame = RAM_START + index as u64 * PAGE_SIZE;
        if zero {
            bytes(frame).fill(0);
        }
        Some(frame)
    }

    /// Free `frame`: put it on its page's list, and move the page to its
    /// place on its end's list as its class changes (`relist`).
    fn push(&mut self, frame: u64) {
        let index = ref_index(frame);
        let page = index / HUGE_PAGE_FRAMES;
        let record = self.record(page);
        let first = mem::replace(&mut record.head, (index % HUGE_PAGE_FRAMES) as u16 + 1);
        record.allocated -= 1;
        let all_free = record.allocated == 0;
        self.frames[index] = first as u32;
        if all_free || first == 0 {
            self.relist(index, first != 0);
        }
    }

    /// Put the page of the frame at `index`, just freed, onto its end's
    /// list (the top's list holds pages from the lowest frame the top
    /// allocated up), first taking it off its place if it was `listed`. It
    /// goes first if it has frames allocated, else last. A page partly
    /// `untouched` joins a list only once one of its frames is freed. This
    /// is kept apart from `push`, which rarely reaches a page's move (fork:
    /// 9 of 35,000), so that `push` stays small where it is inlined (with
    /// the moves in, `release` and `pop` were calls: fork +2.8% guest
    /// instructions).
    #[inline(never)]
    fn relist(&mut self, index: usize, listed: bool) {
        let page = index / HUGE_PAGE_FRAMES;
        if listed {
            self.unlink(page);
        }
        // Frames from the lowest the top allocated up are the top's.
        let end = if index >= self.untouched.end { Lifetime::Program } else { Lifetime::Lasting };
        let list = LIST + end as u16;
        let after =
            if self.huge_pages[page].allocated == 0 { self.lists[end as usize].prev } else { list };
        let next = self.linked(after).next;
        self.huge_pages[page].prev = after;
        self.huge_pages[page].next = next;
        self.linked(next).prev = page as u16;
        self.linked(after).next = page as u16;
    }

    /// `page` off its list.
    fn unlink(&mut self, page: usize) {
        let HugePage { prev, next, .. } = self.huge_pages[page];
        self.linked(prev).next = next;
        self.linked(next).prev = prev;
    }

    /// The record a link names: a page's record, or, for links from `LIST`
    /// up, an end's own list record.
    fn linked(&mut self, link: u16) -> &mut HugePage {
        match link.checked_sub(LIST) {
            Some(end) => &mut self.lists[end as usize],
            None => &mut self.huge_pages[link as usize],
        }
    }

    /// The record of the 2 MiB page `page`: the page of a frame being
    /// allocated or freed, or a page on a list. The index is unchecked
    /// because this is on the paths that allocate and free every frame (a
    /// checked index cost fork 0.63% and startup 0.33% more guest
    /// instructions). A frame allocated or freed is RAM's (the image's are
    /// never freed: `release`), and `huge_pages` covers RAM's pages.
    fn record(&mut self, page: usize) -> &mut HugePage {
        debug_assert!(page < self.huge_pages.len(), "page {page} past RAM");
        // SAFETY: a frame allocated or freed is RAM's (above), as is a page on a
        // list (only a freed frame's page joins one), and `huge_pages` has a
        // record for each of RAM's 2 MiB pages (`init` counts only their
        // frames).
        unsafe { self.huge_pages.get_unchecked_mut(page) }
    }
}

/// RAM of `ram` bytes (within abi's limits, which the host checks), and
/// its tables, zeroed as the host left them.
pub fn init(ram: u64) {
    let page_count = (ram / HUGE_PAGE_SIZE) as usize;
    // Whole 2 MiB pages, as the host gives them, each with its record.
    let frame_count = page_count * HUGE_PAGE_FRAMES;
    // The tables are at fixed places with room for the limits; the host
    // backs only the pages that get filled.
    // SAFETY: each table within its room in abi's layout, the kernel's
    // alone below RAM; the rooms are disjoint, aligned, each made once, at
    // boot; zeros (as the host gave them) are values.
    let huge_pages = unsafe { slice::from_raw_parts_mut(phys(HUGE_PAGES.0).cast(), page_count) };
    // SAFETY: as above.
    let frames = unsafe { slice::from_raw_parts_mut(phys(FRAMES.0).cast(), frame_count) };
    *RAM.get() = Frames { untouched: 0..frame_count, huge_pages, frames, .. };
}

/// RAM's size.
pub fn ram() -> u64 {
    RAM.get().frames.len() as u64 * PAGE_SIZE
}

/// Whether `frame` is the image's, which is never written (I1:
/// `docs/files.md`).
pub fn is_in_image(frame: u64) -> bool {
    frame >= LAYERS
}

/// Page `index` of a file still the image's, whose pages start at `first`.
pub fn image_page(first: u32, index: u64) -> u64 {
    LAYERS + (first as u64 + index) * PAGE_SIZE
}

/// A frame's bytes, for its owner (the entry or table that holds it, the
/// scratch page) to use while it holds the frame.
pub fn bytes(frame: u64) -> &'static mut [u8] {
    // SAFETY: a frame is a page of RAM in the direct map; its owner
    // doesn't keep two of these at once.
    unsafe { slice::from_raw_parts_mut(phys(frame), PAGE_SIZE as usize) }
}

/// The RAM a file or program can still have: untouched frames and freed
/// ones. It is summed from the pages' records rather than counted as
/// frames come and go, because only meminfo and sysinfo ask for it, never
/// the paths that allocate a frame or write a file.
pub fn free_bytes() -> u64 {
    let Frames { huge_pages, frames, .. } = RAM.get();
    let allocated: usize = huge_pages.iter().map(|page| page.allocated as usize).sum();
    (frames.len() - allocated) as u64 * PAGE_SIZE
}

/// A frame for `lifetime`, zeroed if `zero`; a caller that writes it whole
/// (copy-on-write's copy) passes false, so one reused isn't zeroed first.
pub fn alloc(lifetime: Lifetime, zero: bool) -> u64 {
    try_alloc(lifetime, zero).unwrap_or_else(|| out_of_memory())
}

/// A frame from `lifetime`'s end, zeroed if `zero`: one freed there, else an
/// untouched one, else (the ends met) one freed at the other end; none
/// once RAM is all used.
pub fn try_alloc(lifetime: Lifetime, zero: bool) -> Option<u64> {
    // Its ref count is 0 (one holder) either way: an untouched frame's was
    // never written, and a freed frame's link is set back to 0 as it is
    // allocated.
    let frame = RAM.get().pop(lifetime, zero).or_else(|| fresh(lifetime, zero))?;
    RAM.get().record(ref_index(frame) / HUGE_PAGE_FRAMES).allocated += 1;
    Some(frame)
}

/// For when no frame is freed at `lifetime`'s end: an untouched frame from it,
/// still zero as the host gave it, or else (once the ends have met) one
/// freed at the other end. This is kept apart from `try_alloc` so that the
/// common case stays small where it is inlined.
#[inline(never)]
fn fresh(lifetime: Lifetime, zero: bool) -> Option<u64> {
    let frames = RAM.get();
    let (index, other_end) = match lifetime {
        Lifetime::Program => (frames.untouched.next_back(), Lifetime::Lasting),
        Lifetime::Lasting => (frames.untouched.next(), Lifetime::Program),
    };
    let Some(index) = index else { return frames.pop(other_end, zero) };
    Some(RAM_START + index as u64 * PAGE_SIZE)
}

/// One more mapping of `frame`. The image's frames are never freed, so
/// they need no count: the image holds each for good.
pub fn hold(frame: u64) {
    if !is_in_image(frame) {
        *refs(frame) += 1;
    }
}

/// Whether a write must copy `frame` first (a shared mapping's frame is
/// never copied). An image frame always must, because the image holds it.
pub fn has_other_holders(frame: u64) -> bool {
    is_in_image(frame) || *refs(frame) > 0
}

/// Drop one holder of `frame`; the last holder frees it (never an image
/// frame). It is inlined where it is called, which unmaps a page at a time:
/// as a call, it made fork +0.10% guest instructions (and with `try_alloc`
/// out of line too, fork +2.04%).
#[inline(always)]
pub fn release(frame: u64) {
    if is_in_image(frame) {
        return;
    }
    let count = refs(frame);
    // Subtract in place, then branch on the wrap. (Once the frame is freed,
    // the count's place holds its link in its page's free list, set back to
    // 0 as it is allocated.) Testing for 0 first, or `overflowing_sub`,
    // compiles to a load, test, branch, and store, where this is one
    // subtract and branch (fork +0.56% guest instructions).
    *count = count.wrapping_sub(1);
    if *count == u32::MAX {
        RAM.get().push(frame);
    }
}

/// The reference count, less one, of `frame` in RAM, found by the frame's
/// place past RAM's start (abi's `FRAMES`).
fn refs(frame: u64) -> &'static mut u32 {
    &mut RAM.get().frames[ref_index(frame)]
}

/// `frame`'s place in `Frames.frames`.
fn ref_index(frame: u64) -> usize {
    ((frame - RAM_START) / PAGE_SIZE) as usize
}

/// RAM is all used, either by the kernel (page tables made outside a
/// fault: fork's, exec's, mremap's) or in kernel mode (a syscall's copy,
/// which can't be abandoned half done); or the heap's room is all used
/// (`heap.rs`).
/// The run ends, killed (137, as by Docker's OOM killer) rather than with
/// a panic. A process's own page fault, pid 1's too, ends that process
/// instead (`mm::page_frame`). RAM's limit is the VM's, so a harness that
/// needs more raises `-m`.
pub fn out_of_memory() -> ! {
    log!("out of memory: the run ends, killed");
    crate::hypercall::exit(128 + linux_raw_sys::general::SIGKILL as u64)
}
