//! Starting a program: find it, load its ELF file, and build its initial
//! stack.

use super::{AltStack, Run, cur, process, release_vfork_parent, signal, threads_of};
use crate::arch::{FpuState, TrapFrame};
use crate::fs::{self, Kind, NodeRef};
use crate::{Result, fd, frame, mm, user};
use alloc::vec;
use alloc::vec::Vec;
use linux_raw_sys::auxvec::*;
use linux_raw_sys::elf_uapi::{ET_DYN, ET_EXEC, PF_R, PF_W, PF_X, PT_INTERP, PT_LOAD, PT_PHDR};
use linux_raw_sys::elf_uapi::{elf64_hdr, elf64_phdr};
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

/// How many #! lines exec follows (Linux's BINPRM_MAX_RECURSION).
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
        let head = head(&node);
        let Some(line) = head.strip_prefix(b"#!") else { break (node, found) };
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
    let elf = parse(node).ok_or(ENOEXEC)?;
    let interp = |path| parse(fs::lookup(AT_FDCWD as u64, path, true)?).ok_or(ENOEXEC);
    let ld = elf.interp.as_deref().map(interp).transpose()?;

    // Before the old program is gone: /proc/self/exe may be the path
    // (Chrome starts its helpers so).
    let exe = exe_path(found);
    mm::new_space();
    let program = load_elf(&elf, |_| mm::PIE_BASE);
    mm::set_brk(program.end);
    // A dynamically linked program starts in its interpreter (ld.so),
    // which maps the libraries.
    let ld = ld.map(|ld| load_elf(&ld, |span| mm::find_gap(span).unwrap()));
    let (entry, interp_base) = ld.map_or((program.entry, 0), |ld| (ld.entry, ld.base));
    let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
    let sp = build_stack(&argv, &envp, &program, interp_base);
    crate::mm::set_exe(exe);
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
    for _ in 0..fs::MAX_SYMLINKS {
        let node = fs::lookup(AT_FDCWD as u64, &path, false);
        let Some(to) = node.ok().and_then(|n| crate::fs::link_target(&n)) else { break };
        path = if to.starts_with(b"/") {
            to
        } else {
            let dir = path.iter().rposition(|&b| b == b'/').unwrap();
            [&path[..=dir], &to].concat()
        };
    }
    path
}

/// The file's first page, where a #! line is.
fn head(node: &NodeRef) -> Vec<u8> {
    let mut head = vec![0; frame::PAGE as usize];
    let Kind::File(data) = &node.borrow().kind else { return Vec::new() };
    let n = data.read(0, &mut head);
    head.truncate(n);
    head
}

