//! Page tables: four levels of 4 KiB pages for the program; the kernel's
//! half (1 GiB pages) comes from the boot page tables.

use core::arch::asm;
use linux_raw_sys::general::*;
use picobox_abi::TABLE_ENTRIES as ENTRIES;
use picobox_abi::*;

// ## Entries and tables

/// A page-table entry's bit (with picobox-abi's).
const USER: u64 = 1 << 2;
/// Set in every entry made: the kernel never reads them, and the CPU
/// setting them on a first access takes a microcode assist (a machine
/// clear) per page, dearer under EPT: LMbench's lat_pagefault 61% fewer
/// guest cycles.
const ACCESSED: u64 = 1 << 5;
const DIRTY: u64 = 1 << 6;
/// The frame or table an entry points to.
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

const PAGE_SHIFT: u32 = PAGE_SIZE.ilog2();
/// Each level's index is 9 bits of the address.
const LEVEL_BITS: u32 = ENTRIES.ilog2();
/// The top level, the PML4's; level 0 maps pages.
const TOP: u32 = 3;
/// The top level's lower half: the program's.
const USER_ENTRIES: usize = ENTRIES / 2;
/// Past this many pages, an unmap or mprotect flushes the TLB once (all
/// but the kernel's global entries) rather than page by page. Linux's
/// ceiling is 33 (`tlb_single_page_flush_ceiling`), sized for many CPUs;
/// on our one, 1 to 32 measured alike, and a lower value
/// would refill the whole TLB after each small mprotect (a JIT's W^X, a GC).
const FLUSH_ALL_PAST: usize = 32;
/// The entries in a cache line (64 bytes), passed over together by one OR
/// when all are 0 (`walk`, `free_user_half`).
const LINE: usize = 8;

/// An entry's flags that map a frame for the kernel alone (an absorbed
/// fault's: `user::absorb`).
pub const HIDDEN: u64 = PRESENT | WRITABLE | ACCESSED | DIRTY;

/// The bytes an entry at `level` maps.
const fn span(level: u32) -> u64 {
    1 << (PAGE_SHIFT + LEVEL_BITS * level)
}

const fn index(addr: u64, level: u32) -> usize {
    (addr >> (PAGE_SHIFT + LEVEL_BITS * level)) as usize % ENTRIES
}

/// The kernel's address for physical address `p`: the direct map, the
/// kernel's half, which the boot page tables map.
pub const fn phys(p: u64) -> *mut u8 {
    (DIRECT_MAP + p) as *mut u8
}

fn table(addr: u64) -> &'static mut [u64; ENTRIES] {
    // SAFETY: `addr` is a page table's frame (the boot tables', an Mm's
    // top one, or one an entry above holds, which owns it): a page in the
    // direct map, aligned, any bits a value. Tables a walk holds at once
    // are different frames: no frame is two entries' table.
    unsafe { &mut *phys(addr).cast() }
}

/// PROT_NONE keeps the page in an entry not present, as Linux's
/// _PAGE_PROTNONE, so the kernel faults on it as the program does (a
/// syscall's access is absorbed, EFAULT).
fn pte_flags(prot: u32) -> u64 {
    let present = if prot != PROT_NONE { PRESENT | USER } else { 0 };
    let writable = if prot & PROT_WRITE != 0 { WRITABLE } else { 0 };
    ACCESSED | DIRTY | present | writable
}

// ## The boot page tables

/// The boot page tables, at `BOOT_PAGE_TABLES` in the kernel's file
/// (build.rs places `.boot_tables` there), so the VMM writes none and VMs
/// share the pages the kernel never writes: a PML4 and two PDPTs of 1 GiB
/// pages, no lower levels: the direct map of the first 512 GiB (RAM and
/// the image, so the kernel reaches any physical address at DIRECT_MAP
/// plus it) and the kernel's 1 GiB at KERNEL_VIRT (where it is linked).
/// The kernel extends them through `BOOT_PAGE_TABLES`, never this name.
#[used]
#[unsafe(link_section = ".boot_tables")]
static mut BOOT_TABLES: [[u64; ENTRIES]; 3] = boot_tables();

const fn boot_tables() -> [[u64; ENTRIES]; 3] {
    const PS: u64 = 1 << 7; // "page size": a 1 GiB page here
    let (direct, kernel) = (BOOT_PAGE_TABLES.0 + PAGE_SIZE, BOOT_PAGE_TABLES.0 + 2 * PAGE_SIZE);
    let gib = PRESENT | WRITABLE | PS | GLOBAL;
    let mut tables = [[0; ENTRIES]; 3];
    tables[0][index(DIRECT_MAP, TOP)] = direct | PRESENT | WRITABLE;
    tables[0][index(KERNEL_VIRT, TOP)] = kernel | PRESENT | WRITABLE;
    let mut i = 0;
    while i < ENTRIES {
        tables[1][i] = (i as u64 * span(2)) | gib;
        i += 1;
    }
    tables[2][index(KERNEL_VIRT, 2)] = gib;
    tables
}

// ## An address space

