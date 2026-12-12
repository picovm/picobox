//! The kernel's access to a program's memory (Linux's uaccess): syscalls
//! read and write in place at the addresses a program passes them, and a
//! copy's fault at a bad address is absorbed into the syscall's error,
//! EFAULT.
//!
//! Sections, in order:
//! - The program's memory, as syscalls read and write it.
//! - Absorbed faults: a syscall's fault at a bad address, then EFAULT.

use crate::mm::{TASK_SIZE_MAX, mm};
use crate::{OneCpu, Result, Unchecked, frame, paging};
use alloc::vec::Vec;
use core::{alloc::Layout, cell::Cell, slice};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

// ## The program's memory
//
// The program's memory, as syscalls read and write it: bytes and strings
// at the addresses it passes, and values written back, used in place
// without looking at the mappings. An access to an address that no mapping
// allows faults, and the fault is absorbed (`absorb`): the syscall goes on,
// and fails with EFAULT as it returns (`absorbing`). Only NULL and
// addresses past the program's half are EFAULT at once, because Rust has
// no reference at NULL and the kernel's own memory wouldn't fault.
//
// What the unsafe blocks below rely on: a range that `check` passed is in
// the program's half, where an access either reaches a mapped page or
// faults and is absorbed (`absorb` maps the scratch page there, outside a
// syscall too for `on_its_own`), so it never reaches the kernel's memory.
// And the program doesn't run while a syscall holds the slice (one CPU),
// so its bytes change only through the slice.

/// EFAULT unless [addr, addr + len) is in the program's half, past NULL
/// (an empty range may come with a NULL pointer).
fn check(addr: u64, len: usize) -> Result<()> {
    let end = addr.checked_add(len as u64).filter(|&end| end <= TASK_SIZE_MAX);
    if len == 0 || (addr != 0 && end.is_some()) { Ok(()) } else { Err(EFAULT) }
}

/// [addr, addr + len), already checked.
fn memory(addr: u64, len: usize) -> &'static mut [u8] {
    // SAFETY: a checked range (above).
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

/// Copy `value` (a number, an array, a C struct without padding) to the
/// program's memory at `addr`.
pub fn write_struct<T: ?Sized>(addr: u64, value: &T) -> Result<()> {
    // SAFETY: `value`'s own bytes, read for as long as it is borrowed.
    // Callers pass integers and C structs without padding, whose padding
    // bytes would be unspecified: one with padding (sysinfo, flock) is
    // written a field at a time.
    let bytes =
        unsafe { slice::from_raw_parts((value as *const T).cast::<u8>(), size_of_val(value)) };
    bytes_mut(addr, bytes.len())?.copy_from_slice(bytes);
    Ok(())
}

/// A `T` (a number, an array, a C struct) from the program's memory at
/// `addr`, as `write_struct` writes one. It is EFAULT if a fault was
/// absorbed, so the syscall fails before it acts on the zeros it read (a
/// signal mask, an action, an address, clone3's arguments).
pub fn read_struct<T>(addr: u64) -> Result<T> {
    check(addr, size_of::<T>())?;
    // SAFETY: a checked range (above); `T` is plain data, integers, for
    // which any bytes are a value (as each caller's is).
    let value = unsafe { (addr as *const T).read_unaligned() };
    if absorbed() { Err(EFAULT) } else { Ok(value) }
}

/// `len` bytes from the program's memory at `addr`, read through at once
/// as `read_struct` reads a struct (a sockaddr). It is EFAULT if a fault
/// was absorbed, so the syscall fails before it acts on the zeros.
pub fn read_bytes(addr: u64, len: usize) -> Result<&'static [u8]> {
    let bytes = bytes(addr, len)?;
    for b in bytes {
        // SAFETY: a reference's byte; volatile, so the read isn't dropped.
        unsafe { core::ptr::read_volatile(b) };
    }
    if absorbed() { Err(EFAULT) } else { Ok(bytes) }
}

/// Write `value` at `addr` if a mapping allows it. This is for writes
/// outside a syscall (a signal's frame, a new thread's tid), and where a
/// syscall skips a bad address rather than failing (`CLONE_PARENT_SETTID`).
pub fn write_if_mapped<T: ?Sized>(addr: u64, value: &T) -> bool {
    matches!(on_its_own(|| write_struct(addr, value)), Some(Ok(())))
}

/// A `T` from `addr` if a mapping gives it, as `write_if_mapped` writes one.
pub fn read_if_mapped<T>(addr: u64) -> Option<T> {
    on_its_own(|| read_struct(addr))?.ok()
}

