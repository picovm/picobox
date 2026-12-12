//! A process's virtual memory: virtual memory areas (VMAs) in its own
//! page tables, with pages allocated on first touch, shared copy-on-write
//! after fork, and image pages mapped in place. The program has the lower
//! half: one linked at a fixed address (ET_EXEC) lives there, a
//! position-independent one at PIE_BASE, with the brk heap after it; mmap
//! grows down from below the stack.

use crate::frame::{self, PAGE};
use crate::fs::{Data, Kind, NodeRef};
use crate::{Global, Result, arch, phys, user_bytes_mut};
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// Where Linux puts it without address randomization.
pub const PIE_BASE: u64 = 0x5555_5555_4000;
pub const STACK_TOP: u64 = 0x7fff_ffff_f000;
const STACK_SIZE: u64 = 8 << 20;
const MMAP_TOP: u64 = STACK_TOP - STACK_SIZE;
const USER_END: u64 = 1 << 47;
const RW: u32 = PROT_READ | PROT_WRITE;

#[derive(Clone)]
struct Vma {
    start: u64,
    end: u64,
    prot: u32,
    /// A file mapping: the file, and the offset of `start` in it.
    file: Option<(NodeRef, u64)>,
    /// MAP_SHARED: it maps the file's own frames (`Node::pages`), as every
    /// shared mapping of the file does, in any process; writable, they are
    /// written back to the file when it is unmapped (not earlier: read()
    /// meanwhile sees the old data).
    shared: bool,
}

/// An address space, shared by a process's threads and by processes made
/// with CLONE_VM (vfork, posix_spawn).
pub struct Space {
    id: u32,
    /// The processes using it; the last one to exit or exec frees it.
    users: u32,
    pml4: u64,
    /// Sorted, non-overlapping.
    vmas: Vec<Vma>,
    brk_start: u64,
    brk: u64,
}

/// The running thread's address space; the others wait in PARKED.
static SPACE: Global<Space> = Global::new(Space::EMPTY);
static PARKED: Global<BTreeMap<u32, Space>> = Global::new(BTreeMap::new());
static NEXT_ID: Global<u32> = Global::new(1);

pub fn init() {
    *SPACE.get() = Space::new();
    arch::activate(SPACE.get().pml4);
}

impl Space {
    const EMPTY: Space = Space {
        id: 0,
        users: 0,
        pml4: 0,
        vmas: Vec::new(),
        brk_start: 0,
        brk: 0,
    };

    fn new() -> Space {
        let stack = Vma {
            start: STACK_TOP - STACK_SIZE,
            end: STACK_TOP,
            prot: RW,
            file: None,
            shared: false,
        };
        *NEXT_ID.get() += 1;
        Space {
            id: *NEXT_ID.get(),
            users: 1,
            pml4: arch::new_page_table(),
            vmas: vec![stack],
            brk_start: 0,
            brk: 0,
        }
    }

    /// Free its pages and page tables. It must not be the active one.
    fn free(self) {
        for v in &self.vmas {
            write_back(self.pml4, v);
        }
        arch::unmap(self.pml4, 0, USER_END, &mut frame::release);
        self.vmas.iter().for_each(uncache);
        arch::free_tables(self.pml4);
        frame::release(self.pml4);
    }
}

/// The running thread's space.
pub fn id() -> u32 {
    SPACE.get().id
}

/// Run in space `id`, parking the current one (if it is still in use).
pub fn switch_to(id: u32) {
    if SPACE.get().id == id {
        return;
    }
    let old = core::mem::replace(SPACE.get(), PARKED.get().remove(&id).unwrap());
    arch::activate(SPACE.get().pml4);
    if old.users > 0 {
        PARKED.get().insert(old.id, old);
    }
}

/// One more process uses the current space (CLONE_VM).
pub fn share() -> u32 {
    SPACE.get().users += 1;
    id()
}

