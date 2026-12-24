//! Starting a program: find it, load its ELF file, build its initial
//! stack, and take a set-user-ID program's ids.

use crate::arch::Regs;
use crate::fs::{self, Body, Program, Vnode, VnodeRef};
use crate::{Result, frame, mm, task, uaccess};
use alloc::rc::Rc;
use alloc::vec::Vec;
use linux_raw_sys::auxvec::*;
use linux_raw_sys::elf_uapi::*;
use linux_raw_sys::errno::*;
use linux_raw_sys::general::*;
use picobox_abi::PAGE_SIZE;

// ## execve

/// How many #! lines exec follows (Linux's BINPRM_MAX_RECURSION).
const MAX_INTERPRETERS: u32 = 4;

/// Linux's limit on the arguments and environment together (each string,
/// its NUL, and its pointer): a quarter of the stack rlimit, glibc's
/// ARG_MAX (xargs sizes its batches by it).
const ARG_ROOM: usize = mm::STACK_SIZE as usize / 4;

/// Linux's limit on one of those strings: an agent's command can be a
/// whole file.
const MAX_ARG_STRLEN: usize = 32 * PAGE_SIZE as usize;

pub fn execve(regs: &mut Regs, path: u64, argv: u64, envp: u64) -> Result<u64> {
    let mut room = ARG_ROOM;
    let argv = user_strings(argv, &mut room)?;
    let envp = user_strings(envp, &mut room)?;
    // Where the program couldn't be placed, the process is killed with
    // SIGSEGV, as on Linux.
    let Some(started) = exec(uaccess::path(path)?, argv, envp)? else {
        task::end_process(SIGSEGV);
        return Ok(0);
    };
    task::begin_new_exec();
    *regs = started;
    Ok(0)
}

pub fn init() -> Result<Option<Regs>> {
    let init = [b"/", picobox_abi::INIT_NAME.as_bytes()].concat();
    let argv = [init.as_slice(), b"\0"].concat();
    exec(&init, (argv, 1), (Vec::new(), 0))
}

// The stack needs the string count as well as the NUL-terminated bytes.
type Args = (Vec<u8>, usize);

/// Replace the current program with the one at `path` and return its
/// first registers: its entry point and stack pointer. Errors come before
/// the old program is gone. Returns None if the program can't be loaded
/// at a point where Linux has already given the old one up (`load_range`),
/// so the process dies.
fn exec(path: &[u8], (mut argv, mut argc): Args, (envp, envc): Args) -> Result<Option<Regs>> {
    let mut program = program_file(path)?;
    let execfn = [path, b"\0"].concat(); // AT_EXECFN's: a script's path, not its interpreter's
    // A script names its interpreter on a `#!` line: run that, with the
    // script's path as an argument.
    for depth in 0.. {
        let file = program.file.borrow();
        let head = head(&file);
        let Some(line) = head.strip_prefix(b"#!") else { break };
        if depth == MAX_INTERPRETERS {
            return Err(ELOOP);
        }
        let line = line.split(|&b| b == b'\n' || b == 0).next().unwrap().trim_ascii();
        let (interp, arg) = match line.iter().position(u8::is_ascii_whitespace) {
            Some(i) => (&line[..i], Some(line[i..].trim_ascii())),
            None => (line, None),
        };
        // The first script replaces argv[0], even if argv was empty.
        // Each later script already heads the argument list.
        let (script, tail) = if depth == 0 {
            let tail = argv.splitn(2, |&b| b == 0).nth(1).unwrap_or_default();
            argc = argc.max(1);
            (execfn.as_slice(), tail)
        } else {
            (&[][..], argv.as_slice())
        };
        argc += 1 + usize::from(arg.is_some());
        argv = match arg {
            Some(arg) => [interp, b"\0", arg, b"\0", script, tail].concat(),
            None => [interp, b"\0", script, tail].concat(),
        };
        let path_len = interp.len();
        drop(file);
        program = program_file(&argv[..path_len])?;
    }
    let elf = parse(&program.file).ok_or(ENOEXEC)?;
    let ld = match elf.interp.as_deref() {
        Some(path) => Some(parse(&fs::lookup_at(AT_FDCWD as u64, path, true)?).ok_or(ENOEXEC)?),
        None => None,
    };
    // Placed before the old space goes. The interpreter, a shared object,
    // goes in the highest room under the stack, above the program and its
    // heap (where `mm::find_gap` would find room).
    let Some((base, end)) = load_range(&elf, |_| Some(mm::PIE_BASE)) else { return Ok(None) };
    let room = |span| mm::MMAP_TOP.checked_sub(span).filter(|&start| start >= end);
    let ld_base = match &ld {
        Some(ld) => {
            let Some((base, _)) = load_range(ld, room) else { return Ok(None) };
            base
        }
        None => 0, // AT_BASE 0: no interpreter
    };

    let argv = Rc::new(argv);
    // From the old space, before it goes (`path` is in it).
    task::set_comm(path.rsplit(|&b| b == b'/').next().unwrap());
    mm::replace_space(Rc::new(program), argv.clone());
    exec_ids(&elf.vnode.borrow());
    let (entry, phdr) = load_elf(&elf, base);
    mm::set_brk(end);
    // A dynamically linked program starts in its interpreter (ld.so),
    // which maps the libraries; with none, its base is 0.
    let ld_entry = ld.map(|ld| load_elf(&ld, ld_base).0);
    let sp = build_stack((&argv, argc), (&envp, envc), &execfn, &elf, entry, phdr, ld_base);
    Ok(Some(Regs::new(ld_entry.unwrap_or(entry), sp)))
}

