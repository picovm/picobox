//! A process's virtual memory: virtual memory areas (VMAs) in its own
//! page tables, with pages allocated on first touch, shared copy-on-write
//! after fork, and image pages mapped in place. The program has the lower
//! half: one linked at a fixed address (ET_EXEC) lives there, a
//! position-independent one at PIE_BASE, with the brk heap after it; mmap
//! grows down from below the stack. Syscalls reach the program's memory
//! here too, in place, a fault at a bad address absorbed.
//!
//! Sections, in order:
//! - Address spaces and VMAs: `Mm`, `Map`, fork, exec's new space, the VMA
//!   list.
//! - The mapping syscalls: `brk`, `mmap`, `munmap`, `mremap`, `mprotect`,
//!   `madvise`, `mincore`, and /proc/self/maps.
//! - Page faults.
//! - The program's memory, as syscalls read and write it.
//! - Absorbed faults: a syscall's fault at a bad address, then EFAULT.

use crate::arch::TASK_SIZE_MAX;
use crate::frame::{self, PAGE};
use crate::fs::{Body, InodeRef, Pages, new_inode};
use crate::{Global, Result, paging};
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;
use core::slice;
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

/// What a VMA maps: a file through its inode, at `offset` in it.
#[derive(Clone)]
pub enum Map {
    /// Zeroed pages of its own.
    Anon,
    /// MAP_PRIVATE of a file. `extent`: if the file was unchanged when it
    /// was mapped, its first page in the image and how many it has there,
    /// so that a fault finds its page by arithmetic, borrowing no inode.
    /// It keeps them if the file changes later. 0 pages:
    /// through the inode.
    Private { inode: InodeRef, offset: u64, extent: (u32, u32) },
    /// MAP_SHARED: it maps the file's own frames (`fs::Pages`), writable,
    /// as every shared mapping of the file does, in any process, so they
    /// and read() and write() see one another at once. `may_write` false
    /// for a file open only to read: it can't be made writable, at mmap or
    /// by mprotect (Linux: EACCES).
    Shared { inode: InodeRef, offset: u64, may_write: bool },
}

impl Map {
    pub fn private(inode: InodeRef, offset: u64) -> Map {
        let extent = inode.borrow().lower_extent();
        Map::Private { inode, offset, extent }
    }

    fn is_shared(&self) -> bool {
        matches!(self, Map::Shared { .. })
    }
}

// A fork, a split, and an insert copy VMAs. 56 bytes, not 48: `Map::Private`'s
// fields leave no spare value for the enum's tag, so it takes a byte of its own.
const _: () = assert!(size_of::<Vma>() == 56);

/// An address space, shared by a process's threads and by processes made
/// with CLONE_VM (vfork, posix_spawn): each process holds a `MmRef`,
/// and the last to let go frees it.
pub struct Mm {
    pml4: u64,
    /// Its program's file and where exec found it (/proc/self/exe), and
    /// its arguments (/proc/<pid>/cmdline), shared by a fork's copy.
    pub(crate) exe: Rc<crate::fs::Program>,
    pub(crate) argv: Rc<Vec<Vec<u8>>>,
    /// Sorted, non-overlapping.
    vmas: Vec<Vma>,
    start_brk: u64,
    brk: u64,
}

pub type MmRef = Rc<Global<Mm>>;

/// The running process's space.
fn mm() -> &'static mut Mm {
    crate::process::mm_slot().as_ref().unwrap().get()
}

impl Mm {
    pub fn activate(&self) {
        paging::activate(self.pml4);
    }
}

