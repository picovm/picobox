//! The program's memory: virtual memory areas (VMAs) in its own page
//! tables, with pages allocated on first touch. Physical RAM:
//!
//! ```text
//! 0 .. HEAP_START   boot page tables, the kernel and its stack, the boot block
//! HEAP_START        the kernel heap, HEAP_SIZE bytes
//! FRAMES ..         page frames for programs and page tables
//! ```
//!
//! The program has the lower half: a program linked at a fixed address
//! (ET_EXEC) lives there, a position-independent one at PIE_BASE, with the
//! brk heap after it; mmap grows down from below the stack.

use crate::fs::{Kind, NodeRef};
use crate::{Global, Result, arch, phys};
use alloc::vec;
use alloc::vec::Vec;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

pub const PAGE: u64 = 4096;
pub const HEAP_START: u64 = 16 << 20;
pub const HEAP_SIZE: u64 = 64 << 20;
const FRAMES: u64 = HEAP_START + HEAP_SIZE;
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
    /// A private file mapping: the file, and the offset of `start` in it.
    file: Option<(NodeRef, u64)>,
}

/// A process's address space.
pub struct Space {
    pml4: u64,
    /// Sorted, non-overlapping.
    vmas: Vec<Vma>,
    brk_start: u64,
    brk: u64,
}

/// The running process's address space; other processes keep theirs.
static SPACE: Global<Space> = Global::new(Space::EMPTY);
/// Free page frames; LIFO, so addresses are the same every run.
static FREE: Global<Vec<u64>> = Global::new(Vec::new());

pub fn init() {
    *FREE.get() = (FRAMES / PAGE..worldline_abi::RAM_SIZE / PAGE)
        .rev()
        .map(|n| n * PAGE)
        .collect();
    *SPACE.get() = Space::new();
    arch::activate(SPACE.get().pml4);
}

impl Space {
    /// Stands in for the running process's space in its process slot.
    pub const EMPTY: Space = Space {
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
        };
        Space {
            pml4: arch::new_page_table(),
            vmas: vec![stack],
            brk_start: 0,
            brk: 0,
        }
    }

    /// Free its pages (not its page tables, which leak for now).
    fn free(&mut self) {
        for v in &self.vmas {
            for page in (v.start..v.end).step_by(PAGE as usize) {
                if let Some(frame) = arch::unmap(self.pml4, page) {
                    FREE.get().push(frame);
                }
            }
        }
        self.vmas.clear();
    }
}

/// Exchange the running process's space with `other`, switching page
/// tables.
pub fn swap(other: &mut Space) {
    core::mem::swap(SPACE.get(), other);
    if SPACE.get().pml4 != 0 {
        arch::activate(SPACE.get().pml4);
    }
}

/// A copy of the running process's space, for fork. Touched pages are
/// copied now (copy-on-write would share them until written).
pub fn fork() -> Space {
    let cur = SPACE.get();
    let new = Space {
        pml4: arch::new_page_table(),
        vmas: cur.vmas.clone(),
        ..*cur
    };
    for v in &cur.vmas {
        for page in (v.start..v.end).step_by(PAGE as usize) {
            if let Some(frame) = arch::frame(cur.pml4, page) {
                let copy = alloc_frame();
                unsafe { phys(copy).copy_from_nonoverlapping(phys(frame), PAGE as usize) };
                arch::map(new.pml4, page, copy, v.prot);
            }
        }
    }
    new
}

/// A fresh space for exec, freeing the old one.
pub fn reset() {
    let mut old = core::mem::replace(SPACE.get(), Space::new());
    old.free();
    arch::activate(SPACE.get().pml4);
}

/// Free the running process's space, at exit.
pub fn exit() {
    let mut old = core::mem::replace(SPACE.get(), Space::EMPTY);
    old.free();
}

