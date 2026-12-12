//! Starting a program: find it, load its ELF file, and build its initial
//! stack.

use crate::fs::{Kind, NodeRef};
use crate::{Result, file, frame, mm, user_bytes_mut};
use alloc::vec;
use alloc::vec::Vec;
use linux_raw_sys::auxvec::*;
use linux_raw_sys::elf_uapi::{ET_DYN, ET_EXEC, PF_R, PF_W, PF_X, PT_INTERP, PT_LOAD, PT_PHDR};
use linux_raw_sys::elf_uapi::{elf64_hdr, elf64_phdr};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// Scripts' interpreters that may be scripts in turn, as Linux's
/// BINPRM_MAX_RECURSION.
const MAX_INTERPRETERS: u32 = 4;

/// Replace the current program with `path` (searched on PATH if asked
/// and it has no slash) and return its entry point and stack pointer.
/// Errors come before the old program is gone.
pub fn exec(
    path: &[u8],
    mut argv: Vec<Vec<u8>>,
    envp: Vec<Vec<u8>>,
    mut search: bool,
) -> Result<(u64, u64)> {
    let envp: Vec<&[u8]> = envp.iter().map(Vec::as_slice).collect();
    let mut path = path.to_vec();
    // A script names its interpreter on a `#!` line: run that, with the
    // script's path as an argument.
    let mut depth = 0;
    let (node, found) = loop {
        let (node, found) = find_program(&path, &envp, search)?;
        let Some(line) = bytes(&node).strip_prefix(b"#!") else {
            break (node, found);
        };
        if depth == MAX_INTERPRETERS {
            return Err(ELOOP);
        }
        depth += 1;
        let line = line.split(|&b| b == b'\n').next().unwrap().trim_ascii();
        let (interp, arg) = match line.iter().position(u8::is_ascii_whitespace) {
            Some(i) => (&line[..i], Some(line[i..].trim_ascii())),
            None => (line, None),
        };
        let mut new = vec![interp.to_vec()];
        new.extend(arg.map(<[u8]>::to_vec));
        new.push(found.clone());
        new.extend(argv.into_iter().skip(1)); // argv may be empty
        argv = new;
        path = interp.to_vec();
        search = false;
    };
    let elf = bytes(&node);
    if !valid(elf) {
        return Err(ENOEXEC);
    }
    let interp =
        elf_interp(elf).map(|path| file::lookup(AT_FDCWD as u64, path, true)).transpose()?;
    if interp.as_ref().is_some_and(|ld| !valid(bytes(ld))) {
        return Err(ENOEXEC);
    }

    mm::reset();
    let program = load_elf(&node, |_| mm::PIE_BASE);
    mm::set_brk(program.end);
    // A dynamically linked program starts in its interpreter (ld.so),
    // which maps the libraries.
    let (entry, interp_base) = match interp {
        Some(interp) => {
            let ld = load_elf(&interp, |span| mm::find_gap(span).unwrap());
            (ld.entry, ld.base)
        }
        None => (program.entry, 0),
    };
    let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
    let sp = build_stack(&argv, &envp, &program, interp_base);
    crate::mm::set_exe(exe_path(found));
    Ok((entry, sp))
}

/// /proc/self/exe: the path absolute, as Linux gives it (glibc's ld.so
/// asserts it starts with '/'), and the file's, not a symlink's ($ORIGIN in
/// a venv's python's RPATH is the real python's directory). A symlink in a
/// directory on the way stays.
fn exe_path(found: Vec<u8>) -> Vec<u8> {
    let mut path = if found.starts_with(b"/") {
        found
    } else {
        [crate::fs::path_of(&crate::fd::cwd()), b"/".to_vec(), found].concat()
    };
    for _ in 0..40 {
        let node = file::lookup(AT_FDCWD as u64, &path, false);
        let Some(to) = node.ok().and_then(|n| crate::fs::link_target(&n)) else {
            break;
        };
        path = if to.starts_with(b"/") {
            to
        } else {
            let dir = path.iter().rposition(|&b| b == b'/').unwrap();
            [&path[..=dir], &to].concat()
        };
    }
    path
}

