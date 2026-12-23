//! The kernel's access to a program's memory (Linux's uaccess): syscalls
//! read and write in place at the addresses a program passes them, once a
//! probe has found every page of the range mapped (a fault at a bad address
//! ends the probe, and the syscall fails with EFAULT before it acts).

use crate::Result;
use crate::mm::TASK_SIZE_MAX;
use core::slice;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

// ## The probes
//
// The only instructions that touch a program's memory before the kernel
// knows it is mapped: one that faults where `mm::page_fault` maps nothing
// goes on at `probe_fault` (`main.rs`'s `handle_exception`, through
// `fixup`), which returns u64::MAX. A page a probe reached stays mapped for
// the rest of the syscall: no syscall that takes a buffer or a path unmaps
// memory while it holds them (execve copies what it keeps before the space
// goes), and a page dropped since (a file's clean page, or a borrowed
// image or zero frame whose backing changed: `mm::synchronize`) faults
// back in.

core::arch::global_asm!(
    ".globl probe_read, probe_read_load, probe_write, probe_write_store, probe_fault",
    // The first byte of each page from `rdi` to `rsi` (past it): 0, or
    // u64::MAX at a fault.
    "probe_read:",
    "and rdi, -4096",
    "probe_read_load: mov al, [rdi]",
    "add rdi, 4096",
    "cmp rdi, rsi",
    "jb probe_read_load",
    "xor eax, eax",
    "ret",
    // The same, each byte written as it was, so a copy-on-write page is
    // the process's own first.
    "probe_write:",
    "and rdi, -4096",
    "probe_write_store: add byte ptr [rdi], 0",
    "add rdi, 4096",
    "cmp rdi, rsi",
    "jb probe_write_store",
    "xor eax, eax",
    "ret",
    "probe_fault: mov rax, -1",
    "ret",
    // The address of the NUL ending the string at `rdi`, read an aligned
    // word at a time (none crosses a page), up to the word holding `rsi`:
    // `rsi` or more if none is before it, u64::MAX at a fault.
    ".globl scan_user, scan_user_first, scan_user_next",
    "scan_user:",
    "mov rcx, rdi",
    "and rdi, -8",
    // The first word's bytes below the string, made nonzero (`shl` takes
    // the count's low 6 bits: 8 times the string's offset in the word).
    "shl ecx, 3",
    "mov rdx, -1",
    "shl rdx, cl",
    "not rdx",
    "movabs r8, 0x0101010101010101",
    "movabs r9, 0x8080808080808080",
    "scan_user_first: mov rax, [rdi]",
    "or rax, rdx",
    "jmp 3f",
    "2:",
    "scan_user_next: mov rax, [rdi]",
    // The high bit of each zero byte, and maybe of some above one: the
    // lowest marks the first NUL (little-endian).
    "3: add rdi, 8",
    "mov rdx, rax",
    "sub rdx, r8",
    "not rax",
    "and rax, rdx",
    "and rax, r9",
    "jnz 4f",
    "cmp rdi, rsi",
    "jb 2b",
    "mov rax, rdi",
    "ret",
    "4: bsf rax, rax",
    "shr eax, 3",
    "lea rax, [rdi + rax - 8]",
    "ret",
);

/// `probe_read` or `probe_write`.
type Probe = unsafe extern "C" fn(start: u64, end: u64) -> u64;

unsafe extern "C" {
    // Each, given a nonempty range in the program's half (`access_ok`), where a
    // byte either is mapped or faults and ends the probe; the program
    // doesn't run during it (one CPU).
    fn probe_read(start: u64, end: u64) -> u64;
    fn probe_write(start: u64, end: u64) -> u64;
    fn scan_user(start: u64, end: u64) -> u64;
    static probe_read_load: u8;
    static probe_write_store: u8;
    static scan_user_first: u8;
    static scan_user_next: u8;
    static probe_fault: u8;
}

/// Where a probe goes on after a fault at `rip`; None for any other
/// instruction.
pub fn fixup(rip: u64) -> Option<u64> {
    let probes = [
        &raw const probe_read_load,
        &raw const probe_write_store,
        &raw const scan_user_first,
        &raw const scan_user_next,
    ];
    let is_probe = probes.iter().any(|&at| at as u64 == rip);
    is_probe.then_some(&raw const probe_fault as u64)
}

