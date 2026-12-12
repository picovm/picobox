//! Starting a program: find it, load its ELF file, and build its initial
//! stack.

use crate::arch::{Regs, TASK_SIZE_MAX};
use crate::fs::{self, Body, InodeRef, Program};
use crate::{Result, frame, mm, process, user};
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use linux_raw_sys::auxvec::*;
use linux_raw_sys::elf_uapi::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;

// ## execve

/// How many #! lines exec follows (Linux's BINPRM_MAX_RECURSION).
const MAX_INTERPRETERS: u32 = 4;

pub fn execve(regs: &mut Regs, path: u64, argv: u64, envp: u64) -> Result<u64> {
    // Linux's limit on the arguments and environment together, a quarter
    // of the stack rlimit: glibc's ARG_MAX, by which xargs sizes its
    // batches. Past it, the new program's stack would outgrow its VMA.
    let mut room = mm::STACK_SIZE as usize / 4;
    let argv = user_strings(argv, &mut room)?;
    let envp = user_strings(envp, &mut room)?;
    let Some((entry, sp)) = exec(user::path(path)?, argv, envp, false)? else {
        return process::end_process(SIGSEGV); // killed by it, as Linux's
    };
    process::begin_new_exec();
    *regs = Regs::new(entry, sp);
    Ok(0)
}

/// Replace the current program with `path` (searched on PATH if asked
/// and it has no slash) and return its entry point and stack pointer.
/// Errors come before the old program is gone; None if the program can't
/// be loaded where Linux has given the old one up (`place`): the process
/// dies.
pub fn exec(
    path: &[u8],
    mut argv: Vec<Vec<u8>>,
    envp: Vec<Vec<u8>>,
    search: bool,
) -> Result<Option<(u64, u64)>> {
    let (mut program, mut found) = find_program(path, &envp, search)?;
    let execfn = found.clone(); // AT_EXECFN's: a script's path, not its interpreter's
    // A script names its interpreter on a `#!` line: run that, with the
    // script's path as an argument.
    let mut depth = 0;
    loop {
        let head = head(&program.file);
        let Some(line) = head.strip_prefix(b"#!") else { break };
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
        (program, found) = find_program(interp, &envp, false)?;
    }
    let elf = parse(program.file.clone()).ok_or(ENOEXEC)?;
    let interp = |path| parse(fs::path_at(AT_FDCWD as u64, path, true)?).ok_or(ENOEXEC);
    let ld = elf.interp.as_deref().map(interp).transpose()?;
    // Placed before the old space goes: Linux maps past its point of no
    // return, so a segment it can't map kills the process (SIGSEGV). The
    // interpreter, a shared object, goes in the highest room under the
    // stack, above the program and its heap (as `mm::find_gap` would find).
    let Some(at) = place(&elf, |_| Some(mm::PIE_BASE)) else { return Ok(None) };
    let room = |span| mm::MMAP_TOP.checked_sub(span).filter(|&start| start >= at.1);
    let Some(ld_at) = ld.as_ref().map_or(Some((0, 0)), |ld| place(ld, room)) else {
        return Ok(None);
    };

    let argv = Rc::new(argv);
    // From the old space, before it goes (`path` is in it).
    process::set_comm(path.rsplit(|&b| b == b'/').next().unwrap());
    mm::new_space(Rc::new(program), argv.clone());
    process::exec_ids(&elf.inode.borrow());
    let program = load_elf(&elf, at);
    mm::set_brk(program.end);
    // A dynamically linked program starts in its interpreter (ld.so),
    // which maps the libraries.
    let ld = ld.map(|ld| load_elf(&ld, ld_at));
    let (entry, interp_base) = ld.map_or((program.entry, 0), |ld| (ld.entry, ld.base));
    let sp = build_stack(&argv, &envp, &execfn, &program, interp_base);
    Ok(Some((entry, sp)))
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
        let s = user::cstr(s, 32 * frame::PAGE as usize, E2BIG)?;
        *room = room.checked_sub(s.len() + 1 + size_of::<u64>()).ok_or(E2BIG)?;
        strings.push(s.to_vec());
        ptr += 8;
    }
    Ok(strings)
}

/// The program file and its path, searching PATH if asked and the command
/// has no slash.
fn find_program(cmd: &[u8], envp: &[Vec<u8>], search: bool) -> Result<(Program, Vec<u8>)> {
    let is_program = |path: &[u8]| {
        let program = fs::program_at(path)?;
        let mode = program.file.borrow().mode();
        let ok = mode & S_IFMT == S_IFREG && mode & 0o111 != 0;
        ok.then(|| (program, path.to_vec())).ok_or(EACCES)
    };
    if !search || cmd.contains(&b'/') {
        return is_program(cmd);
    }
    let path = envp.iter().find_map(|e| e.strip_prefix(b"PATH=")).unwrap_or(b"");
    // One buffer for every entry's candidate, not a path made for each:
    // most miss (busybox's `true` is in the default PATH's sixth).
    let mut candidate = Vec::new();
    path.split(|&b| b == b':')
        .find_map(|dir| {
            candidate.clear();
            candidate.extend_from_slice(dir);
            candidate.push(b'/');
            candidate.extend_from_slice(cmd);
            is_program(&candidate).ok()
        })
        .ok_or(ENOENT)
}