fn bytes(node: &NodeRef) -> &'static [u8] {
    match &node.borrow().kind {
        // The tree is never freed while the program runs.
        Kind::File(data) => unsafe { &*(data.bytes() as *const [u8]) },
        _ => &[],
    }
}

/// The program file and its path, searching PATH if asked and the command
/// has no slash.
fn find_program(cmd: &[u8], envp: &[&[u8]], search: bool) -> Result<(NodeRef, Vec<u8>)> {
    let is_program = |path: &[u8]| {
        let node = file::lookup(AT_FDCWD as u64, path, true)?;
        let mode = node.borrow().mode;
        if mode & S_IFMT == S_IFREG && mode & 0o111 != 0 {
            Ok((node, path.to_vec()))
        } else {
            Err(EACCES)
        }
    };
    if !search || cmd.contains(&b'/') {
        return is_program(cmd);
    }
    let path = envp.iter().find_map(|e| e.strip_prefix(b"PATH=")).unwrap_or(b"");
    path.split(|&b| b == b':')
        .find_map(|dir| is_program(&[dir, b"/", cmd].concat()).ok())
        .ok_or(ENOENT)
}

/// Linux starts a program with sp at argc, then argv, envp, and auxv, each
/// NULL-terminated, with the strings and the 16 AT_RANDOM bytes above them.
/// Build that below the stack's top.
fn build_stack(argv: &[&[u8]], envp: &[&[u8]], elf: &Loaded, interp: u64) -> u64 {
    let top = mm::STACK_TOP;
    // Not random: the same bytes every run (from a seed, once there is one).
    let random = top - 16;
    user_bytes_mut(random, 16).copy_from_slice(b"worldline random");
    let strings: usize = argv.iter().chain(envp).map(|s| s.len() + 1).sum();
    let mut str_at = random - strings as u64;
    let auxv = [
        (AT_PHDR, elf.phdr),
        (AT_PHENT, size_of::<elf64_phdr>() as u64),
        (AT_PHNUM, elf.phnum),
        (AT_PAGESZ, 4096),
        (AT_BASE, interp),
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

struct Loaded {
    base: u64,
    entry: u64,
    phdr: u64,
    phnum: u64,
    end: u64,
}

/// Map each PT_LOAD segment from the file at its address (its pages load
/// on first touch), with zeros for the rest of it (.bss), and its
/// permissions. A position-independent file goes at
/// `dyn_base(span)`.
fn load_elf(node: &NodeRef, dyn_base: impl FnOnce(u64) -> u64) -> Loaded {
    let elf = bytes(node);
    let header = header(elf);
    let loads = || program_headers(elf).filter(|ph| ph.p_type == PT_LOAD);
    let page_range = |ph: elf64_phdr| {
        let start = ph.p_vaddr;
        (start & !(frame::PAGE - 1), (start + ph.p_memsz).next_multiple_of(frame::PAGE))
    };
    let lo = loads().map(|ph| page_range(ph).0).min().unwrap();
    let hi = loads().map(|ph| page_range(ph).1).max().unwrap();
    let base = match header.e_type as u32 {
        ET_EXEC => 0,
        ET_DYN => dyn_base(hi - lo) - lo,
        _ => panic!("not an executable"),
    };
    // Map each segment from the file, as Linux does: its pages load on
    // first touch, in place if they are whole image pages. Two segments
    // sharing a page are not supported.
    for ph in loads() {
        let bit = |pf, prot| if ph.p_flags & pf != 0 { prot } else { 0 };
        let prot = bit(PF_R, PROT_READ) | bit(PF_W, PROT_WRITE) | bit(PF_X, PROT_EXEC);
        let addr = base + ph.p_vaddr;
        let (offset, filesz, memsz) = (ph.p_offset, ph.p_filesz, ph.p_memsz);
        let start = addr & !(frame::PAGE - 1);
        let file_end = (addr + filesz).next_multiple_of(frame::PAGE);
        let end = (addr + memsz).next_multiple_of(frame::PAGE);
        // A .bss-only segment has filesz 0, and its offset may be past EOF.
        let file_end = if filesz > 0 {
            let file = (node.clone(), offset - (addr - start));
            mm::map_fixed(start, file_end, prot, Some(file));
            file_end
        } else {
            start
        };
        if end > file_end {
            mm::map_fixed(file_end, end, prot, None);
        }
        // .bss starting mid-page: the rest of that page is zeros, not what
        // follows in the file.
        if memsz > filesz && filesz > 0 {
            let tail = addr + filesz;
            user_bytes_mut(tail, (file_end - tail) as usize).fill(0);
        }
    }
    // Where the program headers are in memory: PT_PHDR says, or else the
    // segment that maps the file from offset 0 has them at e_phoff.
    let phdr = match program_headers(elf).find(|ph| ph.p_type == PT_PHDR) {
        Some(ph) => ph.p_vaddr,
        None => {
            let first = loads().find(|ph| ph.p_offset == 0).expect("headers not loaded");
            first.p_vaddr + header.e_phoff
        }
    };
    Loaded {
        base,
        entry: base + header.e_entry,
        phdr: base + phdr,
        phnum: header.e_phnum as u64,
        end: base + hi,
    }
}

/// Whether `elf` is a 64-bit executable that loading can't trip on: its
/// headers in the file, a segment to load, and its program headers found
/// in memory (a broken file is ENOEXEC, not a kernel panic).
fn valid(elf: &[u8]) -> bool {
    if elf.len() < size_of::<elf64_hdr>() || !elf.starts_with(b"\x7fELF\x02") {
        return false;
    }
    let h = header(elf);
    let in_file = |end: Option<u64>| end.is_some_and(|end| end <= elf.len() as u64);
    let (size, n) = (h.e_phentsize as u64, h.e_phnum as u64);
    if !matches!(h.e_type as u32, ET_EXEC | ET_DYN)
        || size < size_of::<elf64_phdr>() as u64
        || !in_file(h.e_phoff.checked_add(size * n))
    {
        return false;
    }
    let segment_in_file = |ph: elf64_phdr| in_file(ph.p_offset.checked_add(ph.p_filesz));
    let headers_mapped =
        |ph: elf64_phdr| ph.p_type == PT_PHDR || ph.p_type == PT_LOAD && ph.p_offset == 0;
    program_headers(elf).any(|ph| ph.p_type == PT_LOAD)
        && program_headers(elf).all(|ph| ph.p_type != PT_INTERP || segment_in_file(ph))
        && program_headers(elf).any(headers_mapped)
}

/// The path in PT_INTERP, if any.
fn elf_interp(elf: &[u8]) -> Option<&[u8]> {
    let ph = program_headers(elf).find(|ph| ph.p_type == PT_INTERP)?;
    let path = &elf[ph.p_offset as usize..][..ph.p_filesz as usize];
    Some(path.strip_suffix(b"\0").unwrap_or(path))
}

fn header(elf: &[u8]) -> elf64_hdr {
    read(elf, 0)
}

fn program_headers(elf: &[u8]) -> impl Iterator<Item = elf64_phdr> + '_ {
    let h = header(elf);
    let (phoff, size) = (h.e_phoff as usize, h.e_phentsize as usize);
    (0..h.e_phnum as usize).map(move |i| read(elf, phoff + i * size))
}

/// The struct at `offset` in an ELF file: a header, all integers.
fn read<T: Copy>(elf: &[u8], offset: usize) -> T {
    let bytes = &elf[offset..][..size_of::<T>()];
    unsafe { bytes.as_ptr().cast::<T>().read_unaligned() }
}
