//! A process's virtual memory: virtual memory areas (VMAs) in its own
//! page tables, with pages allocated on first touch, shared copy-on-write
//! after fork, and image pages mapped in place. The program has the lower
//! half: one linked at a fixed address (ET_EXEC) lives there, a
//! position-independent one at PIE_BASE, with the brk heap after it; mmap
//! grows down from below the stack. Syscalls reach the program's memory
//! through user.rs.
//!
//! Sections, in order:
//! - Address spaces and VMAs: `Mm`, `Map`, fork, exec's new space, the VMA
//!   list.
//! - The mapping syscalls: `brk`, `mmap`, `munmap`, `mremap`, `mprotect`,
//!   `madvise`, `mincore`, and /proc/self/maps.
//! - Page faults.

use crate::arch::TASK_SIZE_MAX;
use crate::frame::{self, PAGE};
use crate::fs::{Body, VnodeRef, new_vnode};
use crate::{Result, Unchecked, paging, user};
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

// ## Address spaces and VMAs

/// Where Linux puts it without address randomization.
pub const PIE_BASE: u64 = 0x5555_5555_4000;
pub const STACK_TOP: u64 = 0x7fff_ffff_f000;
pub const STACK_SIZE: u64 = 8 << 20;
pub const MMAP_TOP: u64 = STACK_TOP - STACK_SIZE;
const RW: u32 = PROT_READ | PROT_WRITE;

#[derive(Clone)]
struct Vma {
    start: u64,
    end: u64,
    prot: u32,
    map: Map,
}

/// What a VMA maps: a file through its vnode, at `offset` in it.
#[derive(Clone)]
pub enum Map {
    /// Zeroed pages of its own.
    Anon,
    /// MAP_PRIVATE of a file. `extent`: if the file was unchanged when it
    /// was mapped, its first page in the image and how many it has there,
    /// so that a fault finds its page by arithmetic, borrowing no vnode.
    /// It keeps them if the file changes later. None:
    /// through the vnode.
    Private { vnode: VnodeRef, offset: u64, extent: Option<(u32, u32)> },
    /// MAP_SHARED: it maps the file's own frames (`fs::Pages`), writable,
    /// as every shared mapping of the file does, in any process, so they
    /// and read() and write() see one another at once. `may_write` false
    /// for a file open only to read: it can't be made writable, at mmap or
    /// by mprotect (Linux: EACCES).
    Shared { vnode: VnodeRef, offset: u64, may_write: bool },
}

impl Map {
    pub fn private(vnode: VnodeRef, offset: u64) -> Map {
        let extent = vnode.borrow().image_extent();
        Map::Private { vnode, offset, extent }
    }

    fn is_shared(&self) -> bool {
        matches!(self, Map::Shared { .. })
    }
}

// A fork, a split, and an insert copy VMAs, so their size has a ceiling: 56 bytes,
// not 48, as `Map::Private`'s fields leave the enum's tag no spare value.
const _: () = assert!(size_of::<Vma>() <= 56);

/// An address space, shared by a process's threads and by processes made
/// with CLONE_VM (vfork, posix_spawn): each process holds a `MmRef`,
/// and the last to let go frees it.
pub struct Mm {
    pub(crate) pml4: u64,
    /// Its program's file and where exec found it (/proc/self/exe), and
    /// its arguments (/proc/<pid>/cmdline), shared by a fork's copy.
    pub(crate) exe: Rc<crate::fs::Program>,
    pub(crate) argv: Rc<Vec<Vec<u8>>>,
    /// Sorted, non-overlapping.
    vmas: Vec<Vma>,
    start_brk: u64,
    brk: u64,
}

pub type MmRef = Rc<Unchecked<Mm>>;

/// The running process's space.
pub(crate) fn mm() -> &'static mut Mm {
    crate::process::mm_slot().as_ref().unwrap().get()
}

impl Drop for Mm {
    /// Free its pages and page tables. It must not be the active one.
    fn drop(&mut self) {
        paging::free_user_half(self.pml4);
        frame::release(self.pml4);
    }
}

/// A copy of the current space, for fork: both share its pages, read-only,
/// until one of them writes; a shared mapping's stay writable in both.
pub fn fork() -> MmRef {
    let cur = mm();
    let new = Mm {
        pml4: paging::new_page_table(),
        exe: cur.exe.clone(),
        argv: cur.argv.clone(),
        vmas: cur.vmas.clone(),
        start_brk: cur.start_brk,
        brk: cur.brk,
    };
    for v in &cur.vmas {
        paging::share_pages(cur.pml4, new.pml4, v.start, v.end, v.map.is_shared());
    }
    paging::activate(cur.pml4); // flush the TLB of the pages made read-only
    Rc::new(Unchecked::new(new))
}