/// A copy of the current space, for fork: both share its pages, read-only,
/// until one of them writes; a shared mapping's stay writable in both.
pub fn fork() -> u32 {
    let cur = SPACE.get();
    let mut new = Space::new();
    (new.brk_start, new.brk) = (cur.brk_start, cur.brk);
    new.vmas = cur.vmas.clone();
    for v in &cur.vmas {
        let prot = if v.shared {
            v.prot
        } else {
            v.prot & !PROT_WRITE
        };
        for (addr, frame) in arch::pages(cur.pml4, v.start, v.end) {
            frame::share(frame);
            arch::map(new.pml4, addr, frame, prot);
            arch::protect(cur.pml4, addr, prot);
        }
    }
    let id = new.id;
    PARKED.get().insert(id, new);
    id
}

/// A fresh space for exec. The old one is freed, unless another process
/// still uses it (a vfork parent).
pub fn reset() {
    let mut old = core::mem::replace(SPACE.get(), Space::new());
    arch::activate(SPACE.get().pml4);
    old.users -= 1;
    match old.users {
        0 => old.free(),
        _ => _ = PARKED.get().insert(old.id, old),
    }
}

/// The running process exits: free its space, unless another process still
/// uses it, switching to the boot page tables (the kernel's half) until the
/// next process runs.
pub fn exit() {
    let space = SPACE.get();
    space.users -= 1;
    if space.users == 0 {
        arch::activate(worldline_abi::PAGE_TABLES);
        core::mem::replace(space, Space::EMPTY).free();
    }
}

/// The page at `page`, writable and this space's alone: copied if shared.
fn unshare(pml4: u64, page: u64, frame: u64, prot: u32) -> u64 {
    if !frame::shared(frame) {
        arch::protect(pml4, page, prot);
        return frame;
    }
    let copy = frame::alloc();
    unsafe { phys(copy).copy_from_nonoverlapping(phys(frame), PAGE as usize) };
    arch::map(pml4, page, copy, prot);
    frame::release(frame);
    copy
}

fn insert(start: u64, end: u64, prot: u32, file: Option<(NodeRef, u64)>, shared: bool) {
    let vmas = &mut SPACE.get().vmas;
    let i = vmas.partition_point(|v| v.start < start);
    let v = Vma {
        start,
        end,
        prot,
        file,
        shared,
    };
    vmas.insert(i, v);
}

/// Make `addr` a VMA boundary.
fn split(addr: u64) {
    let vmas = &mut SPACE.get().vmas;
    if let Some(i) = vmas.iter().position(|v| v.start < addr && addr < v.end) {
        let v = &vmas[i];
        let file = v
            .file
            .clone()
            .map(|(node, off)| (node, off + addr - v.start));
        let tail = Vma {
            start: addr,
            file,
            ..v.clone()
        };
        vmas[i].end = addr;
        vmas.insert(i + 1, tail);
    }
}

/// Unmap [start, end) and free its pages.
fn unmap(start: u64, end: u64) {
    split(start);
    split(end);
    let space = SPACE.get();
    let (gone, kept) = core::mem::take(&mut space.vmas)
        .into_iter()
        .partition(|v| start <= v.start && v.end <= end);
    space.vmas = kept;
    for v in gone {
        write_back(space.pml4, &v);
        arch::unmap(space.pml4, v.start, v.end, &mut frame::release);
        uncache(&v);
    }
}

/// Free the frames of a shared mapping's file that no mapping maps now.
fn uncache(v: &Vma) {
    if let (true, Some((node, _))) = (v.shared, &v.file) {
        let pages = &mut node.borrow_mut().pages;
        pages.retain(|_, &mut f| frame::shared(f) || (frame::release(f), false).1);
    }
}

/// Copy a shared file mapping's pages that were touched into the file, up to
/// its end.
fn write_back(pml4: u64, v: &Vma) {
    let (true, Some((node, off))) = (v.shared && v.prot & PROT_WRITE != 0, &v.file) else {
        return;
    };
    let Kind::File(data) = &mut node.borrow_mut().kind else {
        return;
    };
    let data = data.owned();
    for (addr, frame) in arch::pages(pml4, v.start, v.end) {
        let from = (off + addr - v.start) as usize;
        let n = data.len().saturating_sub(from).min(PAGE as usize);
        let page = unsafe { core::slice::from_raw_parts(phys(frame), n) };
        data[from..from + n].copy_from_slice(page);
    }
}