impl Drop for Mm {
    /// Free its pages and page tables. It must not be the active one.
    fn drop(&mut self) {
        paging::free_user_half(self.pml4);
        frame::put(self.pml4);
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
    cur.activate(); // flush the TLB of the pages made read-only
    Rc::new(Global::new(new))
}

/// A fresh space for exec, of the program file `exe`. The old one is
/// freed, unless another process still uses it (a vfork parent).
pub fn new_space(exe: Rc<crate::fs::Program>, argv: Rc<Vec<Vec<u8>>>) {
    let (start, end) = (STACK_TOP - STACK_SIZE, STACK_TOP);
    let stack = Vma { start, end, prot: RW, map: Map::Anon };
    let pml4 = paging::new_page_table();
    let new = Mm { pml4, exe, argv, vmas: vec![stack], start_brk: 0, brk: 0 };
    new.activate();
    *crate::process::mm_slot() = Some(Rc::new(Global::new(new)));
}

fn insert(start: u64, end: u64, prot: u32, map: Map) {
    let vmas = &mut mm().vmas;
    let i = vmas.partition_point(|v| v.start < start);
    // Merge with an adjacent anonymous VMA of the same protection, as Linux
    // does, so the list (walked by find_gap on every mmap) doesn't grow with
    // each malloc'd block. Not the stack, just above the mmap area: glibc
    // looks for it in /proc/self/maps.
    let anon = |map: &Map| matches!(map, Map::Anon);
    let alike = |v: &Vma| anon(&map) && anon(&v.map) && v.prot == prot && v.end != STACK_TOP;
    let below = i > 0 && vmas[i - 1].end == start && alike(&vmas[i - 1]);
    let above = vmas.get(i).is_some_and(|v| v.start == end && alike(v));
    match (below, above) {
        (true, true) => vmas[i - 1].end = vmas.remove(i).end,
        (true, false) => vmas[i - 1].end = end,
        (false, true) => vmas[i].start = start,
        (false, false) => vmas.insert(i, Vma { start, end, prot, map }),
    }
}

/// Make `start` and `end` VMA boundaries.
fn split(start: u64, end: u64) {
    let vmas = &mut mm().vmas;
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
fn unmap(start: u64, end: u64) {
    split(start, end);
    let mm = mm();
    let gone = overlapping(&mm.vmas, start, end);
    for v in mm.vmas.drain(gone) {
        paging::unmap(mm.pml4, v.start, v.end, &mut |_, frame| frame::put(frame));
    }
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

/// The protection that permits an access: any of these bits (a read of an
/// execute-only page goes ahead, as on x86).
fn prot_needed(write: bool) -> u32 {
    if write { PROT_WRITE } else { PROT_READ | PROT_EXEC }
}

/// Whether the `len` bytes from `addr` are mapped with no gap, for any of
/// `prot`'s bits (0: any mapping): where a page fault would map the pages.
fn mapped(addr: u64, len: u64, prot: u32) -> bool {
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
        && (new <= old || is_free(old, new))
    {
        if new > old {
            insert(old, new, RW, Map::Anon);
        } else {
            unmap(new, old);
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
    let shared = flags & MAP_SHARED != 0;
    let file = match flags & MAP_ANONYMOUS {
        0 => Some(crate::file::mappable(fd)?),
        // Shared anonymous memory is a file of its own that no directory
        // holds, as Linux's shmem, so fork shares its pages as any shared
        // file mapping's (Python's mmap.mmap(-1, n), then os.fork).
        _ if shared => Some((new_inode(S_IFREG | 0o600, Body::File(Pages::Upper(vec![]))), true)),
        _ => None,
    };
    let map = match file {
        Some((_, false)) if shared && prot as u32 & PROT_WRITE != 0 => return Err(EACCES),
        Some((inode, may_write)) if shared => Map::Shared { inode, offset: off, may_write },
        Some((inode, _)) => Map::private(inode, off),
        None => Map::Anon,
    };
    let start = if flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) == 0 {
        find_gap(len)? // `addr` is only a hint, and not taken
    } else {
        let end = page_end(addr, len).map_err(|_| ENOMEM)?;
        // Wine's loader places its shared user data so, at 0x7ffe0000.
        if flags & MAP_FIXED_NOREPLACE != 0 && !overlapping(&mm().vmas, addr, end).is_empty() {
            return Err(EEXIST);
        }
        unmap(addr, end);
        addr
    };
    insert(start, start + len, prot as u32, map);
    Ok(start)
}

pub fn munmap(addr: u64, len: u64) -> Result<u64> {
    unmap(addr, page_end(addr, len)?);
    Ok(0)
}

/// Shrink a mapping, grow it in place, or move it elsewhere if allowed;
/// its pages move with it (glibc's realloc of large blocks).
pub fn mremap(old: u64, old_len: u64, new_len: u64, flags: u64) -> Result<u64> {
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
        unmap(old + new_len, old_end);
        return Ok(old);
    }
    if v.end == old_end && is_free(old_end, old + new_len) {
        mm.vmas[i].end = old + new_len;
        return Ok(old);
    }
    if flags as u32 & MREMAP_MAYMOVE == 0 {
        return Err(ENOMEM);
    }
    let new = find_gap(new_len)?;
    split(old, old_end);
    let i = mm.vmas.partition_point(|v| v.start < old);
    let mut v = mm.vmas.remove(i);
    paging::move_pages(mm.pml4, old, old_end, new, &|frame| page_prot(&v, frame));
    (v.start, v.end) = (new, new + new_len);
    insert(v.start, v.end, v.prot, v.map);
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
    split(addr, end);
    let range = overlapping(&mm.vmas, addr, end);
    for v in &mut mm.vmas[range] {
        v.prot = prot as u32;
        paging::protect_range(mm.pml4, v.start, v.end, &|frame| page_prot(v, frame));
    }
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
    for v in mm.vmas[overlapping(&mm.vmas, addr, end)].iter().filter(|v| !v.map.is_shared()) {
        let (start, end) = (v.start.max(addr), v.end.min(end));
        paging::unmap(mm.pml4, start, end, &mut |_, frame| frame::put(frame));
    }
    Ok(0)
}

/// Which pages of [addr, addr + len) are in memory, a byte each in `vec`;
/// ENOMEM if any isn't mapped (GNU grep finds the stack's end so).
pub fn mincore(addr: u64, len: u64, vec: u64) -> Result<u64> {
    let end = page_end(addr, len)?;
    let pages = || (addr..end).step_by(PAGE as usize);
    if !mapped(addr, end - addr, 0) {
        return Err(ENOMEM);
    }
    // The vector writable throughout before a byte is written: a fault
    // part way would be absorbed, and the loop go on over every page.
    let n = (end - addr) / PAGE;
    if !mapped(vec, n, PROT_WRITE) {
        return Err(EFAULT);
    }
    let out = bytes_mut(vec, n as usize)?;
    for (b, page) in out.iter_mut().zip(pages()) {
        // The space not held across the write: a fault there takes it.
        let present = paging::translate(mm().pml4, page).is_some();
        *b = present as u8;
    }
    Ok(0)
}

/// Map [start, end) from a file, or zeroed (the ELF loader).
pub fn map_fixed(start: u64, end: u64, prot: u32, map: Map) {
    unmap(start, end);
    insert(start, end, prot, map);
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
    for v in &mm().vmas {
        let bit = |b: u32, c: char| if v.prot & b != 0 { c } else { '-' };
        let (r, w, x) = (bit(PROT_READ, 'r'), bit(PROT_WRITE, 'w'), bit(PROT_EXEC, 'x'));
        let (off, ino, path) = match &v.map {
            Map::Anon if v.end == STACK_TOP => (0, 0, b"[stack]".to_vec()),
            Map::Anon => (0, 0, Vec::new()),
            // A file with no name in the tree is shared anonymous memory's
            // (never named), and Linux names it so.
            Map::Private { inode, offset, .. } | Map::Shared { inode, offset, .. } => {
                let named = crate::fs::has_name(inode);
                let path =
                    if named { crate::fs::path_of(inode) } else { b"/dev/zero (deleted)".to_vec() };
                (*offset, inode.borrow().ino, path)
            }
        };
        let s = if v.map.is_shared() { 's' } else { 'p' };
        let (start, end) = (v.start, v.end);
        let line = alloc::format!("{start:x}-{end:x} {r}{w}{x}{s} {off:08x} 00:00 {ino} ");
        out.extend(line.bytes().chain(path).chain(*b"\n"));
    }
    out
}

/// The highest free range of `len` bytes below the stack.
fn find_gap(len: u64) -> Result<u64> {
    let mm = mm();
    let mut top = MMAP_TOP;
    for v in mm.vmas.iter().rev() {
        if v.start >= top {
            continue;
        }
        if v.end + len <= top {
            break;
        }
        top = v.start;
    }
    top.checked_sub(len).filter(|&s| s >= mm.brk).ok_or(ENOMEM)
}

/// The end of [addr, addr + len) in whole pages; `addr` must start one,
/// and the end be in the program's half.
fn page_end(addr: u64, len: u64) -> Result<u64> {
    let end = len.checked_next_multiple_of(PAGE).and_then(|l| addr.checked_add(l));
    end.filter(|&e| addr.is_multiple_of(PAGE) && e <= TASK_SIZE_MAX).ok_or(EINVAL)
}

/// The protection for a mapped frame: one mapped more than once stays
/// read-only, so a write copies it first, unless the mapping is shared;
/// one of the image's always (a shared mapping's write copies its file up).
fn page_prot(v: &Vma, frame: u64) -> u32 {
    let read_only = frame::in_image(frame) || (!v.map.is_shared() && frame::held_elsewhere(frame));
    if read_only { v.prot & !PROT_WRITE } else { v.prot }
}

/// Nothing is mapped in [start, end), and it is below the mmap area's top.
fn is_free(start: u64, end: u64) -> bool {
    let vmas = &mm().vmas;
    end <= MMAP_TOP && overlapping(vmas, start, end).is_empty()
}

// ## Page faults

/// The page tables follow VMAs lazily: the first touch of a page faults
/// here. The signal for an access not allowed, else none.
pub fn page_fault(addr: u64, write: bool) -> core::result::Result<(), u32> {
    let mm = mm();
    let Some(v) = vma_at(&mm.vmas, addr) else { return Err(SIGSEGV) };
    let page = addr & !(PAGE - 1);
    if v.prot & prot_needed(write) == 0 {
        return Err(SIGSEGV);
    }
    let leaf = paging::leaf_table(mm.pml4, page);
    let e = paging::entry_in(leaf, page);
    if let Some(frame) = paging::mapped(*e) {
        // Already mapped, so a write to a read-only page: copy-on-write
        // (after fork, or from the image), or a page to make writable (a
        // shared mapping's, or one no longer shared), but a shared
        // mapping's page of the image, whose file is copied up below.
        if !write {
            return Err(SIGSEGV);
        }
        if !v.map.is_shared() && frame::held_elsewhere(frame) {
            let copy = frame::alloc_to_overwrite(frame::Pool::Programs);
            frame::bytes(copy).copy_from_slice(frame::bytes(frame));
            paging::set_entry(e, page, copy, v.prot);
            frame::put(frame);
            return Ok(());
        }
        if !frame::in_image(frame) {
            paging::set_entry(e, page, frame, v.prot);
            return Ok(());
        }
        frame::put(frame);
    }
    if let Map::Private { offset, extent: (first_page, image_pages), .. } = v.map
        && image_pages > 0
    {
        let image = |index| {
            (index < image_pages as u64).then(|| frame::ram() + (first_page as u64 + index) * PAGE)
        };
        match image((offset + page - v.start) / PAGE) {
            Some(_) if !write => map_around(leaf, page, v, offset, image),
            src => {
                let frame = frame::alloc(frame::Pool::Programs);
                if let Some(src) = src {
                    frame::bytes(frame).copy_from_slice(frame::bytes(src));
                }
                paging::set_entry(e, page, frame, v.prot);
            }
        }
        return Ok(());
    }
    if let Map::Private { inode, offset, .. } | Map::Shared { inode, offset, .. } = &v.map {
        let mut inode = inode.borrow_mut();
        let at = offset + page - v.start;
        // A shared mapping maps the file's own pages, but a read of one in
        // the image (a lower file's, never written) maps it read-only, as a
        // private one does: a write then copies the file up (I1), as a read
        // past a lower file's end does (SIGBUS on Linux).
        if v.map.is_shared() && (write || !inode.page(at / PAGE).is_some_and(frame::in_image)) {
            // None where RAM can't hold it (a page far past the file's end,
            // or RAM full): the process's SIGBUS, as Linux's past the end,
            // not the environment's end.
            let frame = inode.page_for_write(at / PAGE).ok_or(SIGBUS)?;
            frame::get(frame);
            paging::set_entry(e, page, frame, v.prot);
        } else if !write && inode.page(at / PAGE).is_none() && at < inode.stat.size {
            // A private read of a hole: the file's page, made now and
            // mapped in place, so a later write through a shared mapping
            // shows here, as on Linux (Wine's session memory). A file in
            // the image has every page, so this copies nothing up.
            inode.page_for_write(at / PAGE).ok_or(SIGBUS)?;
        } else if write || inode.page(at / PAGE).is_none() {
            let frame = frame::alloc(frame::Pool::Programs);
            inode.read(at, frame::bytes(frame));
            paging::set_entry(e, page, frame, v.prot);
            return Ok(());
        }
        // A read maps the file's page in place, with those around it the
        // file has, not mapped yet, read-only: a write faults, and copies
        // the page or, in a shared mapping, makes it writable, or copies a
        // lower file up (above). LMbench's lat_pagefault reads a shared
        // mapping.
        if !write {
            map_around(leaf, page, v, *offset, inode.pages());
        }
        return Ok(());
    }
    paging::set_entry(e, page, frame::alloc(frame::Pool::Programs), v.prot);
    Ok(())
}

/// A read fault in a file mapping maps the file's pages in this aligned
/// window around it, as Linux's fault-around does (Linux's 16 pages took
/// no fewer guest cycles here, and more instructions).
const FAULT_AROUND: u64 = 8 * PAGE;

/// A read fault's page, with those of the aligned window around it that
/// the file has (`page_of`, by page of the file, the mapping's start at
/// `offset` in it) and that aren't mapped yet, read-only.
fn map_around(
    leaf: &mut [u64; kernook_abi::TABLE_ENTRIES],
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
            frame::get(frame);
        }
    }
}

/// Where `addr` is for every process, if it is in a shared mapping and
/// mapped: its frame's physical address (a shared futex's key).
pub fn shared_phys(addr: u64) -> Option<u64> {
    let mm = mm();
    vma_at(&mm.vmas, addr).filter(|v| v.map.is_shared())?;
    paging::translate(mm.pml4, addr & !(PAGE - 1)).map(|frame| frame + addr % PAGE)
}

// ## The program's memory
//
// The program's memory, as syscalls read and write it: bytes and strings
// at the addresses it passes, and values written back, used in place with
// no look at the mappings. An address no mapping allows for the access
// faults (but a touched page made PROT_NONE: a known gap), and the fault is
// absorbed (`absorb`): the syscall goes on, and fails with EFAULT as it
// returns (`absorbing`). Only NULL and what is past the program's half
// are EFAULT at once: Rust has no reference at NULL, and the kernel's own
// memory wouldn't fault.

/// EFAULT unless [addr, addr + len) is in the program's half, past NULL
/// (an empty range may come with a NULL pointer).
fn check(addr: u64, len: usize) -> Result<()> {
    let end = addr.checked_add(len as u64).filter(|&end| end <= TASK_SIZE_MAX);
    if len == 0 || (addr != 0 && end.is_some()) { Ok(()) } else { Err(EFAULT) }
}

/// [addr, addr + len), already checked.
fn memory(addr: u64, len: usize) -> &'static mut [u8] {
    if len == 0 { &mut [] } else { unsafe { slice::from_raw_parts_mut(addr as *mut u8, len) } }
}