/// A fresh space for exec, of the program file `exe`. The old one is
/// freed, unless another process still uses it (a vfork parent).
pub fn new_space(exe: Rc<crate::fs::Program>, argv: Rc<Vec<Vec<u8>>>) {
    let stack = Vma { start: MMAP_TOP, end: STACK_TOP, prot: RW, map: Map::Anon };
    let pml4 = paging::new_page_table();
    let new = Mm { pml4, exe, argv, vmas: vec![stack], start_brk: 0, brk: 0 };
    paging::activate(new.pml4);
    *crate::process::mm_slot() = Some(Rc::new(Unchecked::new(new)));
}

// The VMA list's changes, on the space the syscall holds, so none takes
// `mm()` again while its caller holds it (`Unchecked`'s rule).
impl Mm {
    /// Map [start, end), joined to the VMAs beside it where `joins` says.
    fn insert(&mut self, start: u64, end: u64, prot: u32, map: Map) {
        let vma = Vma { start, end, prot, map };
        let vmas = &mut self.vmas;
        let i = vmas.partition_point(|v| v.start < start);
        let below = i > 0 && joins(&vmas[i - 1], &vma);
        let above = vmas.get(i).is_some_and(|v| joins(&vma, v));
        match (below, above) {
            (true, true) => vmas[i - 1].end = vmas.remove(i).end,
            (true, false) => vmas[i - 1].end = end,
            (false, true) => vmas[i].start = start,
            (false, false) => vmas.insert(i, vma),
        }
    }

    /// Join each VMA in `range` to its neighbours where `joins` says, once
    /// mprotect has changed their protection.
    fn join(&mut self, range: Range<usize>) {
        let vmas = &mut self.vmas;
        // Each pair (i - 1, i), from the top edge's down, so a removal
        // moves none of those still to look at.
        let uppers = range.start.max(1)..(range.end + 1).min(vmas.len());
        for i in uppers.rev() {
            if joins(&vmas[i - 1], &vmas[i]) {
                vmas[i - 1].end = vmas.remove(i).end;
            }
        }
    }

    /// Make `start` and `end` VMA boundaries.
    fn split(&mut self, start: u64, end: u64) {
        let vmas = &mut self.vmas;
        for addr in [start, end] {
            let i = vmas.partition_point(|v| v.end <= addr);
            if vmas.get(i).is_some_and(|v| v.start < addr) {
                let mut tail = Vma { start: addr, ..vmas[i].clone() };
                if let Map::Private { offset, .. } | Map::Shared { offset, .. } = &mut tail.map {
                    *offset += addr - vmas[i].start;
                }
                vmas[i].end = addr;
                vmas.insert(i + 1, tail);
            }
        }
    }

    /// Unmap [start, end) and free its pages.
    fn unmap(&mut self, start: u64, end: u64) {
        self.split(start, end);
        let gone = overlapping(&self.vmas, start, end);
        for v in self.vmas.drain(gone) {
            paging::unmap(self.pml4, v.start, v.end, &mut |_, frame| frame::release(frame));
        }
    }

    /// The highest free range of `len` bytes below the stack.
    fn find_gap(&self, len: u64) -> Result<u64> {
        let mut top = MMAP_TOP;
        for v in self.vmas.iter().rev() {
            if v.start >= top {
                continue;
            }
            if v.end + len <= top {
                break;
            }
            top = v.start;
        }
        top.checked_sub(len).filter(|&s| s >= self.brk).ok_or(ENOMEM)
    }

    /// Nothing is mapped in [start, end), and it is below the mmap area's top.
    fn is_free(&self, start: u64, end: u64) -> bool {
        end <= MMAP_TOP && overlapping(&self.vmas, start, end).is_empty()
    }
}

/// Whether `upper` continues `lower` as one VMA: touching, both
/// anonymous, of one protection, as Linux's merge, so the list (walked by
/// find_gap on every mmap) doesn't grow with each malloc'd block. Not the
/// stack, just above the mmap area: glibc looks for it in /proc/self/maps.
fn joins(lower: &Vma, upper: &Vma) -> bool {
    let anon = matches!((&lower.map, &upper.map), (Map::Anon, Map::Anon));
    let touching = lower.end == upper.start;
    anon && touching && lower.prot == upper.prot && upper.end != STACK_TOP
}

