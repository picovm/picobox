//! Starting a program: find it, load its ELF file, and build its initial
//! stack.

use crate::fs::{Kind, NodeRef};
use crate::{Result, file, frame, mm, user_bytes_mut};
use alloc::vec;
use alloc::vec::Vec;
use linux_raw_sys::auxvec::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// Replace the current program with `path` (searched on PATH if asked
/// and it has no slash) and return its entry point, stack pointer, and
/// file's path.
/// Errors come before the old program is gone.
pub fn exec(
    path: &[u8],
    mut argv: Vec<Vec<u8>>,
    envp: Vec<Vec<u8>>,
    search: bool,
) -> Result<(u64, u64)> {
    let envp: Vec<&[u8]> = envp.iter().map(Vec::as_slice).collect();
    let mut path = path.to_vec();
    let mut search = search;
    // A script names its interpreter on a `#!` line: run that, with the
    // script's path as an argument (as Linux, up to 4 deep).
    let mut depth = 0;
    let (node, found) = loop {
        let (node, found) = find_program(&path, &envp, search)?;
        let Some(line) = bytes(&node).strip_prefix(b"#!") else {
            break (node, found);
        };
        let line = line.split(|&b| b == b'\n').next().unwrap().trim_ascii();
        let (interp, arg) = match line.iter().position(u8::is_ascii_whitespace) {
            Some(i) => (&line[..i], Some(line[i..].trim_ascii())),
            None => (line, None),
        };
        let mut new = vec![interp.to_vec()];
        new.extend(arg.map(<[u8]>::to_vec));
        new.push(found.clone());
        new.extend(argv.into_iter().skip(1)); // argv may be empty
        (argv, path, search) = (new, interp.to_vec(), false);
        depth += 1;
        if depth > 4 {
            return Err(ELOOP);
        }
    };
    let elf = bytes(&node);
    if !valid(elf) {
        return Err(ENOEXEC);
    }
    let interp = elf_interp(elf)
        .map(|path| file::lookup(AT_FDCWD as u64, path, true))
        .transpose()?;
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
    let mut path = match found.starts_with(b"/") {
        true => found,
        false => [crate::fs::path_of(&crate::fd::cwd()), b"/".to_vec(), found].concat(),
    };
    for _ in 0..40 {
        let node = file::lookup(AT_FDCWD as u64, &path, false);
        let Some(to) = node.ok().and_then(|n| crate::fs::link_target(&n)) else {
            break;
        };
        path = match to.starts_with(b"/") {
            true => to,
            false => {
                let dir = path.iter().rposition(|&b| b == b'/').unwrap();
                [&path[..=dir], &to].concat()
            }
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
        match mode & S_IFMT == S_IFREG && mode & 0o111 != 0 {
            true => Ok((node, path.to_vec())),
            false => Err(EACCES),
        }
    };
    if !search || cmd.contains(&b'/') {
        return is_program(cmd);
    }
    let path = envp
        .iter()
        .find_map(|e| e.strip_prefix(b"PATH="))
        .unwrap_or(b"");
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
        (AT_PHENT, 56),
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
    let u64_at = |o: usize| at(elf, o, 8);
    let loads = || headers(elf).filter(|&ph| at(elf, ph, 4) == 1); // PT_LOAD
    let page_range = |ph: usize| {
        let start = u64_at(ph + 16);
        (
            start & !(frame::PAGE - 1),
            (start + u64_at(ph + 40)).next_multiple_of(frame::PAGE),
        )
    };
    let lo = loads().map(|ph| page_range(ph).0).min().unwrap();
    let hi = loads().map(|ph| page_range(ph).1).max().unwrap();
    let base = match at(elf, 16, 2) {
        2 => 0,                      // ET_EXEC
        3 => dyn_base(hi - lo) - lo, // ET_DYN
        _ => panic!("not an executable"),
    };
    // Map each segment from the file, as Linux does: its pages load on
    // first touch, in place if they are whole image pages. Two segments
    // sharing a page are not supported.
    for ph in loads() {
        let flags = at(elf, ph + 4, 4) as u32; // PF_X 1, PF_W 2, PF_R 4
        let prot = (flags & 1) << 2 | flags & 2 | (flags & 4) >> 2;
        let addr = base + u64_at(ph + 16);
        let (offset, filesz, memsz) = (u64_at(ph + 8), u64_at(ph + 32), u64_at(ph + 40));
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
    let phdr = match headers(elf).find(|&ph| at(elf, ph, 4) == 6) {
        Some(ph) => u64_at(ph + 16),
        None => {
            let first = loads()
                .find(|&ph| u64_at(ph + 8) == 0)
                .expect("headers not loaded");
            u64_at(first + 16) + u64_at(32)
        }
    };
    Loaded {
        base,
        entry: base + u64_at(24),
        phdr: base + phdr,
        phnum: at(elf, 56, 2),
        end: base + hi,
    }
}

/// Whether `elf` is a 64-bit executable that loading can't trip on: its
/// headers in the file, a segment to load, and its program headers found
/// in memory (a broken file is ENOEXEC, not a kernel panic).
fn valid(elf: &[u8]) -> bool {
    if elf.len() < 64 || !elf.starts_with(b"\x7fELF\x02") || !matches!(at(elf, 16, 2), 2 | 3) {
        return false;
    }
    let (phoff, size, n) = (at(elf, 32, 8), at(elf, 54, 2), at(elf, 56, 2));
    if size < 56
        || phoff
            .checked_add(size * n)
            .is_none_or(|end| end > elf.len() as u64)
    {
        return false;
    }
    let ty = |ph| at(elf, ph, 4);
    let off = |ph| at(elf, ph + 8, 8);
    let inside = |ph| {
        off(ph)
            .checked_add(at(elf, ph + 32, 8))
            .is_some_and(|e| e <= elf.len() as u64)
    };
    headers(elf).any(|ph| ty(ph) == 1) // PT_LOAD
        && headers(elf).all(|ph| ty(ph) != 3 || inside(ph)) // PT_INTERP
        && headers(elf).any(|ph| ty(ph) == 6 || ty(ph) == 1 && off(ph) == 0) // PT_PHDR
}

/// The path in PT_INTERP, if any.
fn elf_interp(elf: &[u8]) -> Option<&[u8]> {
    let ph = headers(elf).find(|&ph| at(elf, ph, 4) == 3)?; // PT_INTERP
    let path = &elf[at(elf, ph + 8, 8) as usize..][..at(elf, ph + 32, 8) as usize];
    Some(path.strip_suffix(b"\0").unwrap_or(path))
}

/// The little-endian number of `n` bytes at `o` in an ELF file.
fn at(elf: &[u8], o: usize, n: usize) -> u64 {
    let mut le = [0; 8];
    le[..n].copy_from_slice(&elf[o..o + n]);
    u64::from_le_bytes(le)
}

/// Where each program header is in an ELF file.
fn headers(elf: &[u8]) -> impl Iterator<Item = usize> + '_ {
    let (phoff, size) = (at(elf, 32, 8) as usize, at(elf, 54, 2) as usize);
    (0..at(elf, 56, 2) as usize).map(move |i| phoff + i * size)
}
