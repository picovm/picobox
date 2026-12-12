//! Page tables: four levels of 4 KiB pages for the program; the kernel's
//! half (1 GiB pages) comes from the boot page tables.

use alloc::vec::Vec;
use core::arch::asm;
use linux_raw_sys::general::*;

const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const FRAME: u64 = 0x000f_ffff_ffff_f000;

/// A new top-level page table: the kernel's half from the boot page
/// tables, the lower half empty.
pub fn new_page_table() -> u64 {
    let pml4 = crate::frame::alloc();
    let boot = table(worldline_abi::PAGE_TABLES);
    table(pml4)[256..].copy_from_slice(&boot[256..]);
    pml4
}

pub fn activate(pml4: u64) {
    unsafe { asm!("mov cr3, {}", in(reg) pml4) };
}

fn table(phys: u64) -> &'static mut [u64; 512] {
    unsafe { &mut *crate::phys(phys).cast() }
}

/// The page table entry for `addr`, creating missing tables if `create`;
/// else only a present one.
fn entry(pml4: u64, addr: u64, create: bool) -> Option<&'static mut u64> {
    let mut t = pml4;
    for shift in [39, 30, 21] {
        let e = &mut table(t)[(addr >> shift & 511) as usize];
        if *e & PRESENT == 0 {
            if !create {
                return None;
            }
            *e = crate::frame::alloc() | PRESENT | WRITABLE | USER;
        }
        t = *e & FRAME;
    }
    let e = &mut table(t)[(addr >> 12 & 511) as usize];
    (create || *e & PRESENT != 0).then_some(e)
}

/// PROT_NONE keeps the page but makes it the kernel's, so the program
/// faults on it.
fn flags(prot: u32) -> u64 {
    let mut flags = PRESENT;
    if prot != PROT_NONE {
        flags |= USER;
    }
    if prot & PROT_WRITE != 0 {
        flags |= WRITABLE;
    }
    flags
}

pub fn map(pml4: u64, addr: u64, frame: u64, prot: u32) {
    let e = entry(pml4, addr, true).unwrap();
    let old = core::mem::replace(e, frame | flags(prot));
    // The TLB holds only what was mapped.
    if old & PRESENT != 0 {
        unsafe { asm!("invlpg [{}]", in(reg) addr) };
    }
}

/// The frame mapped at `addr`, if any.
pub fn frame(pml4: u64, addr: u64) -> Option<u64> {
    entry(pml4, addr, false).map(|e| *e & FRAME)
}

/// Call `f` with the address and entry of each page mapped in [start,
/// end) of the program's half, visiting only the entries in range.
fn walk(t: u64, level: u32, base: u64, start: u64, end: u64, f: &mut dyn FnMut(u64, &mut u64)) {
    let size = 1u64 << (12 + 9 * level);
    let entries = if level == 3 { 256 } else { 512 }; // the top level: the program's half
    let first = (start.saturating_sub(base) / size) as usize;
    let last = (end.saturating_sub(base).div_ceil(size) as usize).min(entries);
    for i in first..last {
        let e = &mut table(t)[i];
        let lo = base + i as u64 * size;
        if *e & PRESENT == 0 {
            continue;
        }
        match level {
            0 => f(lo, e),
            _ => walk(*e & FRAME, level - 1, lo, start, end, f),
        }
    }
}

/// Map the pages of [start, end) in `from` in `to` too, calling `share`
/// with each frame; read-only in both unless `writable` (a shared mapping),
/// for fork, whose writes then copy. The caller flushes the TLB.
pub fn fork(from: u64, to: u64, start: u64, end: u64, writable: bool, share: &mut dyn FnMut(u64)) {
    walk(from, 3, 0, start, end, &mut |addr, e| {
        if !writable {
            *e &= !WRITABLE;
        }
        share(*e & FRAME);
        *entry(to, addr, true).unwrap() = *e;
    });
}

/// The address and frame of each page mapped in [start, end).
pub fn pages(pml4: u64, start: u64, end: u64) -> Vec<(u64, u64)> {
    let mut pages = Vec::new();
    walk(pml4, 3, 0, start, end, &mut |addr, e| pages.push((addr, *e & FRAME)));
    pages
}

/// Unmap the pages in [start, end), handing each frame to `free`.
pub fn unmap(pml4: u64, start: u64, end: u64, free: &mut dyn FnMut(u64)) {
    walk(pml4, 3, 0, start, end, &mut |addr, e| {
        free(*e & FRAME);
        *e = 0;
        unsafe { asm!("invlpg [{}]", in(reg) addr) };
    });
}

/// Free the program's half of an inactive space: its pages and tables,
/// in one walk.
pub fn free_tables(pml4: u64) {
    fn free_level(t: u64, level: u32) {
        let entries = if level == 3 { 256 } else { 512 };
        for e in table(t)[..entries].iter_mut().filter(|e| **e & PRESENT != 0) {
            if level > 0 {
                free_level(*e & FRAME, level - 1);
            }
            crate::frame::release(*e & FRAME);
            *e = 0;
        }
    }
    free_level(pml4, 3);
}

pub fn protect(pml4: u64, addr: u64, prot: u32) {
    if let Some(e) = entry(pml4, addr, false) {
        *e = *e & FRAME | flags(prot);
        unsafe { asm!("invlpg [{}]", in(reg) addr) };
    }
}