/// The indices of the VMAs overlapping [start, end).
fn overlapping(vmas: &[Vma], start: u64, end: u64) -> Range<usize> {
    vmas.partition_point(|v| v.end <= start)..vmas.partition_point(|v| v.start < end)
}

/// The mapping `addr` is in.
fn vma_at(vmas: &[Vma], addr: u64) -> Option<&Vma> {
    let i = vmas.partition_point(|v| v.end <= addr);
    vmas.get(i).filter(|v| v.start <= addr)
}

/// Whether the `len` bytes from `addr` are covered by VMAs with no gap, for
/// any of `prot`'s bits (0: any mapping): where a page fault would map the
/// pages.
fn covered(addr: u64, len: u64, prot: u32) -> bool {
    let vmas = &mm().vmas;
    let end = addr.saturating_add(len);
    let mut at = addr;
    while at < end {
        match vma_at(vmas, at) {
            Some(v) if prot == 0 || v.prot & prot != 0 => at = v.end,
            _ => return false,
        }
    }
    true
}

// ## The mapping syscalls

pub fn brk(addr: u64) -> Result<u64> {
    let mm = mm();
    let old = mm.brk.next_multiple_of(PAGE);
    if let Ok(new) = page_end(0, addr)
        && addr >= mm.start_brk
        && (new <= old || mm.is_free(old, new))
    {
        if new > old {
            mm.insert(old, new, RW, Map::Anon);
        } else {
            mm.unmap(new, old);
        }
        mm.brk = addr;
    }
    Ok(mm.brk) // on failure, Linux returns the old break
}

pub fn mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> Result<u64> {
    let flags = flags as u32;
    if len == 0 || !addr.is_multiple_of(PAGE) || !off.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    let len = page_end(0, len).map_err(|_| ENOMEM)?; // longer than there is room
    if flags & MAP_32BIT != 0 {
        missing!("mmap's MAP_32BIT (ignored: mapped anywhere)");
    }
    let anonymous = flags & MAP_ANONYMOUS != 0;
    let shared = flags & MAP_SHARED != 0;
    // A file's mapping must end by the largest file's end (Linux's
    // MAX_LFS_FILESIZE).
    let past_files = off.checked_add(len).is_none_or(|end| end > i64::MAX as u64);
    // Anonymous memory's offset is ignored, as on Linux.
    let map = match (anonymous, shared) {
        (true, false) => Map::Anon,
        // Shared anonymous memory is a file of its own that no directory
        // holds, as Linux's shmem, so fork shares its pages as any shared
        // file mapping's (Python's mmap.mmap(-1, n), then os.fork).
        (true, true) => {
            let vnode = new_vnode(S_IFREG | 0o600, Body::EMPTY_FILE);
            Map::Shared { vnode, offset: 0, may_write: true }
        }
        (false, _) if past_files => return Err(EOVERFLOW),
        (false, false) => {
            let (vnode, _) = crate::file::mappable(fd)?;
            Map::private(vnode, off)
        }
        (false, true) => match crate::file::mappable(fd)? {
            (_, false) if prot as u32 & PROT_WRITE != 0 => return Err(EACCES),
            (vnode, may_write) => Map::Shared { vnode, offset: off, may_write },
        },
    };
    let mm = mm();
    let start = if flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) == 0 {
        mm.find_gap(len)? // `addr` is only a hint, and not taken
    } else {
        let end = page_end(addr, len).map_err(|_| ENOMEM)?;
        // Wine's loader places its shared user data so, at 0x7ffe0000.
        if flags & MAP_FIXED_NOREPLACE != 0 && !overlapping(&mm.vmas, addr, end).is_empty() {
            return Err(EEXIST);
        }
        mm.unmap(addr, end);
        addr
    };
    mm.insert(start, start + len, prot as u32, map);
    Ok(start)
}

pub fn munmap(addr: u64, len: u64) -> Result<u64> {
    mm().unmap(addr, page_end(addr, len)?);
    Ok(0)
}

