//! A process's virtual memory: virtual memory areas (VMAs) in its own
//! page tables, with pages allocated on first touch, shared copy-on-write
//! after fork, and image pages mapped in place. The program has the lower
//! half: one linked at a fixed address (ET_EXEC) lives there, a
//! position-independent one at PIE_BASE, with the brk heap after it; mmap
//! grows down from below the stack.

use crate::frame::{self, PAGE};
use crate::fs::{Data, Kind, NodeRef};
use crate::{Global, Result, arch};
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// Where Linux puts it without address randomization.
pub const PIE_BASE: u64 = 0x5555_5555_4000;
pub const STACK_TOP: u64 = 0x7fff_ffff_f000;
const STACK_SIZE: u64 = 8 << 20;
const MMAP_TOP: u64 = STACK_TOP - STACK_SIZE;
const USER_END: u64 = 1 << 47;
const RW: u32 = PROT_READ | PROT_WRITE;
/// A read fault in a private file mapping maps the file's pages in this
/// aligned window around it, as Linux's fault-around does (Linux's 16
/// pages took no fewer guest cycles here, and more instructions).
const FAULT_AROUND: u64 = 8 * PAGE;

#[derive(Clone)]
struct Vma {
    start: u64,
    end: u64,
    prot: u32,
    file: Option<FileMap>,
}

/// A file mapping.
#[derive(Clone)]
pub struct FileMap {
    pub node: NodeRef,
    /// Where the mapping's start is in the file.
    pub offset: u64,
    /// MAP_SHARED: it maps the file's own frames (`fs::Data`), writable, as
    /// every shared mapping of the file does, in any process, so they and
    /// read() and write() see one another at once.
    pub shared: bool,
}

impl Vma {
    fn shared(&self) -> bool {
        self.file.as_ref().is_some_and(|f| f.shared)
    }
}

/// An address space, shared by a process's threads and by processes made
/// with CLONE_VM (vfork, posix_spawn): each process holds a `SpaceRef`,
/// and the last to let go frees it.
pub struct Space {
    pml4: u64,
    /// Its program's file (/proc/self/exe), as exec found it.
    exe: Vec<u8>,
    /// Sorted, non-overlapping.
    vmas: Vec<Vma>,
    brk_start: u64,
    brk: u64,
}

pub type SpaceRef = Rc<Global<Space>>;

/// The running process's space.
fn space() -> &'static mut Space {
    crate::proc::space_slot().as_ref().unwrap().get()
}

impl Space {
    pub fn activate(&self) {
        arch::activate(self.pml4);
    }
}

impl Drop for Space {
    /// Free its pages and page tables. It must not be the active one.
    fn drop(&mut self) {
        arch::free_tables(self.pml4);
        frame::release(self.pml4);
    }
}

/// A copy of the current space, for fork: both share its pages, read-only,
/// until one of them writes; a shared mapping's stay writable in both.
pub fn fork() -> SpaceRef {
    let cur = space();
    let new = Space {
        pml4: arch::new_page_table(),
        exe: cur.exe.clone(),
        vmas: cur.vmas.clone(),
        brk_start: cur.brk_start,
        brk: cur.brk,
    };
    for v in &cur.vmas {
        arch::share_pages(cur.pml4, new.pml4, v.start, v.end, v.shared());
    }
    cur.activate(); // flush the TLB of the pages made read-only
    Rc::new(Global::new(new))
}

/// A fresh space for exec. The old one is freed, unless another process
/// still uses it (a vfork parent).
pub fn new_space() {
    let stack = Vma { start: STACK_TOP - STACK_SIZE, end: STACK_TOP, prot: RW, file: None };
    let pml4 = arch::new_page_table();
    let new = Space { pml4, exe: Vec::new(), vmas: vec![stack], brk_start: 0, brk: 0 };
    new.activate();
    *crate::proc::space_slot() = Some(Rc::new(Global::new(new)));
}

pub fn exe() -> Vec<u8> {
    space().exe.clone()
}

pub fn set_exe(exe: Vec<u8>) {
    space().exe = exe;
}