/// The program's memory, at an address it passed us.
pub fn bytes(addr: u64, len: usize) -> Result<&'static [u8]> {
    Ok(bytes_mut(addr, len)?)
}

pub fn bytes_mut(addr: u64, len: usize) -> Result<&'static mut [u8]> {
    check(addr, len)?;
    Ok(memory(addr, len))
}

/// Write `value` (as `write_struct`) at `addr`, unless it is NULL.
pub fn write_unless_null<T: ?Sized>(addr: u64, value: &T) -> Result<()> {
    if addr != 0 {
        write_struct(addr, value)?;
    }
    Ok(())
}

/// Copy `value` (a number, an array, a C struct) to the program's memory
/// at `addr`.
pub fn write_struct<T: ?Sized>(addr: u64, value: &T) -> Result<()> {
    let bytes =
        unsafe { slice::from_raw_parts((value as *const T).cast::<u8>(), size_of_val(value)) };
    bytes_mut(addr, bytes.len())?.copy_from_slice(bytes);
    Ok(())
}

/// A `T` (a number, an array, a C struct) from the program's memory at
/// `addr`, as `write_struct` writes one: EFAULT if a fault was absorbed,
/// before the syscall acts on the zeros (a signal mask, an action, an
/// address, clone3's arguments).
pub fn read_struct<T>(addr: u64) -> Result<T> {
    check(addr, size_of::<T>())?;
    let value = unsafe { (addr as *const T).read_unaligned() };
    if absorbed() { Err(EFAULT) } else { Ok(value) }
}

