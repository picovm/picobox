//! Starting a program: find it, load its ELF file, and build its initial
//! stack.

use crate::fs::{Kind, NodeRef};
use crate::{Result, arch, file, log, mm, sys_exit, user_bytes_mut};
use linux_raw_sys::auxvec::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

pub fn exec(argv: &[&[u8]], envp: &[&[u8]]) -> ! {
    let file = match find_program(argv[0], envp) {
        Ok(file) => file,
        Err(e) => {
            log!(
                "{}: errno {e}",
                core::str::from_utf8(argv[0]).unwrap_or("?")
            );
            sys_exit(127) // like a shell's "command not found"
        }
    };
    let node = file.borrow();
    let Kind::File(data) = &node.kind else {
        unreachable!()
    };
    let elf = load_elf(data.bytes());
    let sp = build_stack(mm::STACK_TOP, argv, envp, &elf);
    arch::enter_user(elf.entry, sp as *mut u64)
}

/// The program file for a command, searching PATH if it has no slash.
fn find_program(cmd: &[u8], envp: &[&[u8]]) -> Result<NodeRef> {
    let is_program = |path: &[u8]| {
        let node = file::lookup(AT_FDCWD as u64, path, true)?;
        let mode = node.borrow().mode;
        match mode & S_IFMT == S_IFREG && mode & 0o111 != 0 {
            true => Ok(node),
            false => Err(EACCES),
        }
    };
    if cmd.contains(&b'/') {
        return is_program(cmd);
    }
    let path = envp
        .iter()
        .find_map(|e| e.strip_prefix(b"PATH="))
        .unwrap_or(b"");
    let mut buf = [0u8; 4096];
    for dir in path.split(|&b| b == b':') {
        let len = dir.len() + 1 + cmd.len();
        if len > buf.len() {
            continue;
        }
        buf[..dir.len()].copy_from_slice(dir);
        buf[dir.len()] = b'/';
        buf[dir.len() + 1..len].copy_from_slice(cmd);
        if let Ok(e) = is_program(&buf[..len]) {
            return Ok(e);
        }
    }
    Err(ENOENT)
}

/// Linux starts a program with sp at argc, then argv, envp, and auxv, each
/// NULL-terminated, with the strings and the 16 AT_RANDOM bytes above them.
/// Build that below `top`.
fn build_stack(top: u64, argv: &[&[u8]], envp: &[&[u8]], elf: &Loaded) -> u64 {
    // Not random: the same bytes every run (from a seed, once there is one).
    let random = top - 16;
    user_bytes_mut(random, 16).copy_from_slice(b"worldline random");
    let strings: usize = argv.iter().chain(envp).map(|s| s.len() + 1).sum();
    let mut str_at = random - strings as u64;
    let auxv = [
        (AT_PHDR, elf.phdr),
        (AT_PHENT, 56),
        (AT_PHNUM, elf.phnum),
        (AT_PAGESZ, 4096),
        (AT_BASE, 0),
        (AT_ENTRY, elf.entry),
        (AT_UID, 0),
        (AT_EUID, 0),
        (AT_GID, 0),
        (AT_EGID, 0),
        (AT_SECURE, 0),
        (AT_CLKTCK, 100),
        (AT_RANDOM, random),
        (AT_NULL, 0),
    ];
    let slots = 1 + argv.len() + 1 + envp.len() + 1 + 2 * auxv.len();
    let sp = (str_at - slots as u64 * 8) & !15;
    let words = user_bytes_mut(sp, slots * 8);
    let mut slot = 0;
    let mut push = |v: u64| {
        words[slot * 8..][..8].copy_from_slice(&v.to_le_bytes());
        slot += 1;
    };
    push(argv.len() as u64);
    for list in [argv, envp] {
        for s in list {
            let mem = user_bytes_mut(str_at, s.len() + 1);
            mem[..s.len()].copy_from_slice(s);
            mem[s.len()] = 0;
            push(str_at);
            str_at += s.len() as u64 + 1;
        }
        push(0);
    }
    for (key, value) in auxv {
        push(key as u64);
        push(value);
    }
    sp
}

/// What `load_elf` tells the program through the auxv.
struct Loaded {
    entry: u64,
    phdr: u64,
    phnum: u64,
}

/// Copy each PT_LOAD segment to its address, plus PIE_BASE for a
/// position-independent program, zero the rest of it (.bss), and give it
/// its permissions. The brk heap starts after the last segment.
fn load_elf(elf: &[u8]) -> Loaded {
    let u16_at = |o: usize| u16::from_le_bytes(elf[o..o + 2].try_into().unwrap());
    let u32_at = |o: usize| u32::from_le_bytes(elf[o..o + 4].try_into().unwrap());
    let u64_at = |o: usize| u64::from_le_bytes(elf[o..o + 8].try_into().unwrap());

    assert!(
        elf.starts_with(b"\x7fELF\x02"),
        "program is not a 64-bit ELF file"
    );
    let base = match u16_at(16) {
        2 => 0,            // ET_EXEC
        3 => mm::PIE_BASE, // ET_DYN: static-pie (no PT_INTERP support yet)
        _ => panic!("program is not an executable"),
    };
    let phoff = u64_at(32) as usize;
    let phentsize = u16_at(54) as usize;
    let phnum = u16_at(56) as usize;

    let loads = || {
        (0..phnum)
            .map(|i| phoff + i * phentsize)
            .filter(|&ph| match u32_at(ph) {
                1 => true, // PT_LOAD
                3 => panic!("dynamically linked programs (PT_INTERP) are not supported yet"),
                _ => false,
            })
    };
    let range = |ph: usize| {
        let start = base + u64_at(ph + 16);
        (
            start & !(mm::PAGE - 1),
            (start + u64_at(ph + 40)).next_multiple_of(mm::PAGE),
        )
    };
    // Map all segments at once, writable: two may share a page.
    let start = loads().map(|ph| range(ph).0).min().unwrap();
    let end = loads().map(|ph| range(ph).1).max().unwrap();
    mm::map_fixed(start, end);
    for ph in loads() {
        let (offset, filesz) = (u64_at(ph + 8) as usize, u64_at(ph + 32) as usize);
        // A .bss-only segment has filesz 0, and its offset may be past EOF.
        if filesz > 0 {
            let addr = base + u64_at(ph + 16);
            user_bytes_mut(addr, filesz).copy_from_slice(&elf[offset..offset + filesz]);
        }
    }
    for ph in loads() {
        let (start, end) = range(ph);
        let flags = u32_at(ph + 4); // PF_X 1, PF_W 2, PF_R 4
        let prot = (flags & 1) << 2 | flags & 2 | (flags & 4) >> 2;
        mm::mprotect(start, end - start, prot as u64).unwrap();
    }
    mm::set_brk(end);
    Loaded {
        entry: base + u64_at(24),
        // The program headers, assuming the first PT_LOAD maps the file
        // from offset 0 (true for what linkers produce).
        phdr: base + phoff as u64,
        phnum: phnum as u64,
    }
}
