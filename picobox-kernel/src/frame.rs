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
//! freed. Frames are counted (fork shares them), each end's freed ones
//! reused before an untouched one, from a 2 MiB page with frames allocated
//! before one with none, and each 2 MiB page's allocated ones counted where
//! the host reads them, which takes back the pages with none allocated
//! (abi's `HUGE_PAGES`).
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

/// The two ends, each with its list of 2 MiB pages (`Frames.lists`).
const BOTTOM: usize = 0;
const TOP: usize = 1;

/// A 2 MiB page's frames.
const PAGE_FRAMES: usize = (HUGE_PAGE_SIZE / PAGE) as usize;
/// What a link names for the bottom's list's own record, the top's next
/// (`Frames.lists`): past every page's index.
const LIST: u16 = u16::MAX - 1;
// A page's index, and a frame's place in its page plus one, fit a u16
// below the lists' (`HugePage`).
const _: () = assert!(RAM_MAX / HUGE_PAGE_SIZE < LIST as u64);

/// RAM's frames and their counts, from the boot block (`init`).
struct Frames {
    /// The untouched frames, by index: from the bottom's next up to the
    /// lowest the top has allocated (those from `untouched.end` up are the
    /// top's).
    untouched: Range<usize> = 0..0,
    /// Each end's list of the pages with a freed frame listed: its own
    /// record, by end, which the links name by `LIST` (`linked`), so the
    /// list is circular and a page leaves it by its neighbours alone;
    /// empty, before and after itself, until a page joins. Here, not in
    /// abi's `HUGE_PAGES`: past RAM's pages' there, it would back a host
    /// page of its own (an idle shell 176 to 180 KiB). The pages with
    /// frames allocated first, reused first, and those with none allocated after
    /// them, which the host may have taken back, so that a frame comes
    /// from a page already backed while there is one. (Where the ends
    /// meet, a page among those with none can have a frame `fresh` took:
    /// only the choice is off.)
    lists: [HugePage; 2] = [
        HugePage { allocated: 0, head: 0, prev: LIST, next: LIST },
        HugePage { allocated: 0, head: 0, prev: LIST + 1, next: LIST + 1 },
    ],
    /// Each 2 MiB page's record (abi's `HUGE_PAGES`): its frames allocated
    /// (`allocated`: 0 once all are freed, or while all are untouched), its
    /// first freed frame (they are reused last freed first),
    /// and its place on its end's list of pages.
    pages: &'static mut [HugePage],
    /// How many hold each of RAM's frames, less one (`refs`): a file's
    /// frame counts the file (`fs::Pages`) and each mapping; a new one,
    /// zero, as the host gave them. At abi's `FRAMES`, one for each of
    /// RAM's frames: none grows. A freed frame's is its link in its page's
    /// free list, the next freed frame's place in the page plus one: through
    /// the counts, which a freed frame doesn't use, not the frames, which
    /// give-back zeroes. The image's frames have none: never freed,
    /// their counts were only ever written (`hold`).
    frames: &'static mut [u32],
}

/// RAM's frames and their counts; none until boot's, so every allocation
/// fails as out of memory.
static RAM: Unchecked<Frames> = Unchecked::new(Frames { pages: &mut [], frames: &mut [], .. });
const _: () = assert!(size_of::<u32>() == FRAME_BYTES as usize);

/// The frames `try_alloc` allocated so far, counted
/// in debug builds only (0 in release), for the host's syscall trace (`picobox-host/src/profile.rs`),
/// whose lines the copyup test counts: a truncate of a file from the
/// image copies only what it keeps (files.md).
pub static FRAMES_ALLOCATED: OneCpu<Cell<u64>> = OneCpu(Cell::new(0));

impl Frames {
    /// A frame freed at `end`, from its list's first page; zeroed if
    /// `zero`: given back or not, it may hold old data.
    fn pop(&mut self, end: usize, zero: bool) -> Option<u64> {
        let page = self.lists[end].next;
        if page >= LIST {
            return None;
        }
        let page = page as usize;
        let place = self.record(page).head as usize - 1;
        let index = page * PAGE_FRAMES + place;
        // The link out, and the ref count back to 0 (one holder) for its taker.
        let next = mem::take(&mut self.frames[index]) as u16;
        self.record(page).head = next;
        // The page stays first: if it had none allocated, neither has any after
        // it (but where the ends met: `lists`).
        if next == 0 {
            self.unlink(page);
        }
        let frame = RAM_START + index as u64 * PAGE;
        if zero {
            bytes(frame).fill(0);
        }
        Some(frame)
    }

    /// `frame` freed: to its page's list, and the page to its place on its
    /// end's as it changes class (`reclass`).
    fn push(&mut self, frame: u64) {
        let index = ref_index(frame);
        let page = index / PAGE_FRAMES;
        let record = self.record(page);
        let first = mem::replace(&mut record.head, (index % PAGE_FRAMES) as u16 + 1);
        record.allocated -= 1;
        let all_free = record.allocated == 0;
        self.frames[index] = first as u32;
        if all_free || first == 0 {
            self.reclass(index, first != 0);
        }
    }

    /// The page of the frame at `index`, just freed, onto its end's list
    /// (the top's from the lowest frame the top allocated up), off its
    /// place first if it was `listed`: first if it has frames allocated, else
    /// last. A page partly `untouched` joins one only once a frame of it is
    /// freed. Apart from `push`, which a page's move rarely reaches (fork:
    /// 9 of 35,000), so that it stays small where it is inlined (with the
    /// moves in, `release` and `pop` were calls: fork +2.8% guest
    /// instructions).
    #[inline(never)]
    fn reclass(&mut self, index: usize, listed: bool) {
        let page = index / PAGE_FRAMES;
        if listed {
            self.unlink(page);
        }
        let end = (index >= self.untouched.end) as usize;
        let list = LIST + end as u16;
        let after = if self.pages[page].allocated == 0 { self.lists[end].prev } else { list };
        let next = self.linked(after).next;
        self.pages[page].prev = after;
        self.pages[page].next = next;
        self.linked(next).prev = page as u16;
        self.linked(after).next = page as u16;
    }