/// Set the ids after execve of `vnode`. A set-user-ID program runs as the
/// file's owner (sudo checks that it is root), and the saved uid becomes
/// the effective one. A set-group-ID program's group isn't taken.
fn exec_ids(vnode: &Vnode) {
    let perm = vnode.perm();
    if perm.mode & (S_ISGID | S_IXGRP) == (S_ISGID | S_IXGRP) {
        missing!("set-group-ID exec (not taken)");
    }
    let cred = &mut task::process().cred;
    if perm.mode & S_ISUID != 0 {
        cred.euid = perm.uid;
    }
    cred.suid = cred.euid;
}

/// A NULL-terminated array of strings from the program (argv, envp), or
/// none if the array is NULL. Each string and its pointer are taken from
/// `room`, failing with E2BIG past it.
fn user_strings(mut ptr: u64, room: &mut usize) -> Result<Args> {
    let mut count = 0;
    let mut strings = Vec::new();
    while ptr != 0 {
        let s = uaccess::read_struct::<u64>(ptr)?;
        if s == 0 {
            break;
        }
        let s = uaccess::cstr(s, MAX_ARG_STRLEN, E2BIG)?;
        *room = room.checked_sub(s.len() + 1 + size_of::<u64>()).ok_or(E2BIG)?;
        // Use all the space in the heap's power-of-two size class.
        let needed = strings.len() + s.len() + 1;
        if needed > strings.capacity() {
            strings.reserve_exact(needed.next_power_of_two() - strings.len());
        }
        strings.extend_from_slice(s);
        strings.push(0);
        count += 1;
        ptr += size_of::<u64>() as u64;
    }
    Ok((strings, count))
}

/// The program file at `path`, if it is a regular file with an exec bit.
fn program_file(path: &[u8]) -> Result<Program> {
    let program = fs::program_at(path)?;
    let mode = program.file.borrow().mode();
    let ok = mode & S_IFMT == S_IFREG && mode & (S_IXUSR | S_IXGRP | S_IXOTH) != 0;
    ok.then_some(program).ok_or(EACCES)
}

/// The file's first page, where a #! line would be, read in place.
fn head(vnode: &Vnode) -> &[u8] {
    let Body::File(_) = vnode.body else { return &[] };
    let len = vnode.stat.size.min(PAGE_SIZE) as usize;
    vnode.file().frame(0).map_or(&[], |page| &frame::bytes(page)[..len])
}

// ## ELF files

/// An ELF file, its headers, and the path in its PT_INTERP, if any.
struct Elf {
    vnode: VnodeRef,
    header: elf64_hdr,
    phdrs: Vec<elf64_phdr>,
    interp: Option<Vec<u8>>,
}