/// `len` bytes from the program's memory at `addr`, read through now as
/// `read_struct` reads a struct (a sockaddr): EFAULT if a fault was
/// absorbed, before the syscall acts on the zeros.
pub fn read_bytes(addr: u64, len: usize) -> Result<&'static [u8]> {
    let bytes = bytes(addr, len)?;
    for b in bytes {
        unsafe { core::ptr::read_volatile(b) };
    }
    if absorbed() { Err(EFAULT) } else { Ok(bytes) }
}

/// Write `value` at `addr` if it is mapped for it: outside a syscall,
/// where nothing is absorbed (a signal's frame, a new thread's tid), and
/// where a syscall skips a bad address rather than failing
/// (`CLONE_PARENT_SETTID`).
pub fn write_if_mapped<T: ?Sized>(addr: u64, value: &T) -> bool {
    mapped(addr, size_of_val(value) as u64, PROT_WRITE) && write_struct(addr, value).is_ok()
}

/// A `T` from `addr` if it is mapped, as `write_if_mapped` writes one.
pub fn read_if_mapped<T>(addr: u64) -> Option<T> {
    let len = size_of::<T>() as u64;
    if mapped(addr, len, prot_needed(false)) { read_struct(addr).ok() } else { None }
}

/// Each of `count` struct iovecs (a buffer's address and length) at `addr`;
/// `too_many` past UIO_MAXIOV, before any is read, as Linux's (EINVAL for
/// readv and writev, EMSGSIZE for a msghdr's).
pub fn iovecs(addr: u64, count: usize, too_many: u32) -> Result<impl Iterator<Item = iovec>> {
    if count > UIO_MAXIOV as usize {
        return Err(too_many);
    }
    check(addr, count * size_of::<iovec>())?;
    let at = move |i| unsafe { (addr as *const iovec).add(i).read_unaligned() };
    Ok((0..count).map(at))
}