/// A new top-level page table: the kernel's half from the boot page
/// tables, the lower half empty.
pub fn new_page_table() -> u64 {
    let pml4 = crate::frame::alloc(crate::frame::Pool::Program, true);
    let boot = table(BOOT_PAGE_TABLES.0);
    table(pml4)[USER_ENTRIES..].copy_from_slice(&boot[USER_ENTRIES..]);
    pml4
}

pub fn activate(pml4: u64) {
    // SAFETY: `pml4` is a top table whose kernel half is the boot tables'
    // (`new_page_table`), so the kernel's code, stack, and data stay mapped.
    unsafe { asm!("mov cr3, {}", in(reg) pml4) };
}

/// Free the program's half of an inactive space: its pages and tables,
/// in one walk. Its entries are left as they are: every table is freed
/// (the top one by the caller), and no freed frame is read before it is
/// zeroed or written whole (`frame::alloc`).
pub fn free_user_half(pml4: u64) {
    fn free_level(entries: &[u64], level: u32) {
        // Most entries are empty (0): eight of them, a cache line, are
        // passed over with one OR of them and one branch, not one test and
        // branch each, as `any` would (a fork 24% fewer
        // instructions). 256 and 512 entries are whole lines.
        let (lines, _) = entries.as_chunks::<LINE>();
        for line in lines.iter().filter(|l| l.iter().fold(0, |a, e| a | e) != 0) {
            for e in line.iter().filter(|e| **e != 0) {
                if level > 0 {
                    free_level(table(e & ADDR_MASK), level - 1);
                }
                crate::frame::release(e & ADDR_MASK);
            }
        }
    }
    free_level(&table(pml4)[..USER_ENTRIES], TOP);
}

// ## A page's entry

/// The leaf table holding `addr`'s entry, made if missing: a page fault
/// works on its page's entry and those around it (`entry_in`) after one
/// walk, not one per page. None if RAM can't hold a table it needs.
pub fn leaf_table(pml4: u64, addr: u64) -> Option<&'static mut [u64; ENTRIES]> {
    walk_to_leaf(pml4, addr, true).map(table)
}

/// `addr`'s entry in its leaf table.
pub fn entry_in(leaf: &mut [u64; ENTRIES], addr: u64) -> &mut u64 {
    &mut leaf[index(addr, 0)]
}

/// The frame an entry maps, if any (a PROT_NONE page's too).
pub fn mapped(e: u64) -> Option<u64> {
    (e != 0).then_some(e & ADDR_MASK)
}

/// Map `frame` with `prot` in `e`, the entry of `addr`.
pub fn set_entry(e: &mut u64, addr: u64, frame: u64, prot: u32) {
    let old = core::mem::replace(e, frame | pte_flags(prot));
    // The TLB holds only what was mapped. A fault that replaces a present
    // entry dropped it already, but the CPU may cache the old one again
    // before this write, and the retried access would then fault once
    // more on some runs and not others: instruction counts would differ.
    if old & PRESENT != 0 {
        flush(addr);
    }
}

/// Unmap `e`, the entry of `addr`.
pub fn clear_entry(e: &mut u64, addr: u64) {
    *e = 0;
    flush(addr);
}

/// Set `addr`'s entry in `pml4` to `value`, and drop the TLB's old one
/// for it; returns the entry it replaced.
pub fn put_entry(pml4: u64, addr: u64, value: u64) -> u64 {
    let leaf = leaf_table(pml4, addr).unwrap_or_else(|| crate::frame::out_of_memory());
    let old = core::mem::replace(entry_in(leaf, addr), value);
    flush(addr);
    old
}

/// Drop `addr`'s entry from the TLB.
fn flush(addr: u64) {
    // SAFETY: invlpg only drops a TLB entry (any address).
    unsafe { asm!("invlpg [{}]", in(reg) addr) };
}

/// The frame mapped at `addr`, if any.
pub fn translate(pml4: u64, addr: u64) -> Option<u64> {
    mapped(table(walk_to_leaf(pml4, addr, false)?)[index(addr, 0)])
}

/// The last-level table for `addr`, creating missing tables if `create`
/// (none if RAM can't hold one).
fn walk_to_leaf(pml4: u64, addr: u64, create: bool) -> Option<u64> {
    use crate::frame::Pool;
    // The kernel's tables (the heap's large blocks') live as long as the heap.
    let pool = if pml4 == BOOT_PAGE_TABLES.0 { Pool::Lasting } else { Pool::Program };
    let mut t = pml4;
    for level in (1..=TOP).rev() {
        let e = &mut table(t)[index(addr, level)];
        if *e & PRESENT == 0 {
            if !create {
                return None;
            }
            *e = crate::frame::take(pool, true)? | PRESENT | WRITABLE | USER | ACCESSED;
        }
        t = *e & ADDR_MASK;
    }
    Some(t)
}

// ## Runs of pages