/// Each of the `count` struct iovecs (a buffer's address and length) at
/// `addr`. Past UIO_MAXIOV it fails with `too_many` before any is read, as
/// Linux does (EINVAL for readv and writev, EMSGSIZE for a msghdr's).
pub fn iovecs(addr: u64, count: usize, too_many: u32) -> Result<impl Iterator<Item = iovec>> {
    if count > UIO_MAXIOV as usize {
        return Err(too_many);
    }
    check(addr, count * size_of::<iovec>())?;
    // SAFETY: a checked range (above), `count` iovecs long; an iovec is
    // two integers.
    let at = move |i| unsafe { (addr as *const iovec).add(i).read_unaligned() };
    Ok((0..count).map(at))
}

/// A NUL-terminated path from the program.
pub fn path(addr: u64) -> Result<&'static [u8]> {
    cstr(addr, PATH_MAX as usize, ENAMETOOLONG)
}

/// A NUL-terminated string from the program, failing with `too_long` past
/// `max` bytes. It is read a word at a time up to the NUL, each word
/// aligned, so every word read is in a page the string reaches (its NUL's
/// page, or that of its first `max` bytes). The page after may not be
/// mapped, and a fault there would fail the syscall. A byte that no mapping
/// allows reads as zero (`absorb`) and ends the string short, so the result
/// is EFAULT, before the syscall acts on it.
pub fn cstr(addr: u64, max: usize, too_long: u32) -> Result<&'static [u8]> {
    const ONES: u64 = u64::from_ne_bytes([0x01; 8]);
    const HIGHS: u64 = u64::from_ne_bytes([0x80; 8]);
    check(addr, 1)?;
    let room = (TASK_SIZE_MAX - addr).min(max as u64) as usize;
    let skip = (addr % 8) as usize;
    let words = (addr - skip as u64) as *const u64;
    // The first word's bytes below `addr`, made nonzero.
    let below_addr = (1u64 << (8 * skip)) - 1;
    let nul = (0..(skip + room).div_ceil(8)).find_map(|i| {
        // SAFETY: an aligned word in the page of `addr` or of a byte below
        // `room`, which stops by TASK_SIZE_MAX, a page boundary: in the
        // program's half.
        let word = unsafe { words.add(i).read() };
        let word = if i == 0 { word | below_addr } else { word };
        // The high bit of each zero byte, and maybe of some bytes above one.
        // The lowest bit set marks the first NUL (little-endian, so the first
        // in memory).
        let zeros = word.wrapping_sub(ONES) & !word & HIGHS;
        let byte = zeros.trailing_zeros() as usize / 8;
        (zeros != 0).then(|| i * 8 + byte - skip)
    });
    match nul.filter(|&len| len < room) {
        Some(_) if absorbed() => Err(EFAULT),
        Some(len) => Ok(memory(addr, len)),
        None if room < max => Err(EFAULT),
        None => Err(too_long),
    }
}

/// Write `bytes` (a sockaddr, or an option's value) to the program's `buf`,
/// which has room for the u32 at `len_at` bytes, as Linux does: truncated
/// if need be, and that u32 set to the full length.
pub fn write_with_len(bytes: &[u8], buf: u64, len_at: u64) -> Result<()> {
    let room = read_struct::<u32>(len_at)? as usize;
    let n = room.min(bytes.len());
    bytes_mut(buf, n)?.copy_from_slice(&bytes[..n]);
    write_struct(len_at, &(bytes.len() as u32))
}

// ## Absorbed faults

/// The page entries that `absorb` replaced for a syscall's faults at
/// addresses no mapping allows, put back as the syscall returns
/// (`absorbing`).
struct Absorbed {
    /// Whether a syscall runs (or `on_its_own`): only its faults are absorbed.
    in_syscall: Cell<bool> = Cell::new(false),
    /// The pages absorbed, each with the entry it had. That is 16 bytes a
    /// page, so 4 MiB for a 1 GiB bad buffer, which goes back to the heap as
    /// the pages are put back.
    saved: Unchecked<Vec<(u64, u64)>> = Unchecked::new(Vec::new()),
    /// The frame mapped there for the kernel alone (made at the first
    /// absorb), zeroed whenever its pages are put back (`put_back`).
    scratch: Cell<Option<u64>> = Cell::new(None),
}

static ABSORBED: OneCpu<Absorbed> = OneCpu(Absorbed { .. });

