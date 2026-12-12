//! Executables whose segments Linux won't map, each exec'd in a child: a
//! segment in the kernel's half, one whose end overflows, a file neither
//! an executable nor a shared object, and an interpreter larger than the
//! address space. Each ends as on Linux, ENOEXEC or killed by SIGSEGV past
//! the point of no return, not a kernel panic (each was one once).

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};
use linux_raw_sys::elf_uapi::{PF_R, PF_W, PF_X, PT_INTERP, PT_LOAD};

guest::entry!(main);

/// A PT_LOAD: its address, its sizes in the file and in memory, and flags.
struct Load(u64, u64, u64, u32);

const HEADERS: usize = 64 + 2 * 56;
/// Where the program, if it runs, has its code: exit(0).
const BASE: u64 = 0x400000;
const CODE: [u8; 9] = [0x31, 0xff, 0xb8, 60, 0, 0, 0, 0x0f, 0x05];

/// An ELF file of `e_type` with `load` (offset 0, so it holds the headers)
/// and, if any, a PT_INTERP naming `interp`; the code after the headers.
fn elf(e_type: u16, load: Load, interp: &[u8]) -> ([u8; 256], usize) {
    let mut file = [0u8; 256];
    let mut at = 0;
    let mut put = |bytes: &[u8]| {
        file[at..at + bytes.len()].copy_from_slice(bytes);
        at += bytes.len();
    };
    put(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    put(&e_type.to_le_bytes());
    put(&0x3eu16.to_le_bytes()); // x86-64
    put(&1u32.to_le_bytes());
    put(&(load.0 + HEADERS as u64).to_le_bytes()); // entry: the code
    put(&64u64.to_le_bytes()); // program headers
    put(&[0; 12]); // no sections; flags
    let phnum = if interp.is_empty() { 1 } else { 2 };
    for half in [64u16, 56, phnum, 64, 0, 0] {
        put(&half.to_le_bytes());
    }
    put(&PT_LOAD.to_le_bytes());
    put(&load.3.to_le_bytes());
    for word in [0, load.0, load.0, load.1, load.2, 0x1000] {
        put(&u64::to_le_bytes(word));
    }
    let interp_at = (HEADERS + CODE.len()) as u64;
    if !interp.is_empty() {
        put(&PT_INTERP.to_le_bytes());
        put(&PF_R.to_le_bytes());
        let len = interp.len() as u64;
        for word in [interp_at, 0, 0, len, len, 1] {
            put(&u64::to_le_bytes(word));
        }
    } else {
        put(&[0; 56]);
    }
    put(&CODE);
    put(interp);
    (file, at)
}

fn write(path: &core::ffi::CStr, (file, len): ([u8; 256], usize)) {
    let flags = (O_WRONLY | O_CREAT | O_TRUNC) as u64;
    let fd = guest::syscall4(__NR_openat, AT_FDCWD as u64, path.as_ptr() as u64, flags, 0o755);
    guest::write(fd as u64, &file[..len]);
    guest::close(fd as u64);
}

/// Exec `path` in a child: how it ended.
fn exec(path: &core::ffi::CStr) -> u32 {
    let child = guest::fork();
    if child == 0 {
        let argv = [path.as_ptr(), core::ptr::null()];
        let envp = [core::ptr::null::<u8>()];
        let (p, a, e) = (path.as_ptr() as u64, argv.as_ptr() as u64, envp.as_ptr() as u64);
        guest::exit(-syscall3(__NR_execve, p, a, e) as u64);
    }
    guest::wait(child)
}

fn main() -> u64 {
    let (rx, rw) = (PF_R | PF_X, PF_R | PF_W);
    let full = HEADERS as u64 + CODE.len() as u64;
    write(c"data/kernel-half", elf(2, Load(0xffff_8000_0000_0000, full, 0x2000, rw), b""));
    write(c"data/overflow", elf(2, Load(0xffff_ffff_ffff_f000, full, 0x2000, rw), b""));
    write(c"data/relocatable", elf(1, Load(BASE, full, full, rx), b""));
    write(c"data/huge-ld", elf(3, Load(0, full, 0x7fff_ff7f_0000, rx), b""));
    write(c"data/huge-interp", elf(2, Load(BASE, full, full, rx), b"data/huge-ld\0"));
    write(c"data/runs", elf(2, Load(BASE, full, full, rx), b""));
    let paths = [
        c"data/kernel-half",
        c"data/overflow",
        c"data/relocatable",
        c"data/huge-interp",
        c"data/runs",
    ];
    for path in paths {
        // A signal's number, or an exit code shifted by 8 (here an errno).
        println!("{path:?}: status {:#x}", exec(path));
    }
    0
}
