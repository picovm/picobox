//! A process's virtual memory: virtual memory areas (VMAs) in its own
//! page tables, with pages allocated on first touch, shared copy-on-write
//! after fork, and image pages mapped in place. The program has the lower
//! half: one linked at a fixed address (ET_EXEC) lives there, a
//! position-independent one at PIE_BASE, with the brk heap after it; mmap
//! grows down from below the stack. Syscalls reach the program's memory
//! through uaccess.rs.
//!
//! Sections, in order:
//! - Address spaces and VMAs: `Mm`, `Map`, fork, exec's new space, the VMA
//!   list.
//! - The mapping syscalls: `brk`, `mmap`, `munmap`, `mremap`, `mprotect`,
//!   `madvise`, `mincore`.
//! - System V shared memory: `shmget`, `shmat`, `shmdt`, `shmctl`.
//! - Page faults.

use crate::frame;
use crate::fs::{Body, VnodeRef, new_owned, new_vnode};
use crate::{Result, Unchecked, paging, uaccess};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::ops::Range;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::PAGE_SIZE;
use picobox_image::meta::Perm;

// ## Address spaces and VMAs

/// Where Linux puts it without address randomization.
pub const PIE_BASE: u64 = 0x5555_5555_4000;
/// Linux's highest user address plus one, less a guard page.
pub const TASK_SIZE_MAX: u64 = (1 << 47) - PAGE_SIZE;
/// The stack's top is the end of user space, as Linux's x86-64 STACK_TOP.
pub const STACK_TOP: u64 = TASK_SIZE_MAX;
pub const STACK_SIZE: u64 = 8 << 20;
pub const MMAP_TOP: u64 = STACK_TOP - STACK_SIZE;
const RW: u32 = PROT_READ | PROT_WRITE;

#[derive(Clone)]
pub(crate) struct Vma {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) prot: u32,
    pub(crate) map: Map,
}

/// What a VMA maps: a file through its vnode, at `offset` in it.
#[derive(Clone)]
pub enum Map {
    /// Zeroed pages of its own.
    Anon,
    /// MAP_PRIVATE of a file. If the file was unchanged when it was mapped,
    /// `extent` holds its first page in the image and how many pages it has
    /// there, so that a fault finds its page by arithmetic, borrowing no
    /// vnode. The mapping keeps these even if the file changes later,
    /// unlike Linux's. With no `extent`, a fault goes through the vnode.
    Private { vnode: VnodeRef, offset: u64, extent: Option<(u32, u32)> },
    /// MAP_SHARED: it maps the file's own frames (`fs::Pages`), so the
    /// mappings, read(), and write() all see one another's changes at once.
    /// `may_write` is false for a file open only to read, so the mapping
    /// can't be made writable (EACCES).
    Shared { vnode: VnodeRef, offset: u64, may_write: bool },
}

impl Map {
    pub fn private(vnode: VnodeRef, offset: u64) -> Map {
        let extent = vnode.borrow().image_extent();
        Map::Private { vnode, offset, extent }
    }

    pub fn is_shared(&self) -> bool {
        matches!(self, Map::Shared { .. })
    }
}

// A fork, a split, and an insert copy VMAs, so their size has a ceiling.
const _: () = assert!(size_of::<Vma>() <= 56);

/// An address space, shared by a process's threads and by processes made
/// with CLONE_VM (vfork, posix_spawn), each holding an `Rc` of it.
pub struct Mm {
    pub(crate) pml4: u64,
    /// Its program's file and where exec found it (/proc/self/exe), and
    /// its arguments (/proc/<pid>/cmdline), shared by a fork's copy.
    pub(crate) exe: Rc<crate::fs::Program>,
    pub(crate) argv: Rc<Vec<Vec<u8>>>,
    /// Sorted, non-overlapping.
    pub(crate) vmas: Vec<Vma>,
    start_brk: u64,
    brk: u64,
}