/// Absorb the kernel's fault at `addr`, in the program's half, that
/// `page_fault` refused (no mapping allows the access, or a shared one
/// can't give its page, which would be SIGBUS). During a syscall (or
/// `on_its_own`), the scratch frame is mapped there for the kernel alone,
/// so that the access goes ahead and the syscall goes on (reading zeros, or
/// what it wrote there), and the syscall fails as it returns. Returns false
/// outside those, or past the program's half.
pub fn absorb(addr: u64) -> bool {
    if !ABSORBED.in_syscall.get() || addr >= TASK_SIZE_MAX {
        return false;
    }
    let scratch = ABSORBED.scratch.get().unwrap_or_else(scratch_frame);
    ABSORBED.scratch.set(Some(scratch));
    let page = frame::page_start(addr);
    let old = paging::replace_entry(mm().pml4, page, scratch | paging::HIDDEN);
    ABSORBED.saved.get().push((page, old));
    true
}

/// A page of the heap's, zeroed and never freed, as a frame to map: its
/// physical address (the heap is in the direct map).
fn scratch_frame() -> u64 {
    let page = Layout::from_size_align(frame::PAGE as usize, frame::PAGE as usize).unwrap();
    // SAFETY: the layout's size isn't 0.
    let block = unsafe { alloc::alloc::alloc_zeroed(page) };
    block as u64 - picobox_abi::DIRECT_MAP
}

/// Put back the pages absorbed from the `from`th on, and zero the scratch
/// frame if there were any, so the next absorb reads zeros. Every page
/// (`from` 0) is put back as a syscall returns, and as its process ends
/// (`task::end_process`), before its space is let go or handed back to a
/// vfork parent; `on_its_own`'s pages are put back at once. Returns whether
/// there were any.
pub fn put_back(from: usize) -> bool {
    let saved = fenced_record().saved.get();
    if saved.len() == from {
        return false;
    }
    let (mut lowest, mut highest) = (u64::MAX, 0);
    for (page, e) in saved.drain(from..) {
        paging::replace_entry(mm().pml4, page, e);
        (lowest, highest) = (lowest.min(page), highest.max(page));
    }
    // The tables absorb made, if the pages left them empty.
    paging::free_empty_tables(mm().pml4, lowest, highest + frame::PAGE);
    frame::bytes(ABSORBED.scratch.get().unwrap()).fill(0);
    true
}

/// Run syscall `nr` with its faults absorbed. If any was absorbed, then
/// as it returns (or stops to wait) its pages are put back as they were,
/// and it fails with EFAULT.
pub fn absorbing(nr: u64, syscall: impl FnOnce() -> Result<u64>) -> Result<u64> {
    ABSORBED.in_syscall.set(true);
    fenced_record(); // set before the syscall's first access, which may fault
    let ret = syscall();
    fenced_record().in_syscall.set(false);
    if !absorbed() {
        return ret; // nearly every syscall: put_back not called
    }
    // Log its first page, so that a kernel bug's wild access shows. It is
    // logged here because the fault may have come in the middle of a
    // hypercall's copy.
    log!("absorbed: syscall {nr}'s fault at {:#x}", fenced_record().saved.get()[0].0);
    put_back(0);
    Err(EFAULT)
}

/// Run `access` with its faults absorbed, in a syscall or not, and put
/// back what it absorbed at once. Returns None if it absorbed any (a page
/// no mapping allows, or one a shared mapping can't give, whose fault is
/// SIGBUS).
fn on_its_own<R>(access: impl FnOnce() -> R) -> Option<R> {
    let (in_syscall, before) = (ABSORBED.in_syscall.get(), ABSORBED.saved.get().len());
    ABSORBED.in_syscall.set(true);
    fenced_record(); // set before the access, which may fault
    let result = access();
    fenced_record().in_syscall.set(in_syscall);
    if put_back(before) {
        return None;
    }
    Some(result)
}

/// Whether the syscall has had a fault absorbed so far. A syscall about to
/// act for good on what it read (a path, a struct, a file's write) checks
/// this and fails first.
pub fn absorbed() -> bool {
    !fenced_record().saved.get().is_empty()
}

/// The record, read only after every earlier access to the program's
/// memory. An absorbed fault changes the record with no call the compiler
/// sees, so without the barrier the compiler may read the record before
/// the access that faults. It is also called after `in_syscall` is set, so
/// that the access isn't moved before that.
fn fenced_record() -> &'static Absorbed {
    // SAFETY: no instructions; not `nomem`, so the compiler takes it as
    // reading and writing any memory (a compiler barrier, Linux's
    // `barrier()`).
    unsafe { core::arch::asm!("", options(nostack, preserves_flags)) };
    &ABSORBED
}