/// The page at `page`, writable and this space's alone: copied if shared.
fn unshare(pml4: u64, page: u64, frame: u64, prot: u32) -> u64 {
    if !frame::needs_copy(frame) {
        arch::protect(pml4, page, prot);
        return frame;
    }
    let copy = frame::alloc();
    frame::bytes(copy).copy_from_slice(frame::bytes(frame));
    arch::map(pml4, page, copy, prot);
    frame::release(frame);
    copy
}

fn insert(start: u64, end: u64, prot: u32, file: Option<FileMap>) {
    let vmas = &mut space().vmas;
    let i = vmas.partition_point(|v| v.start < start);
    // Merge with an adjacent anonymous VMA of the same protection, as Linux
    // does, so the list (walked by find_gap on every mmap) doesn't grow with
    // each malloc'd block. Not the stack, just above the mmap area: glibc
    // looks for it in /proc/self/maps.
    let anonymous = file.is_none();
    let alike = |v: &Vma| anonymous && v.file.is_none() && v.prot == prot && v.end != STACK_TOP;
    let below = i > 0 && vmas[i - 1].end == start && alike(&vmas[i - 1]);
    let above = vmas.get(i).is_some_and(|v| v.start == end && alike(v));
    match (below, above) {
        (true, true) => vmas[i - 1].end = vmas.remove(i).end,
        (true, false) => vmas[i - 1].end = end,
        (false, true) => vmas[i].start = start,
        (false, false) => vmas.insert(i, Vma { start, end, prot, file }),
    }
}

/// Make `addr` a VMA boundary.
fn split(addr: u64) {
    let vmas = &mut space().vmas;
    let i = vmas.partition_point(|v| v.end <= addr);
    if vmas.get(i).is_some_and(|v| v.start < addr) {
        let v = &vmas[i];
        let file = v.file.clone().map(|f| FileMap { offset: f.offset + addr - v.start, ..f });
        let tail = Vma { start: addr, file, ..v.clone() };
        vmas[i].end = addr;
        vmas.insert(i + 1, tail);
    }
}