/// A NUL-terminated path from the program.
pub fn path(addr: u64) -> Result<&'static [u8]> {
    cstr(addr, PATH_MAX as usize, ENAMETOOLONG)
}

/// A NUL-terminated string from the program, `too_long` past `max` bytes.
/// Read a byte at a time up to the NUL: the bytes after it may not be
/// mapped, and a fault there would fail the syscall. A byte no mapping
/// allows reads as zero (`absorb`), ending the string short: EFAULT then,
/// before the syscall acts on it.
pub fn cstr(addr: u64, max: usize, too_long: u32) -> Result<&'static [u8]> {
    check(addr, 1)?;
    let room = (TASK_SIZE_MAX - addr).min(max as u64) as usize;
    let at = addr as *const u8;
    match (0..room).position(|i| unsafe { at.add(i).read() } == 0) {
        Some(_) if absorbed() => Err(EFAULT),
        Some(len) => Ok(memory(addr, len)),
        None if room < max => Err(EFAULT),
        None => Err(too_long),
    }
}

/// Write `bytes` (a sockaddr, or an option's value) to the program's `buf`,
/// which has room for `*len` bytes, as Linux does: truncated if need be,
/// and `*len` set to the full length.
pub fn write_with_len(bytes: &[u8], buf: u64, len: u64) -> Result<()> {
    let room = read_struct::<u32>(len)? as usize;
    let n = room.min(bytes.len());
    bytes_mut(buf, n)?.copy_from_slice(&bytes[..n]);
    write_struct(len, &(bytes.len() as u32))
}