/// The program file and its path, searching PATH if asked and the command
/// has no slash.
fn find_program(cmd: &[u8], envp: &[&[u8]], search: bool) -> Result<(NodeRef, Vec<u8>)> {
    let is_program = |path: &[u8]| {
        let node = fs::lookup(AT_FDCWD as u64, path, true)?;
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
    let random = top - 16;
    crate::time::random(user::bytes_mut(random, 16).unwrap());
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
    // The stack just mapped: writable.
    let words = user::bytes_mut(sp, slots * 8).unwrap();
    let mut slot = 0;
    let mut push = |v: u64| {
        words[slot * 8..][..8].copy_from_slice(&v.to_le_bytes());
        slot += 1;
    };
    push(argv.len() as u64);
    for list in [argv, envp] {
        for s in list {
            let mem = user::bytes_mut(str_at, s.len() + 1).unwrap();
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
fn load_elf(elf: &Elf, dyn_base: impl FnOnce(u64) -> u64) -> Loaded {
    let header = elf.header;
    let loads = || elf.phdrs.iter().filter(|ph| ph.p_type == PT_LOAD);
    let lo = loads().map(|ph| ph.p_vaddr).min().unwrap() & !(frame::PAGE - 1);
    let hi = loads().map(|ph| ph.p_vaddr + ph.p_memsz).max().unwrap().next_multiple_of(frame::PAGE);
    let base = match header.e_type as u32 {
        ET_EXEC => 0,
        ET_DYN => dyn_base(hi - lo) - lo,
        _ => panic!("not an executable"),
    };
    // Whole image pages map in place. Two segments sharing a page are not
    // supported.
    for ph in loads() {
        let bit = |pf, prot| if ph.p_flags & pf != 0 { prot } else { 0 };
        let prot = bit(PF_R, PROT_READ) | bit(PF_W, PROT_WRITE) | bit(PF_X, PROT_EXEC);
        let addr = base + ph.p_vaddr;
        let (offset, filesz, memsz) = (ph.p_offset, ph.p_filesz, ph.p_memsz);
        let start = addr & !(frame::PAGE - 1);
        // A .bss-only segment has filesz 0, and its offset may be past EOF.
        let file_end =
            if filesz > 0 { (addr + filesz).next_multiple_of(frame::PAGE) } else { start };
        let end = (addr + memsz).next_multiple_of(frame::PAGE);
        if file_end > start {
            let offset = offset - (addr - start);
            let file = mm::FileMap { node: elf.node.clone(), offset, shared: false };
            mm::map_fixed(start, file_end, prot, Some(file));
        }
        if end > file_end {
            mm::map_fixed(file_end, end, prot, None);
        }
        // .bss starting mid-page: the rest of that page is zeros, not what
        // follows in the file.
        if memsz > filesz && filesz > 0 {
            let tail = addr + filesz;
            user::bytes_mut(tail, (file_end - tail) as usize).unwrap().fill(0);
        }
    }
    // Where the program headers are in memory: PT_PHDR says, or else the
    // segment that maps the file from offset 0 has them at e_phoff.
    let phdr = match elf.phdrs.iter().find(|ph| ph.p_type == PT_PHDR) {
        Some(ph) => ph.p_vaddr,
        None => loads().find(|ph| ph.p_offset == 0).unwrap().p_vaddr + header.e_phoff,
    };
    Loaded {
        base,
        entry: base + header.e_entry,
        phdr: base + phdr,
        phnum: header.e_phnum as u64,
        end: base + hi,
    }
}

/// An ELF file, its headers, and the path in its PT_INTERP, if any.
struct Elf {
    node: NodeRef,
    header: elf64_hdr,
    phdrs: Vec<elf64_phdr>,
    interp: Option<Vec<u8>>,
}

/// The headers of `node`, if it is a 64-bit executable that loading can't
/// trip on: its headers in the file, a segment to load, and its program
/// headers found in memory (a broken file is ENOEXEC, not a kernel panic).
fn parse(node: NodeRef) -> Option<Elf> {
    let n = node.borrow();
    let Kind::File(data) = &n.kind else { return None };
    let h: elf64_hdr = read(data, 0);
    if data.len() < size_of::<elf64_hdr>() as u64 || !h.e_ident.starts_with(b"\x7fELF\x02") {
        return None;
    }
    let in_file = |end: Option<u64>| end.is_some_and(|end| end <= data.len());
    let (size, n) = (h.e_phentsize as u64, h.e_phnum as u64);
    if !matches!(h.e_type as u32, ET_EXEC | ET_DYN)
        || size < size_of::<elf64_phdr>() as u64
        || !in_file(h.e_phoff.checked_add(size * n))
    {
        return None;
    }
    let phdrs: Vec<elf64_phdr> = (0..n).map(|i| read(data, h.e_phoff + i * size)).collect();
    let segment_in_file = |ph: &elf64_phdr| in_file(ph.p_offset.checked_add(ph.p_filesz));
    let headers_mapped =
        |ph: &elf64_phdr| ph.p_type == PT_PHDR || ph.p_type == PT_LOAD && ph.p_offset == 0;
    let ok = phdrs.iter().any(|ph| ph.p_type == PT_LOAD)
        && phdrs.iter().all(|ph| ph.p_type != PT_INTERP || segment_in_file(ph))
        && phdrs.iter().any(headers_mapped);
    if !ok {
        return None;
    }
    let interp = phdrs.iter().find(|ph| ph.p_type == PT_INTERP).map(|ph| {
        let mut path = vec![0; ph.p_filesz as usize];
        data.read(ph.p_offset, &mut path);
        path.pop_if(|b| *b == 0);
        path
    });
    Some(Elf { node: node.clone(), header: h, phdrs, interp })
}

/// The struct at `offset` in an ELF file: a header, all integers.
fn read<T: Copy>(data: &fs::Data, offset: u64) -> T {
    let mut value = unsafe { core::mem::zeroed::<T>() };
    let bytes =
        unsafe { core::slice::from_raw_parts_mut((&raw mut value).cast::<u8>(), size_of::<T>()) };
    data.read(offset, bytes);
    value
}

// execve: the syscall, which replaces the calling process's program.

pub fn execve(frame: &mut TrapFrame, path: u64, argv: u64, envp: u64) -> Result<u64> {
    // Linux's limit on the arguments and environment together, a quarter
    // of the stack rlimit: glibc's ARG_MAX, by which xargs sizes its
    // batches. Past it, the new program's stack would outgrow its VMA.
    let mut room = mm::STACK_SIZE as usize / 4;
    let argv = user_strings(argv, &mut room)?;
    let envp = user_strings(envp, &mut room)?;
    let (entry, sp) = exec(user::path(path)?, argv, envp, false)?;
    let t = cur();
    let p = process();
    // The process's other threads end (it keeps its pid).
    threads_of(p.pid).filter(|other| other.tid != t.tid).for_each(|other| other.run = Run::Exited);
    fd::close_on_exec();
    p.actions = signal::after_exec(&p.actions);
    t.handler_fpus = Vec::new();
    t.suspend_mask = None;
    // The old program's alternate stack and tid word are gone with it.
    t.sigaltstack = AltStack::default();
    t.clear_tid = 0;
    t.fpu = FpuState::default();
    t.fpu.restore();
    *frame = TrapFrame::new(entry, sp);
    release_vfork_parent();
    Ok(0)
}

/// A NULL-terminated array of strings from the program (argv, envp), or
/// none if NULL, taking each string and its pointer from `room` (E2BIG
/// past it).
fn user_strings(mut ptr: u64, room: &mut usize) -> Result<Vec<Vec<u8>>> {
    let mut strings = Vec::new();
    while ptr != 0 {
        let s = user::read_struct::<u64>(ptr)?;
        if s == 0 {
            break;
        }
        // Linux's MAX_ARG_STRLEN: an agent's command can be a whole file.
        let s = user::cstr(s, 32 * 4096, E2BIG)?;
        *room = room.checked_sub(s.len() + 1 + size_of::<u64>()).ok_or(E2BIG)?;
        strings.push(s.to_vec());
        ptr += 8;
    }
    Ok(strings)
}