/// The file's first page, where a #! line is, read where it is.
fn head(inode: &InodeRef) -> &'static [u8] {
    let inode = inode.borrow();
    let Body::File(_) = inode.body else { return &[] };
    let len = inode.stat.size.min(frame::PAGE) as usize;
    inode.page(0).map_or(&[], |page| &frame::bytes(page)[..len])
}

// ## ELF files

/// An ELF file, its headers, and the path in its PT_INTERP, if any.
struct Elf {
    inode: InodeRef,
    header: elf64_hdr,
    phdrs: Vec<elf64_phdr>,
    interp: Option<Vec<u8>>,
}

struct Loaded {
    base: u64,
    entry: u64,
    phdr: u64,
    phnum: u64,
    end: u64,
}

/// The headers of `inode`, if it is an x86-64 executable that loading can't
/// trip on: its headers in the file, a segment to load, and its program
/// headers found in memory (a broken file is ENOEXEC, not a kernel panic).
fn parse(inode: InodeRef) -> Option<Elf> {
    let file = inode.borrow();
    let Body::File(_) = file.body else { return None };
    let h: elf64_hdr = read(&file, 0);
    if file.stat.size < size_of::<elf64_hdr>() as u64 || !h.e_ident.starts_with(b"\x7fELF\x02") {
        return None;
    }
    let in_file = |end: Option<u64>| end.is_some_and(|end| end <= file.stat.size);
    let (size, n) = (h.e_phentsize as u64, h.e_phnum as u64);
    if !matches!(h.e_type as u32, ET_EXEC | ET_DYN)
        || h.e_machine as u32 != EM_X86_64
        || size < size_of::<elf64_phdr>() as u64
        || !in_file(h.e_phoff.checked_add(size * n))
    {
        return None;
    }
    let phdrs: Vec<elf64_phdr> = (0..n).map(|i| read(&file, h.e_phoff + i * size)).collect();
    let segment_in_file = |ph: &elf64_phdr| in_file(ph.p_offset.checked_add(ph.p_filesz));
    let headers_mapped =
        |ph: &elf64_phdr| ph.p_type == PT_PHDR || (ph.p_type == PT_LOAD && ph.p_offset == 0);
    let ok = phdrs.iter().any(|ph| ph.p_type == PT_LOAD)
        && phdrs.iter().all(|ph| ph.p_type != PT_INTERP || segment_in_file(ph))
        && phdrs.iter().any(headers_mapped);
    if !ok {
        return None;
    }
    let interp = phdrs.iter().find(|ph| ph.p_type == PT_INTERP).map(|ph| {
        let mut path = vec![0; ph.p_filesz as usize];
        file.read(ph.p_offset, &mut path);
        path.pop_if(|b| *b == 0);
        path
    });
    Some(Elf { inode: inode.clone(), header: h, phdrs, interp })
}

/// The struct at `offset` in an ELF file: a header, all integers.
fn read<T: Copy>(file: &fs::Inode, offset: u64) -> T {
    // SAFETY: `T` is an ELF header, integers alone, so zeros and any bytes
    // read into it are values (and below, the slice is `value`'s own bytes).
    let mut value = unsafe { core::mem::zeroed::<T>() };
    // SAFETY: as above.
    let bytes =
        unsafe { core::slice::from_raw_parts_mut((&raw mut value).cast::<u8>(), size_of::<T>()) };
    file.read(offset, bytes);
    value
}

/// Where `elf` loads, if Linux would map each of its segments: what its
/// addresses add (a shared object's put its lowest page at `dyn_at(span)`,
/// an executable's nothing), and its end. A segment's end must not pass
/// user space, as the file gives it (a shared object's too, as Linux's
/// check) and as loaded, its file part not be longer than it, and
/// its offset be its address's in a page, as Linux's mapping asks.
fn place(elf: &Elf, dyn_at: impl FnOnce(u64) -> Option<u64>) -> Option<(u64, u64)> {
    let (mut lo, mut hi) = (u64::MAX, 0);
    for ph in elf.phdrs.iter().filter(|ph| ph.p_type == PT_LOAD) {
        let aligned = ph.p_filesz == 0 || ph.p_offset % frame::PAGE == ph.p_vaddr % frame::PAGE;
        let end = ph.p_vaddr.saturating_add(ph.p_memsz);
        if !aligned || ph.p_filesz > ph.p_memsz || end > TASK_SIZE_MAX {
            return None;
        }
        (lo, hi) = (lo.min(ph.p_vaddr), hi.max(end));
    }
    let (lo, hi) = (lo & !(frame::PAGE - 1), hi.next_multiple_of(frame::PAGE));
    let base = match elf.header.e_type as u32 {
        ET_DYN => dyn_at(hi - lo)?.wrapping_sub(lo),
        _ => 0, // ET_EXEC (`parse`)
    };
    let end = base.wrapping_add(hi);
    (end <= TASK_SIZE_MAX).then_some((base, end))
}