/// Shrink a mapping, grow it in place, or move it elsewhere if allowed;
/// its pages move with it (glibc's realloc of large blocks).
pub fn mremap(old: u64, old_len: u64, new_len: u64, flags: u64) -> Result<u64> {
    let others = flags & !MREMAP_MAYMOVE as u64; // MREMAP_FIXED, MREMAP_DONTUNMAP
    if others != 0 {
        return Err(missing!(EINVAL, "mremap flags {others:#x}"));
    }
    let (old_end, new_len) = (page_end(old, old_len)?, page_end(0, new_len)?);
    // A length of 0 copies a shared mapping on Linux; nothing needs it.
    if old_end == old || new_len == 0 {
        return Err(EINVAL);
    }
    let old_len = old_end - old;
    let mm = mm();
    let i = mm.vmas.partition_point(|v| v.end <= old);
    let v = mm.vmas.get(i).filter(|v| v.start <= old && old_end <= v.end).ok_or(EFAULT)?;
    if new_len <= old_len {
        mm.unmap(old + new_len, old_end);
        return Ok(old);
    }
    if v.end == old_end && mm.is_free(old_end, old + new_len) {
        mm.vmas[i].end = old + new_len;
        return Ok(old);
    }
    if flags as u32 & MREMAP_MAYMOVE == 0 {
        return Err(ENOMEM);
    }
    let new = mm.find_gap(new_len)?;
    mm.split(old, old_end);
    let i = mm.vmas.partition_point(|v| v.start < old);
    let mut v = mm.vmas.remove(i);
    paging::move_pages(mm.pml4, old, old_end, new, &|frame| page_prot(&v, frame));
    (v.start, v.end) = (new, new + new_len);
    mm.insert(v.start, v.end, v.prot, v.map);
    Ok(new)
}

pub fn mprotect(addr: u64, len: u64, prot: u64) -> Result<u64> {
    let end = page_end(addr, len)?;
    let mm = mm();
    let vmas = &mm.vmas[overlapping(&mm.vmas, addr, end)];
    let read_only = |v: &Vma| matches!(v.map, Map::Shared { may_write: false, .. });
    if prot as u32 & PROT_WRITE != 0 && vmas.iter().any(read_only) {
        return Err(EACCES);
    }
    mm.split(addr, end);
    let range = overlapping(&mm.vmas, addr, end);
    for v in &mut mm.vmas[range.clone()] {
        v.prot = prot as u32;
        paging::protect_range(mm.pml4, v.start, v.end, &|frame| page_prot(v, frame));
    }
    mm.join(range);
    Ok(0)
}

/// MADV_DONTNEED (and MADV_FREE, which may act so) drops the range's
/// pages: a private mapping's next touch reads zeros, or the file, again,
/// as on Linux (allocators count on it), and the frames are free. A shared
/// mapping's pages are the file's, and stay. Other advice is just that.
pub fn madvise(addr: u64, len: u64, advice: u64) -> Result<u64> {
    let end = page_end(addr, len)?;
    if !matches!(advice as u32, MADV_DONTNEED | MADV_FREE) {
        return Ok(0);
    }
    let mm = mm();
    let range = overlapping(&mm.vmas, addr, end);
    for v in mm.vmas[range].iter().filter(|v| !v.map.is_shared()) {
        let (start, end) = (v.start.max(addr), v.end.min(end));
        paging::unmap(mm.pml4, start, end, &mut |_, frame| frame::release(frame));
    }
    Ok(0)
}

/// Which pages of [addr, addr + len) are in memory, a byte each in `vec`;
/// ENOMEM if any isn't mapped (GNU grep finds the stack's end so).
pub fn mincore(addr: u64, len: u64, vec: u64) -> Result<u64> {
    let end = page_end(addr, len)?;
    if !covered(addr, end - addr, 0) {
        return Err(ENOMEM);
    }
    // The vector writable throughout before a byte is written: a fault
    // part way would be absorbed, and the loop go on over every page.
    let n = (end - addr) / PAGE;
    if !covered(vec, n, PROT_WRITE) {
        return Err(EFAULT);
    }
    let out = user::bytes_mut(vec, n as usize)?;
    let pages = (addr..end).step_by(PAGE as usize);
    for (b, page) in out.iter_mut().zip(pages) {
        // The space not held across the write: a fault there takes it.
        let present = paging::translate(mm().pml4, page).is_some();
        *b = present as u8;
    }
    Ok(0)
}

/// Map [start, end) from a file, or zeroed (the ELF loader).
pub fn map_fixed(start: u64, end: u64, prot: u32, map: Map) {
    let mm = mm();
    mm.unmap(start, end);
    mm.insert(start, end, prot, map);
}

/// The brk heap starts at `end`, after the program.
pub fn set_brk(end: u64) {
    let mm = mm();
    mm.start_brk = end.next_multiple_of(PAGE);
    mm.brk = mm.start_brk;
}