/// Write to another process's memory (for clone's CLONE_CHILD_SETTID).
pub fn poke(space: &Space, addr: u64, bytes: &[u8]) {
    for (i, b) in bytes.iter().enumerate() {
        let a = addr + i as u64;
        if let Some(frame) = arch::frame(space.pml4, a & !(PAGE - 1)) {
            unsafe { *phys(frame + (a & (PAGE - 1))) = *b };
        }
    }
}

/// A zeroed page frame. Running out panics (there is no OOM killer).
pub fn alloc_frame() -> u64 {
    let frame = FREE.get().pop().expect("out of memory");
    unsafe { phys(frame).write_bytes(0, PAGE as usize) };
    frame
}

fn insert(start: u64, end: u64, prot: u32, file: Option<(NodeRef, u64)>) {
    let vmas = &mut SPACE.get().vmas;
    let i = vmas.partition_point(|v| v.start < start);
    vmas.insert(
        i,
        Vma {
            start,
            end,
            prot,
            file,
        },
    );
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
            end: v.end,
            prot: v.prot,
            file,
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
        for page in (v.start..v.end).step_by(PAGE as usize) {
            if let Some(frame) = arch::unmap(space.pml4, page) {
                FREE.get().push(frame);
            }
        }
    }
}

/// The page tables follow VMAs lazily: the first touch of a page faults
/// here. Returns false if the access is not allowed.
pub fn page_fault(addr: u64, write: bool) -> bool {
    let space = SPACE.get();
    let Some(v) = space.vmas.iter().find(|v| v.start <= addr && addr < v.end) else {
        return false;
    };
    let page = addr & !(PAGE - 1);
    let allowed = if write {
        PROT_WRITE
    } else {
        PROT_READ | PROT_EXEC
    };
    if v.prot & allowed == 0 || arch::frame(space.pml4, page).is_some() {
        return false;
    }
    let frame = alloc_frame();
    if let Some((node, off)) = &v.file
        && let Kind::File(data) = &node.borrow().kind
    {
        let data = data.bytes();
        let from = ((off + page - v.start) as usize).min(data.len());
        let n = (data.len() - from).min(PAGE as usize);
        unsafe { phys(frame).copy_from_nonoverlapping(data[from..].as_ptr(), n) };
    }
    arch::map(space.pml4, page, frame, v.prot);
    true
}

pub fn mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> Result<u64> {
    let flags = flags as u32;
    if len == 0 || !addr.is_multiple_of(PAGE) || !off.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    let len = len.checked_next_multiple_of(PAGE).ok_or(ENOMEM)?;
    // Private or not, a file mapping is a snapshot: nothing else writes
    // files while we run, and shared writes to files are not supported.
    let file = match flags & MAP_ANONYMOUS {
        0 => Some((crate::file::node(fd)?, off)),
        _ => None,
    };
    let start = if flags & MAP_FIXED != 0 {
        addr.checked_add(len)
            .filter(|&e| e <= USER_END)
            .ok_or(EINVAL)?;
        unmap(addr, addr + len);
        addr
    } else {
        find_gap(len)?
    };
    insert(start, start + len, prot as u32, file);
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

pub fn munmap(addr: u64, len: u64) -> Result<u64> {
    if !addr.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    unmap(addr, addr.saturating_add(len.next_multiple_of(PAGE)));
    Ok(0)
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
        v.prot = prot as u32;
        for page in (v.start..v.end).step_by(PAGE as usize) {
            arch::protect(space.pml4, page, v.prot);
        }
    }
    Ok(0)
}

/// Map [start, end) read-write, for the ELF loader.
pub fn map_fixed(start: u64, end: u64) {
    unmap(start, end);
    insert(start, end, RW, None);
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
    let fits = || !mm.vmas.iter().any(|v| v.start < new && old < v.end);
    if addr >= mm.brk_start && new <= MMAP_TOP && (new <= old || fits()) {
        if new > old {
            insert(old, new, RW, None);
        } else {
            unmap(new, old);
        }
        mm.brk = addr;
    }
    Ok(mm.brk) // on failure, Linux returns the old break
}