/// Map each PT_LOAD segment from the file at its address plus `base`
/// (`place`'s, which checked them; its pages load on first touch), with
/// zeros for the rest of it (.bss), and its permissions.
fn load_elf(elf: &Elf, (base, end): (u64, u64)) -> Loaded {
    let header = elf.header;
    let loads = || elf.phdrs.iter().filter(|ph| ph.p_type == PT_LOAD);
    // Whole image pages map in place. A page two segments share is the
    // later's, as on Linux.
    for ph in loads() {
        let bit = |pf, prot| if ph.p_flags & pf != 0 { prot } else { 0 };
        let prot = bit(PF_R, PROT_READ) | bit(PF_W, PROT_WRITE) | bit(PF_X, PROT_EXEC);
        let addr = base.wrapping_add(ph.p_vaddr);
        let start = addr & !(frame::PAGE - 1);
        // A .bss-only segment has filesz 0, and its offset may be past EOF.
        let mut file_end = start;
        if ph.p_filesz > 0 {
            file_end = (addr + ph.p_filesz).next_multiple_of(frame::PAGE);
            let offset = ph.p_offset - (addr - start);
            mm::map_fixed(start, file_end, prot, mm::Map::private(elf.inode.clone(), offset));
        }
        let end = (addr + ph.p_memsz).next_multiple_of(frame::PAGE);
        if end > file_end {
            mm::map_fixed(file_end, end, prot, mm::Map::Anon);
        }
        // .bss starting mid-page: the rest of that page is zeros, not what
        // follows in the file; in a read-only segment, as on Linux (whose
        // zeroing faults there, the fault ignored), what follows.
        if ph.p_memsz > ph.p_filesz && ph.p_filesz > 0 && prot & PROT_WRITE != 0 {
            let tail = addr + ph.p_filesz;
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
        entry: base.wrapping_add(header.e_entry),
        phdr: base.wrapping_add(phdr),
        phnum: header.e_phnum as u64,
        end,
    }
}

// ## The first stack

/// Linux starts a program with sp at argc, then argv, envp, and auxv, each
/// NULL-terminated, with the strings, `execfn` (AT_EXECFN's: the path run),
/// and the 16 AT_RANDOM bytes above them. Build that below the stack's top.
fn build_stack(
    argv: &[Vec<u8>],
    envp: &[Vec<u8>],
    execfn: &[u8],
    elf: &Loaded,
    interp_base: u64,
) -> u64 {
    let top = mm::STACK_TOP;
    let random = top - 16;
    crate::pseudo::random(user::bytes_mut(random, 16).unwrap());
    // A string, NUL-terminated, at `at` on the stack just mapped (writable).
    let put = |at: u64, s: &[u8]| {
        let mem = user::bytes_mut(at, s.len() + 1).unwrap();
        mem[..s.len()].copy_from_slice(s);
        mem[s.len()] = 0;
    };
    let execfn_at = random - execfn.len() as u64 - 1;
    put(execfn_at, execfn);
    let strings: usize = argv.iter().chain(envp).map(|s| s.len() + 1).sum();
    let mut str_at = execfn_at - strings as u64;
    // The ids as exec's set-user-ID step left them.
    let cred = process::process().cred;
    let auxv = [
        (AT_PHDR, elf.phdr),
        (AT_PHENT, size_of::<elf64_phdr>() as u64),
        (AT_PHNUM, elf.phnum),
        (AT_PAGESZ, frame::PAGE),
        (AT_BASE, interp_base),
        (AT_ENTRY, elf.entry),
        (AT_UID, cred.ruid as u64),
        (AT_EUID, cred.euid as u64),
        (AT_GID, cred.rgid as u64),
        (AT_EGID, cred.egid as u64),
        // glibc's secure mode, for a set-user-ID program (sudo): ld.so
        // ignores LD_PRELOAD and the like.
        (AT_SECURE, (cred.ruid != cred.euid || cred.rgid != cred.egid) as u64),
        (AT_CLKTCK, 100),
        (AT_RANDOM, random),
        // uutils' coreutils, one program, picks the utility by its name.
        (AT_EXECFN, execfn_at),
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
            put(str_at, s);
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