    /// `page` off its list.
    fn unlink(&mut self, page: usize) {
        let HugePage { prev, next, .. } = self.pages[page];
        self.linked(prev).next = next;
        self.linked(next).prev = prev;
    }

    /// The record a link names: a page's, or from `LIST` up, an end's
    /// list's own.
    fn linked(&mut self, link: u16) -> &mut HugePage {
        match link.checked_sub(LIST) {
            Some(end) => &mut self.lists[end as usize],
            None => &mut self.pages[link as usize],
        }
    }

    /// The record of the 2 MiB page `page`, a page of a frame allocated or
    /// freed, or on a list. Unchecked, as it is on the paths that allocate
    /// and free every frame (fork, exit): a frame allocated or freed is RAM's (the
    /// image's are never freed: `release`), whose pages `pages` covers.
    fn record(&mut self, page: usize) -> &mut HugePage {
        debug_assert!(page < self.pages.len(), "page {page} past RAM");
        // SAFETY: a frame allocated or freed is RAM's (above), as is a page on a
        // list (only a freed frame's page joins one), and `pages` has a
        // record for each of RAM's 2 MiB pages (`init` counts only their
        // frames).
        unsafe { self.pages.get_unchecked_mut(page) }
    }
}

/// RAM of `ram` bytes (within abi's limits, which the host checks), and
/// its tables, zeroed as the host left them.
pub fn init(ram: u64) {
    let huge_pages = (ram / HUGE_PAGE_SIZE) as usize;
    // Whole 2 MiB pages, as the host gives them, each with its record.
    let frame_count = huge_pages * PAGE_FRAMES;
    // At fixed places with room for the limits; the host backs only the
    // pages that fill.
    // SAFETY: each table within its room in abi's layout, the kernel's
    // alone below RAM; the rooms are disjoint, aligned, each made once, at
    // boot; zeros (as the host gave them) are values.
    let pages = unsafe { slice::from_raw_parts_mut(phys(HUGE_PAGES.0).cast(), huge_pages) };
    // SAFETY: as above.
    let frames = unsafe { slice::from_raw_parts_mut(phys(FRAMES.0).cast(), frame_count) };
    *RAM.get() = Frames { untouched: 0..frame_count, pages, frames, .. };
}

/// RAM's size.
pub fn ram() -> u64 {
    RAM.get().frames.len() as u64 * PAGE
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

/// RAM a file or program can have: untouched, and freed. Summed from the
/// pages' records, not counted as frames come and go: only meminfo and
/// sysinfo ask it, never a frame allocated or a file written.
pub fn free_bytes() -> u64 {
    let Frames { pages, frames, .. } = RAM.get();
    let allocated: usize = pages.iter().map(|page| page.allocated as usize).sum();
    (frames.len() - allocated) as u64 * PAGE
}

/// A frame for `pool`, zeroed if `zero`; a caller that writes it whole
/// (copy-on-write's copy) passes false, so one reused isn't zeroed first.
pub fn alloc(pool: Pool, zero: bool) -> u64 {
    try_alloc(pool, zero).unwrap_or_else(|| out_of_memory())
}

/// A frame from `pool`'s end, zeroed if `zero`: one freed there, else an
/// untouched one, else (the ends met) one freed at the other end; none
/// once RAM is all used.
pub fn try_alloc(pool: Pool, zero: bool) -> Option<u64> {
    if cfg!(debug_assertions) {
        FRAMES_ALLOCATED.update(|n| n + 1);
    }
    let end = if pool == Pool::Program { TOP } else { BOTTOM };
    // Its ref count is 0 (one holder) either way: never written, or its
    // link set back as it is allocated.
    let frame = RAM.get().pop(end, zero).or_else(|| fresh(end, zero))?;
    RAM.get().record(ref_index(frame) / PAGE_FRAMES).allocated += 1;
    Some(frame)
}

/// None freed at `end`: an untouched one, so still zero, as the host
/// gave it, from `end`, else (the ends met) one freed at the other end.
/// Apart from `try_alloc`, so that the common case stays small where it is
/// inlined.
#[inline(never)]
fn fresh(end: usize, zero: bool) -> Option<u64> {
    let frames = RAM.get();
    let index = if end == TOP { frames.untouched.next_back() } else { frames.untouched.next() };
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
/// Inlined where it is called, unmapping a page at a time: as a call,
/// fork +0.10% guest instructions (and with `try_alloc` out of line too,
/// fork +2.04%).
#[inline(always)]
pub fn release(frame: u64) {
    if in_image(frame) {
        return;
    }
    let count = refs(frame);
    // Subtract in place, then branch on the wrap (its page's free list's
    // link takes the count's place, set back to 0 as it is allocated): testing for
    // 0 first, or `overflowing_sub`, compiles to a load, test, branch, and
    // store where this is one subtract and branch (fork +0.56% guest
    // instructions).
    *count = count.wrapping_sub(1);
    if *count == u32::MAX {
        RAM.get().push(frame);
    }
}

/// RAM's `frame`'s reference count, less one: by its place past RAM's
/// start (abi's `FRAMES`).
fn refs(frame: u64) -> &'static mut u32 {
    &mut RAM.get().frames[ref_index(frame)]
}

/// `frame`'s place in `Frames.frames`.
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