/// /proc/self/maps's lines: each mapping, its permissions, and its file.
pub fn maps() -> Vec<u8> {
    let mut out = Vec::new();
    // The last file's path: a library's segments are mappings of one file
    // in a row, so its path is found once.
    let mut last: Option<(&VnodeRef, Vec<u8>)> = None;
    for v in &mm().vmas {
        let bit = |b: u32, c: char| if v.prot & b != 0 { c } else { '-' };
        let (r, w, x) = (bit(PROT_READ, 'r'), bit(PROT_WRITE, 'w'), bit(PROT_EXEC, 'x'));
        let (off, ino, path): (u64, u64, &[u8]) = match &v.map {
            Map::Anon if v.end == STACK_TOP => (0, 0, b"[stack]"),
            Map::Anon => (0, 0, b""),
            Map::Private { vnode, offset, .. } | Map::Shared { vnode, offset, .. } => {
                let path = match last.take() {
                    Some((file, path)) if Rc::ptr_eq(file, vnode) => path,
                    _ if crate::fs::has_name(vnode) => crate::fs::path_of(vnode),
                    // A file with no name in the tree is shared anonymous
                    // memory's (never named), and Linux names it so.
                    _ => b"/dev/zero (deleted)".to_vec(),
                };
                (*offset, vnode.borrow().ino, &last.insert((vnode, path)).1)
            }
        };
        let s = if v.map.is_shared() { 's' } else { 'p' };
        let (start, end) = (v.start, v.end);
        let line = alloc::format!("{start:x}-{end:x} {r}{w}{x}{s} {off:08x} 00:00 {ino} ");
        out.extend(line.bytes().chain(path.iter().copied()).chain(*b"\n"));
    }
    out
}

/// The end of [addr, addr + len) in whole pages; `addr` must start one,
/// and the end be in the program's half.
fn page_end(addr: u64, len: u64) -> Result<u64> {
    let end = len.checked_next_multiple_of(PAGE).and_then(|l| addr.checked_add(l));
    end.filter(|&e| addr.is_multiple_of(PAGE) && e <= TASK_SIZE_MAX).ok_or(EINVAL)
}

/// The protection for a mapped frame: one mapped more than once stays
/// read-only, so a write copies it first, unless the mapping is shared;
/// one of the image's always (a shared mapping's write copies its file to RAM).
fn page_prot(v: &Vma, frame: u64) -> u32 {
    let read_only = frame::in_image(frame) || (!v.map.is_shared() && frame::held_elsewhere(frame));
    if read_only { v.prot & !PROT_WRITE } else { v.prot }
}

// ## Page faults

