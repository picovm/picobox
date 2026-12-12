//! Page tables: four levels of 4 KiB pages for the program; the kernel's
//! half (1 GiB pages) comes from the boot page tables.

use core::arch::asm;
use linux_raw_sys::general::*;

const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const FRAME: u64 = 0x000f_ffff_ffff_f000;

/// A new top-level page table: the kernel's half from the boot page
/// tables, the lower half empty.
pub fn new_page_table() -> u64 {
    let pml4 = crate::mm::alloc_frame();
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

/// The page table entry for `addr`, creating missing tables if `create`.
fn entry(pml4: u64, addr: u64, create: bool) -> Option<&'static mut u64> {
    let mut t = pml4;
    for shift in [39, 30, 21] {
        let e = &mut table(t)[(addr >> shift & 511) as usize];
        if *e & PRESENT == 0 {
            if !create {
                return None;
            }
            *e = crate::mm::alloc_frame() | PRESENT | WRITABLE | USER;
        }
        t = *e & FRAME;
    }
    Some(&mut table(t)[(addr >> 12 & 511) as usize])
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
    *entry(pml4, addr, true).unwrap() = frame | flags(prot);
}

/// The frame mapped at `addr`, if any.
pub fn frame(pml4: u64, addr: u64) -> Option<u64> {
    let e = entry(pml4, addr, false).filter(|e| **e & PRESENT != 0)?;
    Some(*e & FRAME)
}

/// Unmap the program's pages in [start, end), handing each frame to
/// `free`, skipping tables that aren't there. With `tables`, free the page
/// tables under the top level too (for a whole address space).
pub fn unmap(pml4: u64, start: u64, end: u64, tables: bool, free: &mut dyn FnMut(u64)) {
    walk(pml4, 3, 0, start, end, tables, free);
}

fn walk(
    t: u64,
    level: u32,
    base: u64,
    start: u64,
    end: u64,
    tables: bool,
    free: &mut dyn FnMut(u64),
) {
    let size = 1u64 << (12 + 9 * level);
    let entries = if level == 3 { 256 } else { 512 }; // the top level: the program's half
    for (i, e) in table(t)[..entries].iter_mut().enumerate() {
        let lo = base + i as u64 * size;
        if *e & PRESENT == 0 || lo + size <= start || lo >= end {
            continue;
        }
        if level > 0 {
            walk(*e & FRAME, level - 1, lo, start, end, tables, free);
            if tables {
                free(*e & FRAME);
                *e = 0;
            }
        } else {
            free(*e & FRAME);
            *e = 0;
            unsafe { asm!("invlpg [{}]", in(reg) lo) };
        }
    }
}

pub fn protect(pml4: u64, addr: u64, prot: u32) {
    if let Some(e) = entry(pml4, addr, false).filter(|e| **e & PRESENT != 0) {
        *e = *e & FRAME | flags(prot);
        unsafe { asm!("invlpg [{}]", in(reg) addr) };
    }
}