/// The page tables follow VMAs lazily: the first touch of a page faults
/// here. Returns false if the access is not allowed.
pub fn page_fault(addr: u64, write: bool) -> bool {
    let space = SPACE.get();
    let i = space.vmas.partition_point(|v| v.end <= addr);
    let Some(v) = space.vmas.get(i).filter(|v| v.start <= addr) else {
        return false;
    };
    let page = addr & !(PAGE - 1);
    let allowed = if write {
        PROT_WRITE
    } else {
        PROT_READ | PROT_EXEC
    };
    if v.prot & allowed == 0 {
        return false;
    }
    if let Some(frame) = arch::frame(space.pml4, page) {
        // Present: a write to a page shared since fork, or from the image,
        // or one a shared mapping made writable maps.
        if !write {
            return false;
        }
        match v.shared {
            true => arch::protect(space.pml4, page, v.prot),
            false => _ = unshare(space.pml4, page, frame, v.prot),
        }
        return true;
    }
    if let (true, Some((node, off))) = (v.shared, &v.file) {
        let mut node = node.borrow_mut();
        let at = off + page - v.start;
        let frame = match node.pages.get(&at) {
            Some(&frame) => frame,
            None => {
                let Kind::File(data) = &node.kind else {
                    return false;
                };
                let frame = filled(data.bytes(), at as usize);
                node.pages.insert(at, frame);
                frame
            }
        };
        frame::share(frame);
        arch::map(space.pml4, page, frame, v.prot);
        return true;
    }
    let file = v
        .file
        .as_ref()
        .map(|(node, off)| (node.borrow(), (off + page - v.start) as usize));
    let frame = match file.as_ref().map(|(node, from)| (&node.kind, *from)) {
        // A whole, page-aligned page of the image: map it in place, read
        // only; a write copies it.
        Some((Kind::File(Data::Image(data)), from))
            if from + PAGE as usize <= data.len()
                && (data.as_ptr() as usize + from).is_multiple_of(PAGE as usize) =>
        {
            let frame = data.as_ptr() as u64 + from as u64 - worldline_abi::DIRECT_MAP;
            arch::map(space.pml4, page, frame, v.prot & !PROT_WRITE);
            if write {
                unshare(space.pml4, page, frame, v.prot);
            }
            return true;
        }
        Some((Kind::File(data), from)) => filled(data.bytes(), from),
        _ => frame::alloc(),
    };
    arch::map(space.pml4, page, frame, v.prot);
    true
}

/// A new frame holding the page of `data` at `from` (zeros past its end).
fn filled(data: &[u8], from: usize) -> u64 {
    let frame = frame::alloc();
    fill(frame, data, from);
    frame
}

fn fill(frame: u64, data: &[u8], from: usize) {
    let from = from.min(data.len());
    let n = (data.len() - from).min(PAGE as usize);
    let page = unsafe { core::slice::from_raw_parts_mut(phys(frame), PAGE as usize) };
    page[..n].copy_from_slice(&data[from..from + n]);
    page[n..].fill(0);
}

/// The file changed in [from, to) (written or truncated): its frames for
/// shared mappings there read it again, so that they see it.
pub fn refresh(node: &mut crate::fs::Node, from: u64, to: u64) {
    let Kind::File(data) = &node.kind else {
        return;
    };
    for (&at, &frame) in node.pages.range(from & !(PAGE - 1)..to) {
        fill(frame, data.bytes(), at as usize);
    }
}