/// Map the `count` pages from `addr` in the kernel's half, for the kernel
/// alone, each to the frame `frame` gives: in the boot page tables, whose
/// top level every new address space copies.
pub fn map_kernel(addr: u64, count: u64, frame: &mut dyn FnMut() -> u64) {
    let mut entry = entry_cursor(BOOT_PAGE_TABLES.0);
    for page in (addr..).step_by(PAGE_SIZE as usize).take(count as usize) {
        *entry(page) = frame() | PRESENT | WRITABLE | GLOBAL;
    }
}

/// Map the pages of [start, end) in `from` in `to` too, sharing each
/// frame; read-only in both unless `writable` (a shared mapping), for fork,
/// whose writes then copy. The caller flushes the TLB.
pub fn share_pages(from: u64, to: u64, start: u64, end: u64, writable: bool) {
    let mut entry = entry_cursor(to);
    walk(from, TOP, 0, start, end, &mut |addr, e| {
        if !writable {
            *e &= !WRITABLE;
        }
        crate::frame::hold(*e & ADDR_MASK);
        *entry(addr) = *e;
    });
}

/// Give each page mapped in [start, end) of the active space the
/// protection `prot` says for its frame.
pub fn protect_range(pml4: u64, start: u64, end: u64, prot: &dyn Fn(u64) -> u32) {
    update_range(pml4, start, end, |_, e| {
        let frame = *e & ADDR_MASK;
        *e = frame | pte_flags(prot(frame));
    });
}

/// Unmap the pages in [start, end) of the active space, handing each
/// page's address and frame to `free`.
pub fn unmap(pml4: u64, start: u64, end: u64, free: &mut dyn FnMut(u64, u64)) {
    update_range(pml4, start, end, |addr, e| free(addr, core::mem::replace(e, 0) & ADDR_MASK));
}

/// Move the pages of [start, end) of the active space to the range from
/// `to`, which has none mapped, each with the protection `prot` says for
/// its frame.
pub fn move_pages(pml4: u64, start: u64, end: u64, to: u64, prot: &dyn Fn(u64) -> u32) {
    let mut entry = entry_cursor(pml4);
    unmap(pml4, start, end, &mut |addr, frame| {
        *entry(to + (addr - start)) = frame | pte_flags(prot(frame));
    });
}

/// Each address's entry in `pml4`, its tables made if missing, for a run
/// of addresses: a leaf table is walked to once for each 2 MiB, not once
/// a page (a big allocation maps many pages, fork shares them, mremap
/// moves them).
fn entry_cursor(pml4: u64) -> impl FnMut(u64) -> &'static mut u64 {
    let (mut run, mut leaf) = (u64::MAX, 0);
    move |addr| {
        if addr / span(1) != run {
            run = addr / span(1);
            leaf = walk_to_leaf(pml4, addr, true).unwrap_or_else(|| crate::frame::out_of_memory());
        }
        &mut table(leaf)[index(addr, 0)]
    }
}

/// Call `f` with the address and entry of each page mapped in [start,
/// end) of the program's half, visiting only the entries in range. `f` is
/// a type parameter, inlined in each caller's walk, not a call through a
/// pointer per page (a fork 1.7% fewer instructions).
fn walk(t: u64, level: u32, base: u64, start: u64, end: u64, f: &mut impl FnMut(u64, &mut u64)) {
    let size = span(level);
    let entries = if level == TOP { USER_ENTRIES } else { ENTRIES };
    let first = (start.saturating_sub(base) / size) as usize;
    let last = (end.saturating_sub(base).div_ceil(size) as usize).min(entries);
    let (lines, _) = table(t).as_chunks_mut::<LINE>();
    let first_line = first / LINE;
    let end_line = last.div_ceil(LINE);
    for (line, n) in lines[first_line..end_line].iter_mut().zip(first_line..) {
        // A leaf table's entries are mostly empty (the stack's 8 MiB, a
        // heap's reserve): a line of eight is passed over with one OR of
        // them, as in `free_user_half` (fork 5% fewer instructions with `f`
        // inlined). Above the leaves a range covers an entry or two, where
        // the OR only costs.
        if level == 0 && line.iter().fold(0, |a, e| a | e) == 0 {
            continue;
        }
        for i in first.max(n * LINE)..last.min((n + 1) * LINE) {
            let e = &mut line[i % LINE];
            let lo = base + i as u64 * size;
            if *e == 0 {
                continue; // not a PROT_NONE page's either, which isn't present
            }
            match level {
                0 => f(lo, e),
                _ => walk(*e & ADDR_MASK, level - 1, lo, start, end, f),
            }
        }
    }
}

/// `f` changing the entry of each page mapped in [start, end) of the
/// active space, which is then flushed from the TLB: page by page, or
/// past FLUSH_ALL_PAST pages all at once.
fn update_range(pml4: u64, start: u64, end: u64, mut f: impl FnMut(u64, &mut u64)) {
    let mut changed = 0;
    walk(pml4, TOP, 0, start, end, &mut |addr, e| {
        f(addr, e);
        changed += 1;
        if changed <= FLUSH_ALL_PAST {
            flush(addr);
        }
    });
    if changed > FLUSH_ALL_PAST {
        activate(pml4);
    }
}