/// The running process's space.
pub(crate) fn mm() -> &'static mut Mm {
    crate::task::mm_slot().as_ref().unwrap().get()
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
pub fn fork() -> Rc<Unchecked<Mm>> {
    let cur = mm();
    let new = Mm {
        pml4: paging::new_page_table(),
        exe: cur.exe.clone(),
        argv: cur.argv.clone(),
        vmas: cur.vmas.clone(),
        start_brk: cur.start_brk,
        brk: cur.brk,
    };
    for vma in &cur.vmas {
        paging::share_pages(cur.pml4, new.pml4, vma.start, vma.end, vma.map.is_shared());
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
    *crate::task::mm_slot() = Some(Rc::new(Unchecked::new(new)));
}

// The changes to the VMA list. They work on the space the syscall already
// holds, so none of them takes `mm()` again while its caller holds it
// (`Unchecked`'s rule).
impl Mm {
    /// Map [start, end), joined to the VMAs beside it where `can_join` says.
    fn insert(&mut self, start: u64, end: u64, prot: u32, map: Map) {
        let at = self.vmas.partition_point(|other| other.start < start);
        self.vmas.insert(at, Vma { start, end, prot, map });
        self.join(at..at + 1);
    }

    /// Join each VMA in `range` to its neighbours where `can_join` says, once
    /// mprotect has changed their protection.
    fn join(&mut self, range: Range<usize>) {
        let vmas = &mut self.vmas;
        // Look at each pair (i - 1, i) from the top edge down, so that a
        // removal moves none of the pairs still to look at.
        let uppers = range.start.max(1)..(range.end + 1).min(vmas.len());
        for i in uppers.rev() {
            if can_join(&vmas[i - 1], &vmas[i]) {
                vmas[i - 1].end = vmas.remove(i).end;
            }
        }
    }

    /// Make `start` and `end` VMA boundaries.
    fn split(&mut self, start: u64, end: u64) {
        let vmas = &mut self.vmas;
        for addr in [start, end] {
            let at = vmas.partition_point(|vma| vma.end <= addr);
            if vmas.get(at).is_some_and(|vma| vma.start < addr) {
                let mut tail = Vma { start: addr, ..vmas[at].clone() };
                if let Map::Private { offset, .. } | Map::Shared { offset, .. } = &mut tail.map {
                    *offset += addr - vmas[at].start;
                }
                vmas[at].end = addr;
                vmas.insert(at + 1, tail);
            }
        }
    }

    /// Unmap [start, end) and free its pages.
    fn unmap(&mut self, start: u64, end: u64) {
        self.split(start, end);
        let gone = overlapping(&self.vmas, start, end);
        for vma in self.vmas.drain(gone) {
            paging::unmap(self.pml4, vma.start, vma.end, &mut |_, frame| frame::release(frame));
        }
    }

    /// The highest free range of `len` bytes below the stack.
    fn find_gap(&self, len: u64) -> Result<u64> {
        let mut top = MMAP_TOP;
        for vma in self.vmas.iter().rev() {
            if vma.start >= top {
                continue;
            }
            if vma.end + len <= top {
                break;
            }
            top = vma.start;
        }
        top.checked_sub(len).filter(|&s| s >= self.brk).ok_or(ENOMEM)
    }

    /// Nothing is mapped in [start, end), and it is below the mmap area's top.
    fn is_free(&self, start: u64, end: u64) -> bool {
        end <= MMAP_TOP && overlapping(&self.vmas, start, end).is_empty()
    }
}

/// Whether `upper` continues `lower` as one VMA: they touch, both are
/// anonymous, and they have one protection, as in Linux's merge. Joining
/// keeps the list (which find_gap walks on every mmap) from growing with
/// each malloc'd block. The stack, just above the mmap area, is never
/// joined, because glibc looks for it in /proc/self/maps.
fn can_join(lower: &Vma, upper: &Vma) -> bool {
    let anon = matches!((&lower.map, &upper.map), (Map::Anon, Map::Anon));
    let touching = lower.end == upper.start;
    anon && touching && lower.prot == upper.prot && upper.end != STACK_TOP
}

/// The indices of the VMAs overlapping [start, end).
fn overlapping(vmas: &[Vma], start: u64, end: u64) -> Range<usize> {
    vmas.partition_point(|vma| vma.end <= start)..vmas.partition_point(|vma| vma.start < end)
}

/// The mapping `addr` is in.
fn vma_at(vmas: &[Vma], addr: u64) -> Option<&Vma> {
    let at = vmas.partition_point(|vma| vma.end <= addr);
    vmas.get(at).filter(|vma| vma.start <= addr)
}

/// Whether the `len` bytes from `addr` are covered by VMAs with no gap,
/// each allowing any of `prot`'s bits (0 accepts any mapping). This is
/// where a page fault would map the pages.
fn is_covered(addr: u64, len: u64, prot: u32) -> bool {
    let vmas = &mm().vmas;
    let end = addr.saturating_add(len);
    let mut at = addr;
    while at < end {
        match vma_at(vmas, at) {
            Some(vma) if prot == 0 || vma.prot & prot != 0 => at = vma.end,
            _ => return false,
        }
    }
    true
}

// ## The mapping syscalls

pub fn brk(addr: u64) -> u64 {
    let mm = mm();
    let old = mm.brk.next_multiple_of(PAGE_SIZE);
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
    mm.brk // on failure, Linux returns the old break
}

pub fn mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> Result<u64> {
    let flags = flags as u32;
    if len == 0 || !addr.is_multiple_of(PAGE_SIZE) || !off.is_multiple_of(PAGE_SIZE) {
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
    let at = mm.vmas.partition_point(|vma| vma.end <= old);
    // The range must lie inside one mapping.
    let Some(vma) = mm.vmas.get(at).filter(|v| v.start <= old && old_end <= v.end) else {
        return Err(EFAULT);
    };
    if new_len <= old_len {
        mm.unmap(old + new_len, old_end);
        return Ok(old);
    }
    if vma.end == old_end && mm.is_free(old_end, old + new_len) {
        mm.vmas[at].end = old + new_len;
        return Ok(old);
    }
    if flags as u32 & MREMAP_MAYMOVE == 0 {
        return Err(ENOMEM);
    }
    let new = mm.find_gap(new_len)?;
    mm.split(old, old_end);
    let at = mm.vmas.partition_point(|vma| vma.start < old);
    let mut moved = mm.vmas.remove(at);
    paging::move_pages(mm.pml4, old, old_end, new, &|frame| page_prot(&moved, frame));
    moved.start = new;
    moved.end = new + new_len;
    mm.insert(moved.start, moved.end, moved.prot, moved.map);
    Ok(new)
}

pub fn mprotect(addr: u64, len: u64, prot: u64) -> Result<u64> {
    let end = page_end(addr, len)?;
    let mm = mm();
    let vmas = &mm.vmas[overlapping(&mm.vmas, addr, end)];
    let read_only = |vma: &Vma| matches!(vma.map, Map::Shared { may_write: false, .. });
    if prot as u32 & PROT_WRITE != 0 && vmas.iter().any(read_only) {
        return Err(EACCES);
    }
    mm.split(addr, end);
    let range = overlapping(&mm.vmas, addr, end);
    for vma in &mut mm.vmas[range.clone()] {
        vma.prot = prot as u32;
        paging::protect_range(mm.pml4, vma.start, vma.end, &|frame| page_prot(vma, frame));
    }
    mm.join(range);
    Ok(0)
}

/// MADV_DONTNEED (and MADV_FREE) drops the range's pages, so a private
/// mapping's next touch reads zeros, or the file, again (allocators count
/// on it). A shared mapping's pages are the file's, so they stay. Other
/// advice is only advice.
pub fn madvise(addr: u64, len: u64, advice: u64) -> Result<u64> {
    let end = page_end(addr, len)?;
    if !matches!(advice as u32, MADV_DONTNEED | MADV_FREE) {
        return Ok(0);
    }
    let mm = mm();
    let range = overlapping(&mm.vmas, addr, end);
    for vma in mm.vmas[range].iter().filter(|vma| !vma.map.is_shared()) {
        let (start, end) = (vma.start.max(addr), vma.end.min(end));
        paging::unmap(mm.pml4, start, end, &mut |_, frame| frame::release(frame));
    }
    Ok(0)
}

/// Which pages of [addr, addr + len) are in memory, a byte each in `vec`;
/// ENOMEM if any isn't mapped (GNU grep finds the stack's end this way).
pub fn mincore(addr: u64, len: u64, vec: u64) -> Result<u64> {
    let end = page_end(addr, len)?;
    if !is_covered(addr, end - addr, 0) {
        return Err(ENOMEM);
    }
    // Check that the vector is writable throughout before writing a byte,
    // because a fault part way would be absorbed, and the loop would go on
    // over every page.
    let n = (end - addr) / PAGE_SIZE;
    if !is_covered(vec, n, PROT_WRITE) {
        return Err(EFAULT);
    }
    let out = uaccess::bytes_mut(vec, n as usize)?;
    let pages = (addr..end).step_by(PAGE_SIZE as usize);
    for (b, page) in out.iter_mut().zip(pages) {
        // The space isn't held across the write, because a fault there takes
        // it.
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
    mm.start_brk = end.next_multiple_of(PAGE_SIZE);
    mm.brk = mm.start_brk;
}

/// The end of [addr, addr + len) in whole pages; `addr` must start one,
/// and the end be in the program's half.
fn page_end(addr: u64, len: u64) -> Result<u64> {
    let end = len.checked_next_multiple_of(PAGE_SIZE).and_then(|l| addr.checked_add(l));
    end.filter(|&e| addr.is_multiple_of(PAGE_SIZE) && e <= TASK_SIZE_MAX).ok_or(EINVAL)
}

/// The protection for a mapped frame. A frame mapped more than once stays
/// read-only, so that a write copies it first, unless the mapping is
/// shared. An image frame always stays read-only (a write through a shared
/// mapping copies its file to RAM).
fn page_prot(vma: &Vma, frame: u64) -> u32 {
    let read_only =
        frame::is_in_image(frame) || (!vma.map.is_shared() && frame::has_other_holders(frame));
    if read_only { vma.prot & !PROT_WRITE } else { vma.prot }
}

// ## System V shared memory

const IPC_PRIVATE: u64 = 0;
const IPC_CREAT: u32 = 0o1000;
const IPC_EXCL: u32 = 0o2000;
const IPC_RMID: u32 = 0;
const IPC_STAT: u32 = 2;
const SHM_RDONLY: u32 = 0o10000;

/// A segment (shmget): a file no directory holds, as shared anonymous
/// memory is, which each shmat maps (X's MIT-SHM: Xvfb, x11vnc). Its id is
/// its vnode's number, and its size, owner, and mode the file's. Each VMA
/// mapping it holds the vnode once, so its `Rc` counts the attachments, as
/// Linux counts a segment's VMAs.
struct Segment {
    vnode: VnodeRef,
    /// By IPC_RMID: it goes once nothing has it attached.
    removed: bool,
}

/// x86-64's `struct shmid64_ds`, for IPC_STAT: Xvfb attaches a client's
/// segment only if its owner and mode allow the client. Its key
/// (IPC_PRIVATE's, the only one), times, and pids are 0.
#[derive(Default)]
#[repr(C)]
struct ShmidDs {
    perm: [u32; 8], // key, uid, gid, cuid, cgid, mode, seq, padding
    unused1: [u64; 2],
    segsz: u64,
    times_and_pids: [u64; 4],
    nattch: u64,
    unused2: [u64; 2],
}

static SEGMENTS: Unchecked<Vec<Segment>> = Unchecked::new(Vec::new());

/// The segments, less those removed and no longer attached. A removed
/// segment's pages so stay until the next shm call.
fn live_segments() -> &'static mut Vec<Segment> {
    let list = SEGMENTS.get();
    list.retain(|s| !s.removed || Rc::strong_count(&s.vnode) > 1); // past the table's
    list
}

fn segment(id: u64) -> Result<&'static mut Segment> {
    live_segments().iter_mut().find(|s| s.vnode.borrow().ino == id).ok_or(EINVAL)
}

/// A new segment: IPC_PRIVATE's alone, as X's MIT-SHM makes them.
/// Permissions aren't checked: one guest's processes aren't kept apart.
pub fn shmget(key: u64, size: u64, flags: u64) -> Result<u64> {
    let flags = flags as u32;
    if key != IPC_PRIVATE {
        return Err(missing!(ENOSYS, "shmget's key {key:#x}"));
    }
    if flags & !(IPC_CREAT | IPC_EXCL | 0o777) != 0 {
        missing!("shmget flags {flags:#o} (ignored)");
    }
    if size == 0 || page_end(0, size).is_err() {
        return Err(EINVAL);
    }
    let cred = &crate::task::process().cred;
    let perm = Perm { mode: S_IFREG | flags & 0o777, uid: cred.euid, gid: cred.egid };
    let vnode = new_owned(perm, Body::EMPTY_FILE);
    vnode.borrow_mut().truncate(size)?;
    let id = vnode.borrow().ino;
    live_segments().push(Segment { vnode, removed: false });
    Ok(id)
}

/// Maps the whole segment where mmap would.
pub fn shmat(id: u64, addr: u64, flags: u64) -> Result<u64> {
    let flags = flags as u32;
    if addr != 0 || flags & !SHM_RDONLY != 0 {
        return Err(missing!(EINVAL, "shmat at {addr:#x} or with flags {flags:#o}"));
    }
    let vnode = segment(id)?.vnode.clone();
    let len = page_end(0, vnode.borrow().stat.size)?;
    let may_write = flags & SHM_RDONLY == 0;
    let prot = if may_write { RW } else { PROT_READ };
    let mm = mm();
    let start = mm.find_gap(len)?;
    mm.insert(start, start + len, prot, Map::Shared { vnode, offset: 0, may_write });
    Ok(start)
}

/// munmap of the segment's length from `addr`, where shmat attached one,
/// whatever was mapped over it since (Linux unmaps only the segment's
/// VMAs there).
pub fn shmdt(addr: u64) -> Result<u64> {
    let Some(Vma { start, map: Map::Shared { vnode, offset: 0, .. }, .. }) =
        vma_at(&mm().vmas, addr)
    else {
        return Err(EINVAL);
    };
    let is_segment = live_segments().iter().any(|s| Rc::ptr_eq(&s.vnode, vnode));
    if *start != addr || !is_segment {
        return Err(EINVAL);
    }
    let size = vnode.borrow().stat.size;
    munmap(addr, size)
}

/// IPC_RMID and IPC_STAT.
pub fn shmctl(id: u64, cmd: u64, buf: u64) -> Result<u64> {
    let s = segment(id)?;
    match cmd as u32 {
        IPC_RMID => {
            s.removed = true;
            live_segments(); // gone now if nothing has it attached
            Ok(0)
        }
        IPC_STAT => {
            // Copied out first: `buf` may be in the segment, whose fault
            // borrows the vnode.
            let (Perm { mode, uid, gid }, segsz) = {
                let vnode = s.vnode.borrow();
                (vnode.perm(), vnode.stat.size)
            };
            let perm = [0, uid, gid, uid, gid, mode & 0o777, 0, 0];
            let nattch = Rc::strong_count(&s.vnode) as u64 - 1; // less the table's
            let ds = ShmidDs { perm, segsz, nattch, ..Default::default() };
            uaccess::write_struct(buf, &ds).map(|_| 0)
        }
        cmd => Err(missing!(EINVAL, "shmctl command {cmd}")),
    }
}

// ## Page faults

/// Why a page can't be mapped at a fault: no mapping allows the access
/// (SIGSEGV's), a shared mapping's file page can't be made (SIGBUS's), or
/// RAM can't hold the page (`page_frame`).
#[derive(PartialEq)]
pub enum Fault {
    Segv,
    Bus,
    OutOfMemory,
}

/// The page tables follow the VMAs lazily: the first touch of a page faults
/// here. Returns why it can't be mapped, if it can't.
pub fn page_fault(addr: u64, write: bool) -> core::result::Result<(), Fault> {
    let mm = mm();
    let Some(vma) = vma_at(&mm.vmas, addr) else { return Err(Fault::Segv) };
    let page = frame::page_start(addr);
    // Any of these bits permits the access (a read of an execute-only page
    // goes ahead, as on x86).
    let needed = if write { PROT_WRITE } else { PROT_READ | PROT_EXEC };
    if vma.prot & needed == 0 {
        return Err(Fault::Segv);
    }
    let leaf = paging::leaf_table(mm.pml4, page).ok_or(Fault::OutOfMemory)?;
    let e = paging::entry_in(leaf, page);
    if let Some(frame) = paging::entry_frame(*e) {
        // Already mapped, so this is a write to a read-only page: a copy on
        // write, a page to make writable (a shared mapping's, or one no
        // longer shared), or a shared mapping's image page, whose file is
        // copied to RAM below.
        if !write {
            return Err(Fault::Segv);
        }
        if !vma.map.is_shared() && frame::has_other_holders(frame) {
            let copy = page_frame(false)?;
            frame::bytes(copy).copy_from_slice(frame::bytes(frame));
            paging::set_entry(e, page, copy, vma.prot);
            frame::release(frame);
            return Ok(());
        }
        if !frame::is_in_image(frame) {
            paging::set_entry(e, page, frame, vma.prot);
            return Ok(());
        }
        // A shared mapping's image frame, which is never released. It is
        // unmapped so that if the copy to RAM fails (SIGBUS), no entry to the
        // page is left.
        paging::clear_entry(e, page);
    }
    match &vma.map {
        Map::Private { offset, extent: Some((first_page, image_pages)), .. } => {
            let image = |index| {
                (index < *image_pages as u64).then(|| frame::image_page(*first_page, index))
            };
            match image((offset + page - vma.start) / PAGE_SIZE) {
                Some(_) if !write => map_around(leaf, page, vma, *offset, image),
                src => {
                    let frame = page_frame(src.is_none())?;
                    if let Some(src) = src {
                        frame::bytes(frame).copy_from_slice(frame::bytes(src));
                    }
                    paging::set_entry(e, page, frame, vma.prot);
                }
            }
        }
        Map::Private { vnode, offset, .. } | Map::Shared { vnode, offset, .. } => {
            let mut vnode = vnode.borrow_mut();
            let at = offset + page - vma.start;
            let index = at / PAGE_SIZE;
            let held = vnode.page(index);
            let in_image = held.is_some_and(frame::is_in_image);
            // A read of an image page in a shared mapping maps it read-only;
            // a write then copies the file to RAM (I1), as a read past such a
            // file's end does (SIGBUS on Linux).
            if vma.map.is_shared() && (write || !in_image) {
                // None where RAM can't hold it: the process gets SIGBUS, as
                // on Linux past a file's end, and the environment goes on.
                let frame = vnode.page_for_write(index).ok_or(Fault::Bus)?;
                frame::hold(frame);
                paging::set_entry(e, page, frame, vma.prot);
            } else if !write && held.is_none() && at < vnode.stat.size {
                // A private read of a hole: the file's page, made now and
                // mapped in place, so a later write through a shared mapping
                // shows here, as on Linux (Wine's session memory). A file in
                // the image has every page, so this copies nothing to RAM.
                vnode.page_for_write(index).ok_or(Fault::Bus)?;
            } else if write || held.is_none() {
                let frame = page_frame(true)?;
                vnode.read(at, frame::bytes(frame));
                paging::set_entry(e, page, frame, vma.prot);
                return Ok(());
            }
            // A read maps the file's page in place, read-only, with the pages
            // around it that the file has and that aren't mapped yet. A write
            // then faults (above).
            if !write {
                map_around(leaf, page, vma, *offset, vnode.pages());
            }
        }
        Map::Anon => paging::set_entry(e, page, page_frame(true)?, vma.prot),
    }
    Ok(())
}

/// A frame for a program's page, zeroed if `zero`. With RAM all used, the
/// process that faulted ends, as SIGKILL ends it. No victim is looked for,
/// so a hog that is asleep lives on and a newcomer touching a page dies.
fn page_frame(zero: bool) -> core::result::Result<u64, Fault> {
    frame::try_alloc(frame::Lifetime::Program, zero).ok_or(Fault::OutOfMemory)
}

/// A read fault in a file mapping maps the file's pages in this aligned
/// window around it, as Linux's fault-around does.
const FAULT_AROUND: u64 = 8 * PAGE_SIZE;

/// Map a read fault's page read-only, with the pages of the aligned window
/// around it that the file has and that aren't mapped yet. `page_of` finds
/// a page by its index in the file, where the mapping starts at `offset`.
fn map_around(
    leaf: &mut [u64; paging::ENTRIES],
    page: u64,
    vma: &Vma,
    offset: u64,
    page_of: impl Fn(u64) -> Option<u64>,
) {
    let around = page & !(FAULT_AROUND - 1);
    let pages = around.max(vma.start)..(around + FAULT_AROUND).min(vma.end);
    for p in pages.step_by(PAGE_SIZE as usize) {
        let e = paging::entry_in(leaf, p);
        if paging::entry_frame(*e).is_none()
            && let Some(frame) = page_of((offset + p - vma.start) / PAGE_SIZE)
        {
            paging::set_entry(e, p, frame, vma.prot & !PROT_WRITE);
            frame::hold(frame);
        }
    }
}

/// Where `addr` is for every process, if it is in a shared mapping and
/// mapped: its frame's physical address (a shared futex's key).
pub fn shared_phys(addr: u64) -> Option<u64> {
    let mm = mm();
    vma_at(&mm.vmas, addr).filter(|vma| vma.map.is_shared())?;
    paging::translate(mm.pml4, frame::page_start(addr)).map(|frame| frame + addr % PAGE_SIZE)
}