pub fn mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> Result<u64> {
    let flags = flags as u32;
    if len == 0 || !addr.is_multiple_of(PAGE) || !off.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    let len = len.checked_next_multiple_of(PAGE).ok_or(ENOMEM)?;
    // A file mapping is a snapshot of the file, as nothing else writes it
    // while the mapping is in use (or so we assume).
    let file = match flags & MAP_ANONYMOUS {
        0 => Some((crate::file::node(fd)?, off)),
        _ => None,
    };
    let regular = |(node, _): &(NodeRef, u64)| matches!(node.borrow().kind, Kind::File(_));
    let shared = flags & MAP_SHARED != 0 && file.as_ref().is_some_and(regular);
    let start = match flags & MAP_FIXED {
        0 => find_gap(len)?,
        _ => {
            addr.checked_add(len)
                .filter(|&e| e <= USER_END)
                .ok_or(EINVAL)?;
            unmap(addr, addr + len);
            addr
        }
    };
    insert(start, start + len, prot as u32, file, shared);
    Ok(start)
}

/// The highest free range of `len` bytes below the stack.
pub fn find_gap(len: u64) -> Result<u64> {
    let mm = SPACE.get();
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

/// MADV_DONTNEED (and MADV_FREE, which may act so) drops the range's
/// pages: a private mapping's next touch reads zeros, or the file, again,
/// as on Linux (allocators count on it), and the frames are free. A shared
/// mapping's pages stay, not yet written back. Other advice is just that.
pub fn madvise(addr: u64, len: u64, advice: u64) -> Result<u64> {
    let end = len
        .checked_next_multiple_of(PAGE)
        .and_then(|l| addr.checked_add(l));
    let end = end.filter(|_| addr.is_multiple_of(PAGE)).ok_or(EINVAL)?;
    if !matches!(advice as u32, MADV_DONTNEED | MADV_FREE) {
        return Ok(0);
    }
    let space = SPACE.get();
    for v in (space.vmas.iter()).filter(|v| v.start < end && addr < v.end && !v.shared) {
        arch::unmap(
            space.pml4,
            v.start.max(addr),
            v.end.min(end),
            &mut frame::release,
        );
    }
    Ok(0)
}

/// /proc/self/maps's lines: each mapping, its permissions, and its file.
pub fn maps() -> Vec<u8> {
    let mut out = Vec::new();
    for v in &SPACE.get().vmas {
        let bit = |b: u32, c: char| if v.prot & b != 0 { c } else { '-' };
        let (r, w, x) = (
            bit(PROT_READ, 'r'),
            bit(PROT_WRITE, 'w'),
            bit(PROT_EXEC, 'x'),
        );
        let (off, ino, path) = match &v.file {
            Some((node, off)) => (*off, node.borrow().ino, crate::fs::path_of(node)),
            None if v.end == STACK_TOP => (0, 0, b"[stack]".to_vec()),
            None => (0, 0, Vec::new()),
        };
        let s = if v.shared { 's' } else { 'p' };
        let (start, end) = (v.start, v.end);
        let line = alloc::format!("{start:x}-{end:x} {r}{w}{x}{s} {off:08x} 00:00 {ino} ");
        out.extend(line.bytes().chain(path).chain(*b"\n"));
    }
    out
}

/// Which pages of [addr, addr + len) are in memory, a byte each in `vec`;
/// ENOMEM if any isn't mapped (GNU grep finds the stack's end so).
pub fn mincore(addr: u64, len: u64, vec: u64) -> Result<u64> {
    if !addr.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    let end = addr.checked_add(len.next_multiple_of(PAGE)).ok_or(ENOMEM)?;
    let space = SPACE.get();
    let pages = || (addr..end).step_by(PAGE as usize);
    let mapped = |p: u64| space.vmas.iter().any(|v| v.start <= p && p < v.end);
    if !pages().all(mapped) {
        return Err(ENOMEM);
    }
    let out = user_bytes_mut(vec, ((end - addr) / PAGE) as usize);
    for (b, page) in out.iter_mut().zip(pages()) {
        *b = arch::frame(space.pml4, page).is_some() as u8;
    }
    Ok(0)
}

pub fn munmap(addr: u64, len: u64) -> Result<u64> {
    if !addr.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    unmap(addr, addr.saturating_add(len.next_multiple_of(PAGE)));
    Ok(0)
}

/// Shrink a mapping, grow it in place, or move it elsewhere if allowed;
/// its pages move with it (glibc's realloc of large blocks).
pub fn mremap(old: u64, old_len: u64, new_len: u64, flags: u64) -> Result<u64> {
    let (old_len, new_len) = (
        old_len.next_multiple_of(PAGE),
        new_len.next_multiple_of(PAGE),
    );
    if !old.is_multiple_of(PAGE) || new_len == 0 {
        return Err(EINVAL);
    }
    let old_end = old + old_len;
    let space = SPACE.get();
    let i = space.vmas.partition_point(|v| v.end <= old);
    let v = space
        .vmas
        .get(i)
        .filter(|v| v.start <= old && old_end <= v.end)
        .ok_or(EFAULT)?;
    if new_len <= old_len {
        unmap(old + new_len, old_end);
        return Ok(old);
    }
    if v.end == old_end && is_free(old_end, old + new_len) {
        space.vmas[i].end = old + new_len;
        return Ok(old);
    }
    if flags as u32 & MREMAP_MAYMOVE == 0 {
        return Err(ENOMEM);
    }
    let new = find_gap(new_len)?;
    split(old);
    split(old_end);
    let i = space.vmas.iter().position(|v| v.start == old).unwrap();
    let mut v = space.vmas.remove(i);
    let pages = arch::pages(space.pml4, old, old_end);
    arch::unmap(space.pml4, old, old_end, &mut |_| {}); // the frames move, not free
    for (addr, frame) in pages {
        arch::map(space.pml4, new + (addr - old), frame, page_prot(&v, frame));
    }
    (v.start, v.end) = (new, new + new_len);
    insert(v.start, v.end, v.prot, v.file, v.shared);
    Ok(new)
}

pub fn mprotect(addr: u64, len: u64, prot: u64) -> Result<u64> {
    let end = addr.saturating_add(len.next_multiple_of(PAGE));
    split(addr);
    split(end);
    let space = SPACE.get();
    for v in space
        .vmas
        .iter_mut()
        .filter(|v| addr <= v.start && v.end <= end)
    {
        // Made read-only, a shared mapping is written back now (only a
        // writable one is, at its unmap).
        if prot as u32 & PROT_WRITE == 0 {
            write_back(space.pml4, v);
        }
        v.prot = prot as u32;
        for (addr, frame) in arch::pages(space.pml4, v.start, v.end) {
            arch::protect(space.pml4, addr, page_prot(v, frame));
        }
    }
    Ok(0)
}

/// The protection for a mapped frame: one mapped more than once stays
/// read-only, so a write copies it first, unless the mapping is shared.
fn page_prot(v: &Vma, frame: u64) -> u32 {
    match !v.shared && frame::shared(frame) {
        true => v.prot & !PROT_WRITE,
        false => v.prot,
    }
}

/// Nothing is mapped in [start, end), and it is below the mmap area's top.
fn is_free(start: u64, end: u64) -> bool {
    let vmas = &SPACE.get().vmas;
    end <= MMAP_TOP && !vmas.iter().any(|v| v.start < end && start < v.end)
}

/// Map [start, end) privately from a file at an offset, or zeroed (the ELF
/// loader).
pub fn map_fixed(start: u64, end: u64, prot: u32, file: Option<(NodeRef, u64)>) {
    unmap(start, end);
    insert(start, end, prot, file, false);
}

/// The brk heap starts at `end`, after the program.
pub fn set_brk(end: u64) {
    let mm = SPACE.get();
    mm.brk_start = end.next_multiple_of(PAGE);
    mm.brk = mm.brk_start;
}

pub fn brk(addr: u64) -> Result<u64> {
    let mm = SPACE.get();
    let (old, new) = (mm.brk.next_multiple_of(PAGE), addr.next_multiple_of(PAGE));
    if addr >= mm.brk_start && (new <= old || is_free(old, new)) {
        if new > old {
            insert(old, new, RW, None, false);
        } else {
            unmap(new, old);
        }
        mm.brk = addr;
    }
    Ok(mm.brk) // on failure, Linux returns the old break
}