/// Unmap [start, end) and free its pages.
fn unmap(start: u64, end: u64) {
    split(start);
    split(end);
    let space = space();
    let gone = overlapping(&space.vmas, start, end);
    for v in space.vmas.drain(gone) {
        arch::unmap(space.pml4, v.start, v.end, &mut frame::release);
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
fn permits(write: bool) -> u32 {
    if write { PROT_WRITE } else { PROT_READ | PROT_EXEC }
}

/// How many of the `len` bytes from `addr` are mapped for the access with
/// no gap: where a page fault would map the pages, so the kernel may touch
/// them (`user`, below, checks every pointer a program passes).
pub fn accessible(addr: u64, len: u64, write: bool) -> u64 {
    let vmas = &space().vmas;
    let end = addr.saturating_add(len);
    let mut at = addr;
    while at < end {
        match vma_at(vmas, at) {
            Some(v) if v.prot & permits(write) != 0 => at = v.end,
            _ => break,
        }
    }
    at.min(end) - addr
}

/// Where `addr` is for every process, if it is in a shared mapping and
/// mapped: its frame's physical address (a shared futex's key).
pub fn futex_key(addr: u64) -> Option<u64> {
    let space = space();
    vma_at(&space.vmas, addr).filter(|v| v.shared())?;
    arch::translate(space.pml4, addr & !(PAGE - 1)).map(|frame| frame + addr % PAGE)
}

/// The page tables follow VMAs lazily: the first touch of a page faults
/// here. Returns false if the access is not allowed.
pub fn page_fault(addr: u64, write: bool) -> bool {
    let space = space();
    let Some(v) = vma_at(&space.vmas, addr) else { return false };
    let page = addr & !(PAGE - 1);
    if v.prot & permits(write) == 0 {
        return false;
    }
    if let Some(frame) = arch::translate(space.pml4, page) {
        // Already mapped, so a write to a read-only page: copy-on-write
        // (after fork, or from the image), or a shared mapping's page to
        // make writable.
        if !write {
            return false;
        }
        if v.shared() {
            arch::protect(space.pml4, page, v.prot);
        } else {
            unshare(space.pml4, page, frame, v.prot);
        }
        return true;
    }
    if let Some(f) = &v.file
        && let Kind::File(data) = &mut f.node.borrow_mut().kind
    {
        let at = f.offset + page - v.start;
        if f.shared {
            let frame = data.frame(at / PAGE).unwrap_or_else(|| frame::out_of_memory());
            frame::share(frame);
            arch::map(space.pml4, page, frame, v.prot);
            return true;
        }
        // A read maps the file's page in place, read-only (a write faults
        // and copies it), with those around it the file has, not mapped yet.
        if !write && data.page(at / PAGE).is_some() {
            let around = page & !(FAULT_AROUND - 1);
            let pages = around.max(v.start)..(around + FAULT_AROUND).min(v.end);
            for p in pages.step_by(PAGE as usize) {
                if let Some(frame) = data.page((f.offset + p - v.start) / PAGE)
                    && arch::map_new(space.pml4, p, frame, v.prot & !PROT_WRITE)
                {
                    frame::share(frame);
                }
            }
            return true;
        }
        let frame = frame::alloc();
        data.read(at, frame::bytes(frame));
        arch::map(space.pml4, page, frame, v.prot);
        return true;
    }
    arch::map(space.pml4, page, frame::alloc(), v.prot);
    true
}

pub fn mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> Result<u64> {
    let flags = flags as u32;
    if len == 0 || !addr.is_multiple_of(PAGE) || !off.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    let len = len.checked_next_multiple_of(PAGE).ok_or(ENOMEM)?;
    let shared = flags & MAP_SHARED != 0;
    let node = match flags & MAP_ANONYMOUS {
        0 => Some(crate::file::mappable(fd)?),
        // Shared anonymous memory is a file of its own that no directory
        // holds, as Linux's shmem, so fork shares its pages as any shared
        // file mapping's (Python's mmap.mmap(-1, n), then os.fork).
        _ if shared => Some(crate::fs::new_node(S_IFREG | 0o600, Kind::File(Data::in_ram()))),
        _ => None,
    };
    let file = node.map(|node| FileMap { node, offset: off, shared });
    // Without MAP_FIXED, `addr` is a hint, taken if the range is free, as
    // Linux takes it; MAP_FIXED_NOREPLACE is one too.
    let end = addr.checked_add(len).filter(|&e| e <= USER_END);
    let free = end.is_some_and(|end| overlapping(&space().vmas, addr, end).is_empty());
    let start = if flags & MAP_FIXED != 0 {
        end.ok_or(EINVAL)?;
        unmap(addr, addr + len);
        addr
    } else if addr != 0 && free {
        addr
    } else {
        find_gap(len)?
    };
    insert(start, start + len, prot as u32, file);
    Ok(start)
}

/// The highest free range of `len` bytes below the stack.
pub fn find_gap(len: u64) -> Result<u64> {
    let mm = space();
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
/// mapping's pages are the file's, and stay. Other advice is just that.
pub fn madvise(addr: u64, len: u64, advice: u64) -> Result<u64> {
    let end = len.checked_next_multiple_of(PAGE).and_then(|l| addr.checked_add(l));
    let end = end.filter(|_| addr.is_multiple_of(PAGE)).ok_or(EINVAL)?;
    if !matches!(advice as u32, MADV_DONTNEED | MADV_FREE) {
        return Ok(0);
    }
    let space = space();
    for v in space.vmas[overlapping(&space.vmas, addr, end)].iter().filter(|v| !v.shared()) {
        arch::unmap(space.pml4, v.start.max(addr), v.end.min(end), &mut frame::release);
    }
    Ok(0)
}

/// /proc/self/maps's lines: each mapping, its permissions, and its file.
pub fn maps() -> Vec<u8> {
    let mut out = Vec::new();
    for v in &space().vmas {
        let bit = |b: u32, c: char| if v.prot & b != 0 { c } else { '-' };
        let (r, w, x) = (bit(PROT_READ, 'r'), bit(PROT_WRITE, 'w'), bit(PROT_EXEC, 'x'));
        let (off, ino, path) = match &v.file {
            // Shared anonymous memory's file has no parent, and Linux names
            // it so (as is, here, a file whose directory is gone).
            Some(f) if Rc::ptr_eq(&crate::fs::parent(&f.node), &f.node) => {
                (f.offset, f.node.borrow().ino, b"/dev/zero (deleted)".to_vec())
            }
            Some(f) => (f.offset, f.node.borrow().ino, crate::fs::path_of(&f.node)),
            None if v.end == STACK_TOP => (0, 0, b"[stack]".to_vec()),
            None => (0, 0, Vec::new()),
        };
        let s = if v.shared() { 's' } else { 'p' };
        let (start, end) = (v.start, v.end);
        let line = alloc::format!("{start:x}-{end:x} {r}{w}{x}{s} {off:08x} 00:00 {ino} ");
        out.extend(line.bytes().chain(path).chain(*b"\n"));
    }
    out
}

/// Which pages of [addr, addr + len) are in memory, a byte each in `vec`;
/// ENOMEM if any isn't mapped (GNU grep finds the stack's end so).
pub fn mincore(addr: u64, len: u64, vec: u64) -> Result<u64> {
    let end = page_end(addr, len)?;
    let space = space();
    let pages = || (addr..end).step_by(PAGE as usize);
    let mapped = |p: u64| vma_at(&space.vmas, p).is_some();
    if !pages().all(mapped) {
        return Err(ENOMEM);
    }
    let out = user::bytes_mut(vec, ((end - addr) / PAGE) as usize)?;
    for (b, page) in out.iter_mut().zip(pages()) {
        *b = arch::translate(space.pml4, page).is_some() as u8;
    }
    Ok(0)
}

pub fn munmap(addr: u64, len: u64) -> Result<u64> {
    unmap(addr, page_end(addr, len)?);
    Ok(0)
}

/// The end of [addr, addr + len) in whole pages; `addr` must start one.
fn page_end(addr: u64, len: u64) -> Result<u64> {
    if !addr.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    Ok(addr.saturating_add(len.next_multiple_of(PAGE)))
}

/// Shrink a mapping, grow it in place, or move it elsewhere if allowed;
/// its pages move with it (glibc's realloc of large blocks).
pub fn mremap(old: u64, old_len: u64, new_len: u64, flags: u64) -> Result<u64> {
    let (old_len, new_len) = (old_len.next_multiple_of(PAGE), new_len.next_multiple_of(PAGE));
    // A length of 0 copies a shared mapping on Linux; nothing needs it.
    if !old.is_multiple_of(PAGE) || old_len == 0 || new_len == 0 {
        return Err(EINVAL);
    }
    let old_end = old + old_len;
    let space = space();
    let i = space.vmas.partition_point(|v| v.end <= old);
    let v = space.vmas.get(i).filter(|v| v.start <= old && old_end <= v.end).ok_or(EFAULT)?;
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
    let i = space.vmas.partition_point(|v| v.start < old);
    let mut v = space.vmas.remove(i);
    let pages = arch::pages(space.pml4, old, old_end);
    arch::unmap(space.pml4, old, old_end, &mut |_| {}); // the frames move, not free
    for (addr, frame) in pages {
        arch::map(space.pml4, new + (addr - old), frame, page_prot(&v, frame));
    }
    (v.start, v.end) = (new, new + new_len);
    insert(v.start, v.end, v.prot, v.file);
    Ok(new)
}

pub fn mprotect(addr: u64, len: u64, prot: u64) -> Result<u64> {
    let end = page_end(addr, len)?;
    split(addr);
    split(end);
    let space = space();
    let range = overlapping(&space.vmas, addr, end);
    for v in &mut space.vmas[range] {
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
    if !v.shared() && frame::needs_copy(frame) { v.prot & !PROT_WRITE } else { v.prot }
}

/// Nothing is mapped in [start, end), and it is below the mmap area's top.
fn is_free(start: u64, end: u64) -> bool {
    let vmas = &space().vmas;
    end <= MMAP_TOP && overlapping(vmas, start, end).is_empty()
}

/// Map [start, end) from a file, or zeroed (the ELF loader).
pub fn map_fixed(start: u64, end: u64, prot: u32, file: Option<FileMap>) {
    unmap(start, end);
    insert(start, end, prot, file);
}

/// The brk heap starts at `end`, after the program.
pub fn set_brk(end: u64) {
    let mm = space();
    mm.brk_start = end.next_multiple_of(PAGE);
    mm.brk = mm.brk_start;
}

pub fn brk(addr: u64) -> Result<u64> {
    let mm = space();
    let (old, new) = (mm.brk.next_multiple_of(PAGE), addr.next_multiple_of(PAGE));
    if addr >= mm.brk_start && (new <= old || is_free(old, new)) {
        if new > old {
            insert(old, new, RW, None);
        } else {
            unmap(new, old);
        }
        mm.brk = addr;
    }
    Ok(mm.brk) // on failure, Linux returns the old break
}

pub mod user {
    //! The program's memory, as syscalls read and write it: bytes and strings at
    //! the addresses it passes, and values written back. Each address is
    //! checked against the mappings first (`mm::accessible`): one that isn't
    //! mapped for the access is EFAULT, as on Linux, before the syscall has
    //! done anything with it. The kernel then uses the memory in place.

    use crate::Result;
    use core::slice;
    use linux_raw_sys::errno::*;
    use linux_raw_sys::general::{PATH_MAX, iovec};

    /// EFAULT unless [addr, addr + len) is mapped for the access.
    fn check(addr: u64, len: usize, write: bool) -> Result<()> {
        let mapped = crate::mm::accessible(addr, len as u64, write);
        if mapped == len as u64 { Ok(()) } else { Err(EFAULT) }
    }

    /// [addr, addr + len), already checked (an empty range may come with a
    /// NULL pointer).
    fn memory(addr: u64, len: usize) -> &'static mut [u8] {
        if len == 0 { &mut [] } else { unsafe { slice::from_raw_parts_mut(addr as *mut u8, len) } }
    }

    /// The program's memory, at an address it passed us.
    pub fn bytes(addr: u64, len: usize) -> Result<&'static [u8]> {
        check(addr, len, false)?;
        Ok(memory(addr, len))
    }

    pub fn bytes_mut(addr: u64, len: usize) -> Result<&'static mut [u8]> {
        check(addr, len, true)?;
        Ok(memory(addr, len))
    }

    /// Write `values` at `addr`, unless it is NULL.
    pub fn write_u64s(addr: u64, values: &[u64]) -> Result<()> {
        if addr != 0 {
            write_struct(addr, values)?;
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
    /// `addr`, as `write_struct` writes one.
    pub fn read_struct<T>(addr: u64) -> Result<T> {
        check(addr, size_of::<T>(), false)?;
        Ok(unsafe { (addr as *const T).read_unaligned() })
    }

    /// Each of `count` struct iovecs (a buffer's address and length) at `addr`.
    pub fn iovecs(addr: u64, count: usize) -> Result<impl Iterator<Item = iovec>> {
        check(addr, count.saturating_mul(size_of::<iovec>()), false)?;
        let at = move |i| unsafe { (addr as *const iovec).add(i).read_unaligned() };
        Ok((0..count).map(at))
    }

    /// A NUL-terminated path from the program.
    pub fn path(addr: u64) -> Result<&'static [u8]> {
        cstr(addr, PATH_MAX as usize, ENAMETOOLONG)
    }

    /// A NUL-terminated string from the program, `too_long` past `max` bytes.
    /// Reads only up to the NUL, since the bytes after it may not be mapped.
    pub fn cstr(addr: u64, max: usize, too_long: u32) -> Result<&'static [u8]> {
        let mapped = memory(addr, crate::mm::accessible(addr, max as u64, false) as usize);
        match mapped.iter().position(|&b| b == 0) {
            Some(len) => Ok(&mapped[..len]),
            None if mapped.len() < max => Err(EFAULT),
            None => Err(too_long),
        }
    }
}