// ## Absorbed faults

/// What a syscall's faults at addresses no mapping allows replaced
/// (`absorb`), put back as it returns (`absorbing`).
struct Absorbed {
    /// The running syscall's number: only its faults are absorbed.
    syscall: Option<u64>,
    /// The pages absorbed, each with the entry it had: 16 bytes a page, so
    /// 4 MiB for a 1 GiB bad buffer, back to the heap as they are put back.
    kept: Vec<(u64, u64)>,
    /// The frame mapped there for the kernel alone (made at the first
    /// absorb), zeroed as each syscall that used it returns (`absorbing`).
    scratch: Option<u64>,
}

static ABSORBED: Global<Absorbed> =
    Global::new(Absorbed { syscall: None, kept: Vec::new(), scratch: None });

/// The kernel's fault at `addr`, in the program's half, that `page_fault`
/// refused (no mapping allows the access): during a syscall, the scratch
/// frame is mapped there, for the kernel alone, so that the access goes
/// ahead and the syscall goes on (reading zeros, or what it wrote there),
/// and it fails as it returns. Returns false outside a syscall or past
/// the program's half.
pub fn absorb(addr: u64) -> bool {
    let a = ABSORBED.get();
    if a.syscall.is_none() || addr >= TASK_SIZE_MAX {
        return false;
    }
    let scratch = *a.scratch.get_or_insert_with(|| frame::alloc(frame::Pool::Programs));
    let page = addr & !(PAGE - 1);
    a.kept.push((page, paging::put_entry(mm().pml4, page, scratch | paging::HIDDEN)));
    true
}