/// The page tables follow VMAs lazily: the first touch of a page faults
/// here. The signal for an access not allowed, or SIGKILL where RAM can't
/// hold the page (`page_frame`), else none.
pub fn page_fault(addr: u64, write: bool) -> Result<()> {
    let mm = mm();
    let Some(v) = vma_at(&mm.vmas, addr) else { return Err(SIGSEGV) };
    let page = frame::page_start(addr);
    // Any of these bits permits the access (a read of an execute-only page
    // goes ahead, as on x86).
    let needed = if write { PROT_WRITE } else { PROT_READ | PROT_EXEC };
    if v.prot & needed == 0 {
        return Err(SIGSEGV);
    }
    let leaf = paging::leaf_table(mm.pml4, page).ok_or(SIGKILL)?;
    let e = paging::entry_in(leaf, page);
    if let Some(frame) = paging::mapped(*e) {
        // Already mapped, so a write to a read-only page: copy-on-write
        // (after fork, or from the image), or a page to make writable (a
        // shared mapping's, or one no longer shared), but a shared
        // mapping's page of the image, whose file is copied to RAM below.
        if !write {
            return Err(SIGSEGV);
        }
        if !v.map.is_shared() && frame::held_elsewhere(frame) {
            let copy = page_frame(false)?;
            frame::bytes(copy).copy_from_slice(frame::bytes(frame));
            paging::set_entry(e, page, copy, v.prot);
            frame::release(frame);
            return Ok(());
        }
        if !frame::in_image(frame) {
            paging::set_entry(e, page, frame, v.prot);
            return Ok(());
        }
        // Unmapped as it is let go, so that a copy to RAM that fails (SIGBUS)
        // leaves no entry to the page.
        paging::clear_entry(e, page);
        frame::release(frame);
    }
    if let Map::Private { offset, extent: Some((first_page, image_pages)), .. } = v.map {
        let image =
            |index| (index < image_pages as u64).then(|| frame::image_page(first_page, index));
        match image((offset + page - v.start) / PAGE) {
            Some(_) if !write => map_around(leaf, page, v, offset, image),
            src => {
                let frame = page_frame(src.is_none())?;
                if let Some(src) = src {
                    frame::bytes(frame).copy_from_slice(frame::bytes(src));
                }
                paging::set_entry(e, page, frame, v.prot);
            }
        }
        return Ok(());
    }
    if let Map::Private { vnode, offset, .. } | Map::Shared { vnode, offset, .. } = &v.map {
        let mut vnode = vnode.borrow_mut();
        let at = offset + page - v.start;
        let index = at / PAGE;
        let held = vnode.page(index);
        let in_image = held.is_some_and(frame::in_image);
        // A shared mapping maps the file's own pages, but a read of one in
        // the image (never written) maps it read-only, as a private one
        // does: a write then copies the file to RAM (I1), as a read past
        // such a file's end does (SIGBUS on Linux).
        if v.map.is_shared() && (write || !in_image) {
            // None where RAM can't hold it (a page far past the file's end,
            // or RAM full): the process's SIGBUS, as Linux's past the end,
            // not the environment's end.
            let frame = vnode.page_for_write(index).ok_or(SIGBUS)?;
            frame::hold(frame);
            paging::set_entry(e, page, frame, v.prot);
        } else if !write && held.is_none() && at < vnode.stat.size {
            // A private read of a hole: the file's page, made now and
            // mapped in place, so a later write through a shared mapping
            // shows here, as on Linux (Wine's session memory). A file in
            // the image has every page, so this copies nothing to RAM.
            vnode.page_for_write(index).ok_or(SIGBUS)?;
        } else if write || held.is_none() {
            let frame = page_frame(true)?;
            vnode.read(at, frame::bytes(frame));
            paging::set_entry(e, page, frame, v.prot);
            return Ok(());
        }
        // A read maps the file's page in place, with those around it the
        // file has, not mapped yet, read-only: a write faults, and copies
        // the page or, in a shared mapping, makes it writable, or copies a
        // file still the image's to RAM (above). LMbench's lat_pagefault
        // reads a shared mapping.
        if !write {
            map_around(leaf, page, v, *offset, vnode.pages());
        }
        return Ok(());
    }
    paging::set_entry(e, page, page_frame(true)?, v.prot);
    Ok(())
}

/// A frame for a program's page, zeroed if `zero`. With RAM all used, the
/// faulter ends, as SIGKILL ends it: no victim is looked for, so
/// a hog asleep lives and a newcomer touching a page dies.
fn page_frame(zero: bool) -> Result<u64> {
    frame::take(frame::Pool::Program, zero).ok_or(SIGKILL)
}

/// A read fault in a file mapping maps the file's pages in this aligned
/// window around it, as Linux's fault-around does (Linux's 16 pages took
/// no fewer guest cycles here, and more instructions).
const FAULT_AROUND: u64 = 8 * PAGE;

/// A read fault's page, with those of the aligned window around it that
/// the file has (`page_of`, by page of the file, the mapping's start at
/// `offset` in it) and that aren't mapped yet, read-only.
fn map_around(
    leaf: &mut [u64; picobox_abi::TABLE_ENTRIES],
    page: u64,
    v: &Vma,
    offset: u64,
    page_of: impl Fn(u64) -> Option<u64>,
) {
    let around = page & !(FAULT_AROUND - 1);
    let pages = around.max(v.start)..(around + FAULT_AROUND).min(v.end);
    for p in pages.step_by(PAGE as usize) {
        let e = paging::entry_in(leaf, p);
        if paging::mapped(*e).is_none()
            && let Some(frame) = page_of((offset + p - v.start) / PAGE)
        {
            paging::set_entry(e, p, frame, v.prot & !PROT_WRITE);
            frame::hold(frame);
        }
    }
}

/// Where `addr` is for every process, if it is in a shared mapping and
/// mapped: its frame's physical address (a shared futex's key).
pub fn shared_phys(addr: u64) -> Option<u64> {
    let mm = mm();
    vma_at(&mm.vmas, addr).filter(|v| v.map.is_shared())?;
    paging::translate(mm.pml4, frame::page_start(addr)).map(|frame| frame + addr % PAGE)
}
