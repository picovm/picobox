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

struct Vma {
    start: u64,
    end: u64,
    prot: u32,
    /// A private file mapping: the file, and the offset of `start` in it.
    file: Option<(NodeRef, u64)>,
}

struct Mm {
    /// Sorted, non-overlapping.
    vmas: Vec<Vma>,
    /// Free page frames; LIFO, so addresses are the same every run.
    free: Vec<u64>,
    brk_start: u64,
    brk: u64,
}

static MM: Global<Mm> = Global::new(Mm {
    vmas: Vec::new(),
    free: Vec::new(),
    brk_start: 0,
    brk: 0,
});

pub fn init() {
    let mm = MM.get();
    mm.free = (FRAMES / PAGE..worldline_abi::RAM_SIZE / PAGE)
        .rev()
        .map(|n| n * PAGE)
        .collect();
    arch::new_address_space(alloc_frame());
    insert(STACK_TOP - STACK_SIZE, STACK_TOP, RW, None);
}

/// A zeroed page frame. Running out panics (there is no OOM killer).
pub fn alloc_frame() -> u64 {
    let frame = MM.get().free.pop().expect("out of memory");
    unsafe { phys(frame).write_bytes(0, PAGE as usize) };
    frame
}

fn insert(start: u64, end: u64, prot: u32, file: Option<(NodeRef, u64)>) {
    let vmas = &mut MM.get().vmas;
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
    let vmas = &mut MM.get().vmas;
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
    let mm = MM.get();
    let (gone, kept) = core::mem::take(&mut mm.vmas)
        .into_iter()
        .partition(|v| start <= v.start && v.end <= end);
    mm.vmas = kept;
    for v in gone {
        for page in (v.start..v.end).step_by(PAGE as usize) {
            if let Some(frame) = arch::unmap(page) {
                mm.free.push(frame);
            }
        }
    }
}

/// The page tables follow VMAs lazily: the first touch of a page faults
/// here. Returns false if the access is not allowed.
pub fn page_fault(addr: u64, write: bool) -> bool {
    let Some(v) = MM
        .get()
        .vmas
        .iter()
        .find(|v| v.start <= addr && addr < v.end)
    else {
        return false;
    };
    let page = addr & !(PAGE - 1);
    let allowed = if write {
        PROT_WRITE
    } else {
        PROT_READ | PROT_EXEC
    };
    if v.prot & allowed == 0 || arch::is_mapped(page) {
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
    arch::map(page, frame, v.prot);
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
    let mm = MM.get();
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
    for v in MM
        .get()
        .vmas
        .iter_mut()
        .filter(|v| addr <= v.start && v.end <= end)
    {
        v.prot = prot as u32;
        for page in (v.start..v.end).step_by(PAGE as usize) {
            arch::protect(page, v.prot);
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
    let mm = MM.get();
    mm.brk_start = end.next_multiple_of(PAGE);
    mm.brk = mm.brk_start;
}

pub fn brk(addr: u64) -> Result<u64> {
    let mm = MM.get();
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