/// Put back every page the running syscall absorbed: as it returns, and
/// as its process ends (`process::end_process`), before its space is let go
/// or handed back (a vfork parent's).
pub fn put_all_back() {
    for (page, e) in core::mem::take(&mut seen().kept) {
        paging::put_entry(mm().pml4, page, e);
    }
}

/// Run syscall `nr` with its faults absorbed. If any was absorbed, then
/// as it returns (or stops to wait) its pages are put back as they were,
/// and it fails with EFAULT.
pub fn absorbing(nr: u64, syscall: impl FnOnce() -> Result<u64>) -> Result<u64> {
    ABSORBED.get().syscall = Some(nr);
    let ret = syscall();
    seen().syscall = None;
    if !absorbed() {
        return ret; // nearly every syscall: put_all_back not called
    }
    // Its first page, so that a kernel bug's wild access shows; logged
    // here, as the fault may have come in the middle of a hypercall's copy.
    crate::log!("absorbed: syscall {nr}'s fault at {:#x}", seen().kept[0].0);
    put_all_back();
    frame::bytes(ABSORBED.get().scratch.unwrap()).fill(0);
    Err(EFAULT)
}

/// Whether the syscall so far had a fault absorbed: one about to act for
/// good on what it read (a path, a struct, a file's write) fails first.
pub fn absorbed() -> bool {
    !seen().kept.is_empty()
}

/// The record, read after every access before this to the program's
/// memory: an absorbed fault changes it with no call the compiler sees,
/// so without the barrier it may read the record before the access that
/// faults.
fn seen() -> &'static mut Absorbed {
    unsafe { core::arch::asm!("", options(nostack, preserves_flags)) };
    ABSORBED.get()
}