/// The headers of `vnode`, if it is an x86-64 executable that loading
/// can't trip on: its headers are in the file, it has a segment to load,
/// and its program headers are found in memory (a broken file is ENOEXEC,
/// not a kernel panic).
fn parse(vnode: &VnodeRef) -> Option<Elf> {
    let file = vnode.borrow();
    let Body::File(_) = file.body else { return None };
    let h: elf64_hdr = read(&file, 0);
    if file.stat.size < size_of::<elf64_hdr>() as u64 || !h.e_ident.starts_with(b"\x7fELF\x02") {
        return None;
    }
    let in_file = |end: Option<u64>| end.is_some_and(|end| end <= file.stat.size);
    let phdr_size = h.e_phentsize as u64;
    let phdr_count = h.e_phnum as u64;
    if !matches!(h.e_type as u32, ET_EXEC | ET_DYN)
        || h.e_machine as u32 != EM_X86_64
        || phdr_size < size_of::<elf64_phdr>() as u64
        || !in_file(h.e_phoff.checked_add(phdr_size * phdr_count))
    {
        return None;
    }
    let phdr_at = |i| read(&file, h.e_phoff + i * phdr_size);
    let phdrs: Vec<elf64_phdr> = (0..phdr_count).map(phdr_at).collect();
    let segment_in_file = |ph: &elf64_phdr| in_file(ph.p_offset.checked_add(ph.p_filesz));
    let headers_mapped =
        |ph: &elf64_phdr| ph.p_type == PT_PHDR || (ph.p_type == PT_LOAD && ph.p_offset == 0);
    // An interpreter's path is read whole, so it must be at most PATH_MAX,
    // as on Linux, because a sparse file's size bounds nothing.
    let interp_read = |ph: &elf64_phdr| segment_in_file(ph) && ph.p_filesz <= PATH_MAX as u64;
    let ok = phdrs.iter().any(|ph| ph.p_type == PT_LOAD)
        && phdrs.iter().all(|ph| ph.p_type != PT_INTERP || interp_read(ph))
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
    Some(Elf { vnode: vnode.clone(), header: h, phdrs, interp })
}

/// The struct at `offset` in an ELF file: a header, all integers.
fn read<T: Copy>(file: &Vnode, offset: u64) -> T {
    let mut bytes = [0; size_of::<elf64_hdr>()]; // the larger header read (phdr: 56)
    file.read(offset, &mut bytes[..size_of::<T>()]);
    // SAFETY: `T` is an ELF header, integers alone (no padding, bool, or
    // reference): any bytes (a short file's zeros too) are one, read
    // unaligned from the start of `bytes`, which is at least its size.
    unsafe { bytes.as_ptr().cast::<T>().read_unaligned() }
}

/// Where `elf` loads, if Linux would map each of its segments: the offset
/// added to its addresses (for a shared object, what puts its lowest page
/// at `dyn_at(span)`; for an executable, 0), and its end. As Linux checks,
/// a segment must not pass user space nor, as loaded, the stack's bottom;
/// its file part must not be longer than the segment nor end past the
/// largest file; and its offset within a page must equal its address's.
fn load_range(elf: &Elf, dyn_at: impl FnOnce(u64) -> Option<u64>) -> Option<(u64, u64)> {
    let (mut lo, mut hi) = (u64::MAX, 0);
    for ph in elf.phdrs.iter().filter(|ph| ph.p_type == PT_LOAD) {
        let aligned = ph.p_filesz == 0 || ph.p_offset % PAGE_SIZE == ph.p_vaddr % PAGE_SIZE;
        let end = ph.p_vaddr.saturating_add(ph.p_memsz);
        // Its file part must not pass the largest file (i64::MAX), which
        // Linux's mmap refuses, because a fault adds to its offset.
        let file_end = ph.p_offset.checked_add(ph.p_filesz);
        let past_files = ph.p_filesz > 0 && file_end.is_none_or(|e| e > i64::MAX as u64);
        if !aligned || ph.p_filesz > ph.p_memsz || end > mm::TASK_SIZE_MAX || past_files {
            return None;
        }
        (lo, hi) = (lo.min(ph.p_vaddr), hi.max(end));
    }
    let (lo, hi) = (lo & !(PAGE_SIZE - 1), hi.next_multiple_of(PAGE_SIZE));
    let base = match elf.header.e_type as u32 {
        ET_DYN => dyn_at(hi - lo)?.wrapping_sub(lo),
        _ => 0, // ET_EXEC (`parse`)
    };
    let end = base.wrapping_add(hi);
    (end <= mm::MMAP_TOP).then_some((base, end))
}

/// A write to memory the exec just mapped (.bss, the stack), which fails
/// only when RAM runs out. Half done, with the old program gone, the exec
/// can't return an error, so the run ends.
fn fresh<T>(written: Result<T>) -> T {
    written.unwrap_or_else(|_| frame::out_of_memory())
}

