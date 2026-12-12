//! The kernel's symbols from its ELF's .symtab and .strtab, which pbox
//! embeds (`picobox_host::KERNEL_SYMTAB`): build.rs finds the trace's probes by
//! them (this file is its module too), and the profiler and a panic's
//! report name the kernel's functions by them, with no file or tool
//! beside the binary.

use rustc_demangle::demangle;
use std::ffi::CStr;

/// A symbol: its address, its size (0 for an asm label), and its name,
/// demangled, without the crate's hash.
pub struct Symbol {
    pub addr: u64,
    pub size: u64,
    pub name: String,
}

/// An `Elf64_Sym`'s size: its name's offset in .strtab (a u32), its info,
/// other, and section (8 bytes in all), then its value and its size (u64s).
const SYM: usize = 24;
const VALUE: usize = 8;
const SIZE: usize = 16;

/// The named symbols of `symtab` (an ELF's .symtab), their names in
/// `strtab` (its .strtab), by address. A static LLVM split into parts (a
/// release kernel's TASKS) is named as its first, `.0`, is.
pub fn symbols(symtab: &[u8], strtab: &[u8]) -> Vec<Symbol> {
    let mut symbols = Vec::new();
    for sym in symtab.as_chunks::<SYM>().0 {
        let word = |at: usize| u64::from_le_bytes(sym[at..at + 8].try_into().unwrap());
        let name_at = u32::from_le_bytes(sym[..4].try_into().unwrap()) as usize;
        let names = &strtab[name_at..];
        let name = CStr::from_bytes_until_nul(names).unwrap().to_str().unwrap();
        if name.is_empty() {
            continue;
        }
        let name = name.strip_suffix(".0").unwrap_or(name);
        let name = format!("{:#}", demangle(name));
        symbols.push(Symbol { addr: word(VALUE), size: word(SIZE), name });
    }
    symbols.sort_by_key(|s| s.addr);
    symbols
}

/// The name of the function `symbols` (by address) has `addr` in: the
/// nearest sized one at or before it, if it reaches it; else the nearest
/// symbol, if it is an asm label (sized 0: its code runs on to the next).
pub fn function(symbols: &[Symbol], addr: u64) -> Option<&str> {
    let before = &symbols[..symbols.partition_point(|s| s.addr <= addr)];
    let sized = before.iter().rev().find(|s| s.size > 0);
    let covering = sized.filter(|s| addr - s.addr < s.size);
    let label = before.last().filter(|s| s.size == 0);
    covering.or(label).map(|s| s.name.as_str())
}
