//! The program's memory. There is one address space (virtual == physical,
//! all of RAM accessible) until task 6, so this only hands out ranges of
//! RAM, laid out as:
//!
//! ```text
//! PIE_BASE            a position-independent program
//!   ... brk heap      grows up from the end of the program
//!   ... mmap          grows down from MMAP_TOP
//! MMAP_TOP = HEAP_START
//!                     the kernel heap, HEAP_SIZE bytes (file data lives here)
//!                     the stack, STACK_SIZE bytes, grows down from STACK_TOP
//! STACK_TOP           the end of RAM
//! ```
//!
//! A program linked at a fixed address (ET_EXEC) lives wherever it was
//! linked, normally below PIE_BASE. Freed memory is not reused yet.

use crate::user_bytes_mut;
use crate::{Global, Result};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

pub const PIE_BASE: u64 = 0x100_0000;
pub const STACK_TOP: u64 = worldline_abi::RAM_SIZE;
const STACK_SIZE: u64 = 8 << 20;
pub const HEAP_SIZE: u64 = 64 << 20;
pub const HEAP_START: u64 = STACK_TOP - STACK_SIZE - HEAP_SIZE;
const MMAP_TOP: u64 = HEAP_START;
const PAGE: u64 = 4096;

struct Mm {
    brk_start: u64,
    brk: u64,
    /// The lowest address mmap has handed out.
    mmap_bottom: u64,
}

static MM: Global<Mm> = Global::new(Mm {
    brk_start: 0,
    brk: 0,
    mmap_bottom: MMAP_TOP,
});

fn mm() -> &'static mut Mm {
    MM.get()
}

/// The heap starts after the program, which ends at `end`.
pub fn init(end: u64) {
    let mm = mm();
    mm.brk_start = end.next_multiple_of(PAGE);
    mm.brk = mm.brk_start;
}

pub fn brk(addr: u64) -> Result<u64> {
    let mm = mm();
    if (mm.brk_start..=mm.mmap_bottom).contains(&addr) {
        if addr > mm.brk {
            user_bytes_mut(mm.brk, (addr - mm.brk) as usize).fill(0);
        }
        mm.brk = addr;
    }
    Ok(mm.brk) // on failure, Linux returns the old break
}

/// A file mapping is a copy of the file: right for MAP_PRIVATE, and nothing
/// can write the image anyway.
pub fn mmap(addr: u64, len: u64, flags: u64, fd: u64, off: u64) -> Result<u64> {
    let flags = flags as u32;
    if len == 0 {
        return Err(EINVAL);
    }
    let len = len.next_multiple_of(PAGE);
    let mm = mm();
    let start = if flags & MAP_FIXED != 0 {
        addr
    } else {
        let start = mm.mmap_bottom.checked_sub(len).ok_or(ENOMEM)?;
        if start < mm.brk {
            return Err(ENOMEM);
        }
        mm.mmap_bottom = start;
        start
    };
    user_bytes_mut(start, len as usize).fill(0);
    if flags & MAP_ANONYMOUS == 0 {
        crate::file::pread64(fd, start, len, off)?;
    }
    Ok(start)
}