// ## The program's memory

/// Whether [addr, addr + len) is in the program's half, past NULL (an
/// empty range may come with a NULL pointer): EFAULT if not. Rust has no
/// reference at NULL, and the kernel's own memory wouldn't fault.
fn access_ok(addr: u64, len: usize) -> Result<()> {
    let end = addr.checked_add(len as u64).filter(|&end| end <= TASK_SIZE_MAX);
    if len == 0 || (addr != 0 && end.is_some()) { Ok(()) } else { Err(EFAULT) }
}

/// [addr, addr + len), checked and probed (or scanned).
fn memory(addr: u64, len: usize) -> &'static [u8] {
    // SAFETY: a range in the program's half, every page mapped (above).
    if len == 0 { &[] } else { unsafe { slice::from_raw_parts(addr as *const u8, len) } }
}

/// The program's memory, at an address it passed us.
pub fn bytes(addr: u64, len: usize) -> Result<&'static [u8]> {
    probe_range(addr, len, probe_read)?;
    Ok(memory(addr, len))
}

/// The program's memory to write after resolving private copy-on-write faults.
pub fn bytes_mut(addr: u64, len: usize) -> Result<&'static mut [u8]> {
    probe_range(addr, len, probe_write)?;
    // SAFETY: probed writable above. The caller must avoid overlapping borrows.
    Ok(if len == 0 { &mut [] } else { unsafe { slice::from_raw_parts_mut(addr as *mut u8, len) } })
}

/// [addr, addr + len), checked, then each page touched by `probe`.
fn probe_range(addr: u64, len: usize, probe: Probe) -> Result<()> {
    access_ok(addr, len)?;
    // SAFETY: a checked range, nonempty.
    if len > 0 && unsafe { probe(addr, addr + len as u64) } != 0 {
        return Err(EFAULT);
    }
    Ok(())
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
/// `addr`, as `write_struct` writes one.
pub fn read_struct<T>(addr: u64) -> Result<T> {
    let bytes = bytes(addr, size_of::<T>())?;
    // SAFETY: the probed range, `T`'s size; `T` is plain data, integers,
    // for which any bytes are a value (as each caller's is).
    Ok(unsafe { bytes.as_ptr().cast::<T>().read_unaligned() })
}

/// Each of the `count` struct iovecs (a buffer's address and length) at
/// `addr`. Past UIO_MAXIOV it fails with `too_many` before any is read, as
/// Linux does (EINVAL for readv and writev, EMSGSIZE for a msghdr's).
pub fn iovecs(addr: u64, count: usize, too_many: u32) -> Result<impl Iterator<Item = iovec>> {
    if count > UIO_MAXIOV as usize {
        return Err(too_many);
    }
    let bytes = bytes(addr, count * size_of::<iovec>())?;
    // SAFETY: the probed range, `count` iovecs long; an iovec is two
    // integers.
    let at = move |i| unsafe { bytes.as_ptr().cast::<iovec>().add(i).read_unaligned() };
    Ok((0..count).map(at))
}

/// A NUL-terminated path from the program.
pub fn path(addr: u64) -> Result<&'static [u8]> {
    cstr(addr, PATH_MAX as usize, ENAMETOOLONG)
}

/// A NUL-terminated string from the program, failing with `too_long` past
/// `max` bytes, read where it is: `scan_user` finds its NUL, so every byte
/// of it is mapped.
pub fn cstr(addr: u64, max: usize, too_long: u32) -> Result<&'static [u8]> {
    access_ok(addr, 1)?;
    let room = (TASK_SIZE_MAX - addr).min(max as u64);
    let end = addr + room;
    // SAFETY: a nonempty range in the program's half (`access_ok`).
    match unsafe { scan_user(addr, end) } {
        u64::MAX => Err(EFAULT),
        nul if nul < end => Ok(memory(addr, (nul - addr) as usize)),
        _ if room < max as u64 => Err(EFAULT),
        _ => Err(too_long),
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