/// Map each PT_LOAD segment from the file at its address plus `base`
/// (`load_range` checked them), with zeros for .bss. Returns its entry
/// point and where its program headers are.
fn load_elf(elf: &Elf, base: u64) -> (u64, u64) {
    let loads = || elf.phdrs.iter().filter(|ph| ph.p_type == PT_LOAD);
    // Whole image pages map in place. A page two segments share is the
    // later's, as on Linux.
    for ph in loads() {
        let bit = |pf, prot| if ph.p_flags & pf != 0 { prot } else { 0 };
        let prot = bit(PF_R, PROT_READ) | bit(PF_W, PROT_WRITE) | bit(PF_X, PROT_EXEC);
        let addr = base.wrapping_add(ph.p_vaddr);
        let start = addr & !(PAGE_SIZE - 1);
        // A .bss-only segment has filesz 0, and its offset may be past EOF.
        let mut file_end = start;
        if ph.p_filesz > 0 {
            file_end = (addr + ph.p_filesz).next_multiple_of(PAGE_SIZE);
            let offset = ph.p_offset - (addr - start);
            let map = mm::Map::Private { vnode: elf.vnode.clone(), offset };
            mm::map_fixed(start, file_end, prot, map);
        }
        let end = (addr + ph.p_memsz).next_multiple_of(PAGE_SIZE);
        if end > file_end {
            mm::map_fixed(file_end, end, prot, mm::Map::Anon);
        }
        // .bss starting mid-page: the rest of that page is zeros, not what
        // follows in the file. In a read-only segment it is what follows, as
        // on Linux (whose zeroing faults there, and the fault is ignored).
        if ph.p_memsz > ph.p_filesz && ph.p_filesz > 0 && prot & PROT_WRITE != 0 {
            let tail = addr + ph.p_filesz;
            fresh(uaccess::bytes_mut(tail, (file_end - tail) as usize)).fill(0);
        }
    }
    // Where the program headers are in memory: PT_PHDR says, or else the
    // segment that maps the file from offset 0 has them at e_phoff.
    let phdr = match elf.phdrs.iter().find(|ph| ph.p_type == PT_PHDR) {
        Some(ph) => ph.p_vaddr,
        None => loads().find(|ph| ph.p_offset == 0).unwrap().p_vaddr + elf.header.e_phoff,
    };
    (base.wrapping_add(elf.header.e_entry), base.wrapping_add(phdr))
}

// ## The first stack

/// Build the first stack below its top, as Linux starts a program: sp at
/// argc, then argv, envp, and auxv, each NULL-terminated, with the strings,
/// `execfn` (AT_EXECFN), and the 16 AT_RANDOM bytes above them.
fn build_stack(
    (argv, argc): (&[u8], usize),
    (envp, envc): (&[u8], usize),
    execfn: &[u8],
    elf: &Elf,
    entry: u64,
    phdr: u64,
    interp_base: u64,
) -> u64 {
    let random = mm::STACK_TOP - 16;
    crate::pseudo::random(fresh(uaccess::bytes_mut(random, 16)));
    let execfn_at = random - execfn.len() as u64;
    fresh(uaccess::write_struct(execfn_at, execfn));
    let mut str_at = execfn_at - (argv.len() + envp.len()) as u64;
    // The ids as exec's set-user-ID step left them.
    let cred = task::process().cred;
    let auxv = [
        (AT_PHDR, phdr),
        (AT_PHENT, size_of::<elf64_phdr>() as u64),
        (AT_PHNUM, elf.header.e_phnum as u64),
        (AT_PAGESZ, PAGE_SIZE),
        (AT_BASE, interp_base),
        (AT_ENTRY, entry),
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
        // The smallest signal stack. Without it, glibc's ld.so estimates one
        // from CPUID 0xd.0, a VM exit on every exec.
        (AT_MINSIGSTKSZ, crate::signal::MAX_FRAME_SIZE),
        (AT_NULL, 0),
    ];
    let slots = 1 + (argc + 1) + (envc + 1) + 2 * auxv.len();
    let sp = (str_at - slots as u64 * 8) & !15; // 16-byte aligned, as the ABI starts a program
    // The stack just mapped: writable.
    let words = fresh(uaccess::bytes_mut(sp, slots * 8));
    let mut slot = 0;
    let mut push = |v: u64| {
        words[slot * 8..][..8].copy_from_slice(&v.to_le_bytes());
        slot += 1;
    };
    push(argc as u64);
    for mut bytes in [argv, envp] {
        fresh(uaccess::write_struct(str_at, bytes));
        while !bytes.is_empty() {
            push(str_at);
            let string = core::ffi::CStr::from_bytes_until_nul(bytes).unwrap();
            let len = string.to_bytes_with_nul().len();
            str_at += len as u64;
            bytes = &bytes[len..];
        }
        push(0);
    }
    for (key, value) in auxv {
        push(key as u64);
        push(value);
    }
    sp
}
