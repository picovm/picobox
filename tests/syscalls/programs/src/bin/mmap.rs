//! A mapping larger than the VM's RAM works as long as little of it is
//! touched: pages are allocated on first use. /proc/self/maps lists the
//! mappings (glibc finds the main thread's stack there, GraalVM its image).
//! Two processes mapping a file shared see each other's writes (mvnd's
//! client and daemon meet so), and so do a process and its fork sharing
//! anonymous memory. A file read into, or written from, a mapping of
//! itself not touched yet faults it in from that same file.

#![no_std]
#![no_main]

use guest::errno::*;
use guest::linux::*;

guest::entry!(main);

const SIZE: u64 = 1 << 30;

// Writes 1 at rdi and returns 0; the SIGSEGV handler below skips the
// 3-byte store and returns 1.
core::arch::global_asm!(".global poke", "poke:", "xor eax, eax", "mov byte ptr [rdi], 1", "ret");
unsafe extern "C" {
    fn poke(at: *mut u8) -> u64;
}

extern "C" fn skip(_: i32, _: *const u64, uc: *mut u64) {
    // mcontext's rax and rip.
    unsafe {
        *uc.add(5 + 13) = 1;
        *uc.add(5 + 16) += 3;
    }
}

/// `pages` pages written, then made read-only: a write to each faults,
/// none through a stale writable TLB entry. Prints how many faulted.
fn read_only(pages: u64) {
    let (prot, flags) = (PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS);
    let at = guest::syscall6(__NR_mmap, 0, pages * 4096, prot as u64, flags as u64, !0, 0) as u64;
    let page = |i: u64| (at + i * 4096) as *mut u8;
    (0..pages).for_each(|i| unsafe { page(i).write_volatile(1) });
    guest::sigaction(SIGSEGV, skip as *const () as u64, SA_SIGINFO);
    guest::syscall3(__NR_mprotect, at, pages * 4096, PROT_READ as u64);
    let faulted = (0..pages).filter(|&i| unsafe { poke(page(i)) } == 1).count();
    guest::sigaction(SIGSEGV, 0, 0); // SIG_DFL
    guest::syscall3(__NR_munmap, at, pages * 4096, 0);
    guest::println!("{pages} pages made read-only, written: {faulted} faulted");
}

/// One page of 16 unmapped and another made read-only: the pages beside
/// each, in the same 8-entry line of the page table wherever the mapping
/// is, keep what was written and stay writable, in the parent and in a
/// fork. Prints how many each reads as written and which writes faulted
/// (a bit a page).
fn edges() {
    let (prot, flags) = (PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS);
    let at = guest::syscall6(__NR_mmap, 0, 16 * 4096, prot as u64, flags as u64, !0, 0) as u64;
    let page = |i: u64| (at + i * 4096) as *mut u8;
    (0..16).for_each(|i| unsafe { page(i).write_volatile(i as u8 + 1) });
    guest::syscall3(__NR_munmap, page(3) as u64, 4096, 0);
    guest::syscall3(__NR_mprotect, page(10) as u64, 4096, PROT_READ as u64);
    let kept = || (0..16).filter(|&i| i != 3 && unsafe { page(i).read_volatile() } == i as u8 + 1);
    let pid = guest::fork();
    if pid == 0 {
        guest::exit(kept().count() as u64);
    }
    let (parent, child) = (kept().count(), guest::wait(pid) >> 8);
    guest::sigaction(SIGSEGV, skip as *const () as u64, SA_SIGINFO);
    let faulted = (0..16).filter(|&i| unsafe { poke(page(i)) } == 1).fold(0u16, |m, i| m | 1 << i);
    guest::sigaction(SIGSEGV, 0, 0); // SIG_DFL
    guest::syscall3(__NR_munmap, at, 16 * 4096, 0);
    guest::println!("edges: {parent} and {child} of 15 kept, writes faulted {faulted:#b}");
}

// getpid by a `syscall` at rdi, from which the program falls off into the
// page after; the SIGSEGV handler `back` returns here.
core::arch::global_asm!(".global syscall_at", "syscall_at:", "mov eax, 39", "call rdi", "ret");
unsafe extern "C" {
    fn syscall_at(at: u64) -> u64;
}

extern "C" fn back(_: i32, _: *const u64, uc: *mut u64) {
    // mcontext's rsp and rip: pop the return address `call` pushed.
    unsafe {
        let rsp = uc.add(5 + 15);
        *uc.add(5 + 16) = *(*rsp as *const u64);
        *rsp += 8;
    }
}

/// The program's half ends a page short of 2^47, as Linux's: the page
/// below 2^47 can't be mapped (a syscall at its end would return to a rip
/// past the half, which sysret faults on in the kernel), and a syscall at
/// the end of the page before returns.
fn top() {
    const LAST: u64 = (1 << 47) - 4096;
    let (rwx, anon) = (PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS);
    let fixed = (anon | MAP_FIXED) as u64;
    let past = guest::syscall6(__NR_mmap, LAST, 4096, rwx as u64, fixed, u64::MAX, 0);
    // The page before: the stack's top here, likely free on the host.
    let page = LAST - 4096;
    let mut resident = [0u8];
    let mapped = guest::syscall3(__NR_mincore, page, 4096, resident.as_mut_ptr() as u64) == 0;
    if mapped {
        guest::syscall3(__NR_mprotect, page, 4096, rwx as u64);
    } else {
        guest::syscall6(__NR_mmap, page, 4096, rwx as u64, fixed, u64::MAX, 0);
    }
    let at = (LAST - 2) as *mut [u8; 2];
    let kept = unsafe { at.read() };
    unsafe { at.write([0x0f, 0x05]) }; // syscall
    guest::sigaction(SIGSEGV, back as *const () as u64, SA_SIGINFO);
    let pid = unsafe { syscall_at(at as u64) };
    guest::sigaction(SIGSEGV, 0, 0); // SIG_DFL
    unsafe { at.write(kept) };
    if mapped {
        guest::syscall3(__NR_mprotect, page, 4096, (PROT_READ | PROT_WRITE) as u64);
    } else {
        guest::syscall3(__NR_munmap, page, 4096, 0);
    }
    let ok = pid as i64 == guest::syscall3(__NR_getpid, 0, 0, 0);
    guest::println!("the last page: mapped {past}; a syscall at the end of the one before: {ok}");
}

/// mincore over 96 TiB mapped (reserved, PROT_NONE), into a vector of one
/// page: EFAULT once the vector ends, and at once (each page's mapping
/// was looked up, and then each page past the vector absorbed: minutes).
fn huge_mincore() {
    let huge = 3u64 << 45;
    let flags = (MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE) as u64;
    let range = guest::syscall6(__NR_mmap, 0, huge, PROT_NONE as u64, flags, !0, 0) as u64;
    let rw = (PROT_READ | PROT_WRITE) as u64;
    let vec = guest::syscall6(__NR_mmap, 0, 4096, rw, (MAP_PRIVATE | MAP_ANONYMOUS) as u64, !0, 0);
    let r = guest::syscall3(__NR_mincore, range, huge, vec as u64);
    guest::println!("mincore over 96 TiB into a page: EFAULT {}", -r == EFAULT as i64);
    guest::syscall3(__NR_munmap, range, huge, 0);
}

fn main() -> u64 {
    if guest::args().nth(1) == Some(c"mincore") {
        huge_mincore();
        return 0;
    }
    let (prot, flags) = (PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS);
    let mmap =
        |len: u64| guest::syscall6(__NR_mmap, 0, len, prot as u64, flags as u64, u64::MAX, 0);
    // The first mapping, kept: right below the stack here.
    mmap(4096);
    // Under the TLB's page-by-page flush (one page and a few) and past it.
    // Past it, a missing flush passes here on our host: the
    // other pages' entries seem gone without it.
    read_only(1);
    read_only(4);
    read_only(64);
    edges();
    let base = mmap(SIZE) as *mut u64;
    let mut sum = 0;
    for i in 0..16 {
        let p = unsafe { base.byte_add((i * (SIZE / 16)) as usize) };
        unsafe { p.write(i) };
        sum += unsafe { p.read() } + unsafe { p.add(1).read() }; // the rest reads as zero
    }
    guest::println!("sum {sum}");
    guest::println!("munmap {}", guest::syscall3(__NR_munmap, base as u64, SIZE, 0));
    let again = mmap(4096) as *mut u64;
    guest::println!("fresh page reads {}", unsafe { again.read() });
    // Unmapped past the TLB's page-by-page flush and mapped again at the
    // same place: the new pages read as zero, none as the old.
    const PAGES: u64 = 64;
    let old = mmap(PAGES * 4096) as u64;
    let page = |i: u64| (old + i * 4096) as *mut u8;
    (0..PAGES).for_each(|i| unsafe { page(i).write_volatile(1) });
    guest::syscall3(__NR_munmap, old, PAGES * 4096, 0);
    let fixed = (flags | MAP_FIXED) as u64;
    guest::syscall6(__NR_mmap, old, PAGES * 4096, prot as u64, fixed, u64::MAX, 0);
    let stale = (0..PAGES).filter(|&i| unsafe { page(i).read_volatile() } != 0).count();
    guest::println!("pages of a mapping gone, read again: {stale}");
    // MAP_FIXED_NOREPLACE (Wine's loader): EEXIST over a mapping, else
    // the address asked for.
    let noreplace = (flags | MAP_FIXED_NOREPLACE) as u64;
    let over = guest::syscall6(__NR_mmap, old, 4096, prot as u64, noreplace, u64::MAX, 0) as i64;
    guest::println!("MAP_FIXED_NOREPLACE over a mapping: {over}");
    guest::syscall3(__NR_munmap, old, 4096, 0);
    let free = guest::syscall6(__NR_mmap, old, 4096, prot as u64, noreplace, u64::MAX, 0) as u64;
    guest::println!("MAP_FIXED_NOREPLACE at a free page: the page asked for {}", free == old);

    // MADV_DONTNEED drops a private page: it is gone (mincore) and reads
    // as zero again. Past a mapping, mincore is ENOMEM.
    unsafe { again.write(9) };
    let advice = MADV_DONTNEED as u64;
    guest::syscall6(__NR_madvise, again as u64, 4096, advice, 0, 0, 0);
    let mut resident = [9u8];
    let mincore =
        |p: u64, v: &mut [u8; 1]| guest::syscall3(__NR_mincore, p, 4096, v.as_mut_ptr() as u64);
    mincore(again as u64, &mut resident);
    guest::println!("dropped page resident: {}", resident[0]);
    guest::println!("after MADV_DONTNEED: {}", unsafe { again.read() });
    mincore(again as u64, &mut resident);
    guest::println!("touched page resident: {}", resident[0]);
    let unmapped = -mincore(base as u64, &mut resident) == ENOMEM as i64;
    guest::println!("mincore past a mapping: ENOMEM {unmapped}");
    huge_mincore();

    // sysinfo: as much RAM free as there is, or less (the values differ).
    let mut si = [0xaaaa_aaaa_aaaa_aaaau64; 14];
    let ok = guest::syscall3(__NR_sysinfo, si.as_mut_ptr() as u64, 0, 0);
    let (total, free, unit) = (si[4], si[5], si[13] as u32 as u64);
    guest::println!("sysinfo {ok}: {}", free > 0 && free <= total && unit >= 1);
    // Its padding (after procs and pad, and after mem_unit) is zeros, over
    // what the buffer held: the same bytes on every build.
    let padding = [si[10] >> 32, si[13] >> 32];
    guest::println!("sysinfo's padding: {padding:?}");
    // getcpu: without it the JVM calls the vsyscall page, which isn't there.
    let (mut cpu, mut node) = (u32::MAX, u32::MAX);
    let ok = guest::syscall3(__NR_getcpu, &raw mut cpu as u64, &raw mut node as u64, 0);
    guest::println!("getcpu {ok}: {}", cpu < 4096 && node < 4096);
    // /proc/cpuinfo names CPU 0 and SSE3 ("pni": Debian's chromium checks).
    let mut info = [0u8; 8192];
    let fd = guest::open(c"/proc/cpuinfo", O_RDONLY) as u64;
    let n = guest::read(fd, &mut info).max(0) as usize;
    guest::close(fd);
    let has = |s: &[u8]| info[..n].windows(s.len()).any(|w| w == s);
    guest::println!("cpuinfo: {} {}", has(b"processor\t: 0\n"), has(b" pni"));
    // A limit asked for into read-only memory is EFAULT (Chromium checks
    // its protected memory so).
    let ro = guest::syscall6(__NR_mmap, 0, 4096, PROT_READ as u64, flags as u64, u64::MAX, 0);
    let limit = guest::syscall4(__NR_prlimit64, 0, RLIMIT_NOFILE as u64, 0, ro as u64);
    guest::println!("prlimit into read-only memory: EFAULT {}", ro > 0 && -limit == EFAULT as i64);
    // So is the CPU mask asked for into NULL (numpy 1.16's OpenBLAS asks so).
    let mask = guest::syscall3(__NR_sched_getaffinity, 0, 128, 0);
    guest::println!("sched_getaffinity into NULL: {mask}");
    // A mask shorter than a long is EINVAL; a longer one gets the CPUs'
    // (the host has more CPUs than the guest, so only success compares).
    let mut cpus = [0u8; 128];
    let affinity =
        |len: u64| guest::syscall3(__NR_sched_getaffinity, 0, len, cpus.as_mut_ptr() as u64);
    let [none, short, long, longer] = [0, 4, 8, 128].map(affinity);
    guest::println!(
        "sched_getaffinity of 0, 4 bytes: {none} {short}; of 8, 128: {} {}",
        long > 0,
        longer > 0
    );

    // mremap: growing keeps the contents, wherever the mapping goes.
    unsafe { again.write(42) };
    let _blocker = mmap(4096); // likely right after, so it must move
    let grown =
        guest::syscall6(__NR_mremap, again as u64, 4096, 4 * 4096, MREMAP_MAYMOVE as u64, 0, 0)
            as *mut u64;
    let last = unsafe { grown.byte_add(3 * 4096) };
    unsafe { last.write(7) };
    guest::println!("grown: {} {}", unsafe { grown.read() }, unsafe { last.read() });
    // A move of more than 2 MiB with a hole of more than 2 MiB in it: so
    // the new range has a 2 MiB run whose first pages are missing, wherever
    // it goes. Every page written reads as written, the rest as zero.
    const MOVED: u64 = 1200;
    let pages = mmap(MOVED * 4096) as u64;
    let written = |i: u64| !(300..900).contains(&i);
    (0..MOVED)
        .filter(|&i| written(i))
        .for_each(|i| unsafe { *((pages + i * 4096) as *mut u64) = i });
    let _blocker = mmap(4096);
    let flags = MREMAP_MAYMOVE as u64;
    let moved = guest::syscall6(__NR_mremap, pages, MOVED * 4096, MOVED * 4096 + 4096, flags, 0, 0);
    let read = |i: u64| unsafe { *((moved as u64 + i * 4096) as *const u64) };
    let right = (0..MOVED).filter(|&i| read(i) == if written(i) { i } else { 0 }).count();
    guest::println!("moved {}: {right} of {MOVED} pages as they were", moved as u64 != pages);
    let shrunk = guest::syscall6(__NR_mremap, grown as u64, 4 * 4096, 4096, 0, 0, 0);
    guest::println!("shrunk in place: {}, still {}", shrunk == grown as i64, unsafe {
        grown.read()
    });
    // Errors that must leave the mapping as it was.
    let zero = guest::syscall6(__NR_mremap, grown as u64, 0, 4096, MREMAP_MAYMOVE as u64, 0, 0);
    let rw = (PROT_READ | PROT_WRITE) as u64;
    let unaligned = guest::syscall3(__NR_mprotect, grown as u64 + 1, 4096, rw);
    let einval = |r: i64| -r == EINVAL as i64;
    guest::println!(
        "mremap of 0 bytes: EINVAL {}; unaligned mprotect: EINVAL {}; still {}",
        einval(zero),
        einval(unaligned),
        unsafe { grown.read() }
    );
    // A length past the end of memory is EINVAL, rounded up or not, and
    // so is a break there (it stays where it was).
    let huge = u64::MAX;
    let may = MREMAP_MAYMOVE as u64;
    let munmap = guest::syscall3(__NR_munmap, grown as u64, huge, 0);
    let past = guest::syscall3(__NR_munmap, grown as u64, 1 << 62, 0);
    let madvise = guest::syscall3(__NR_madvise, grown as u64, huge, MADV_DONTNEED as u64);
    let to_huge = guest::syscall6(__NR_mremap, grown as u64, 4096, huge, may, 0, 0);
    let from_huge = guest::syscall6(__NR_mremap, grown as u64, huge, 4096, may, 0, 0);
    let mmap_huge = mmap(huge - 4095);
    let brk = guest::syscall3(__NR_brk, 0, 0, 0);
    let brk_huge = guest::syscall3(__NR_brk, huge - 1, 0, 0);
    guest::println!(
        "huge lengths: mmap ENOMEM {}; munmap {} {}, madvise {}, mremap {} {}: EINVAL; brk stays {}; still {}",
        -mmap_huge == ENOMEM as i64,
        einval(munmap),
        einval(past),
        einval(madvise),
        einval(to_huge),
        einval(from_huge),
        brk_huge == brk,
        unsafe { grown.read() }
    );

    // A mapped file whose name is gone is listed too.
    let fd = guest::open(c"data/m", O_RDWR | O_CREAT) as u64;
    guest::write(fd, &[1; 4096]);
    let at = AT_FDCWD as u64;
    let file = guest::syscall6(__NR_mmap, 0, 4096, PROT_READ as u64, MAP_PRIVATE as u64, fd, 0);
    guest::syscall3(__NR_unlinkat, at, c"data/m".as_ptr() as u64, 0);
    // Mappings side by side, alike, are one (malloc maps each big block).
    let lines = || {
        let mut buf = [0u8; 16384];
        let fd = guest::open(c"/proc/self/maps", O_RDONLY) as u64;
        let n = guest::read(fd, &mut buf);
        guest::close(fd);
        buf[..n.max(0) as usize].iter().filter(|&&b| b == b'\n').count()
    };
    let before = lines();
    for _ in 0..64 {
        mmap(4096);
    }
    guest::println!("64 mappings alike, as at most 2 more: {}", lines() <= before + 2);
    // A reservation made writable a page at a time, as glibc's arenas grow
    // their heaps, is two mappings, not one a page; a page of it made
    // read-only and back joins it again.
    let before = lines();
    let anon = (MAP_PRIVATE | MAP_ANONYMOUS) as u64;
    let heap = guest::syscall6(__NR_mmap, 0, 64 << 12, PROT_NONE as u64, anon, u64::MAX, 0) as u64;
    let protect = |page: u64, prot: u32| {
        guest::syscall3(__NR_mprotect, heap + (page << 12), 4096, prot as u64);
    };
    for page in 0..32 {
        protect(page, PROT_READ | PROT_WRITE);
    }
    let grown = lines() - before;
    protect(8, PROT_READ);
    protect(8, PROT_READ | PROT_WRITE);
    let back = lines() - before;
    guest::println!("a reservation grown a page at a time: {grown} more mappings, {back} after");
    let mut maps = [0u8; 8192];
    let fd = guest::open(c"/proc/self/maps", O_RDONLY);
    let n = guest::read(fd as u64, &mut maps).max(0) as usize;
    // The line holding `addr`: its length and permissions.
    let line = |addr: u64| {
        let lines = maps[..n].split(|&b| b == b'\n');
        let hex =
            |s: &[u8]| s.iter().fold(0, |a, &c| a * 16 + (c as char).to_digit(16).unwrap() as u64);
        lines.filter(|l| l.len() > 30).find_map(|l| {
            let dash = l.iter().position(|&b| b == b'-').unwrap();
            let space = l.iter().position(|&b| b == b' ').unwrap();
            let (start, end) = (hex(&l[..dash]), hex(&l[dash + 1..space]));
            (start..end)
                .contains(&addr)
                .then(|| (end - start, core::str::from_utf8(&l[space + 1..space + 5]).unwrap()))
        })
    };
    let perms = |addr: u64| line(addr).map(|(_, p)| p);
    let local = 0u8;
    guest::println!(
        "maps: stack {:?}, code {:?}",
        perms(&raw const local as u64),
        perms(main as *const () as u64)
    );
    guest::println!("unlinked file mapped: {:?}", perms(file as u64));
    // Memory mapped below the stack doesn't join it.
    let stack = line(&raw const local as u64).map(|(len, _)| len);
    guest::println!("the stack's mapping at most 8 MiB: {}", stack.is_some_and(|n| n <= 8 << 20));

    let fd = guest::open(c"data/shared", O_RDWR | O_CREAT) as u64;
    guest::write(fd, &[0; 4096]);
    let shared = (PROT_READ | PROT_WRITE) as u64;
    let map = || guest::syscall6(__NR_mmap, 0, 4096, shared, MAP_SHARED as u64, fd, 0) as *mut u64;
    let mine = map();
    unsafe { mine.write_volatile(1) };
    // An fd is an int: its register's upper half is ignored (Chromium's
    // shared memory leaves garbage there).
    let garbage = 0x21 << 32;
    let alias = guest::syscall6(__NR_mmap, 0, 4096, shared, MAP_SHARED as u64, fd | garbage, 0);
    guest::println!("fd with its upper half set: {}", unsafe { (alias as *const u64).read() });
    let copy = guest::syscall3(__NR_dup, fd, 0, 0) as u64;
    guest::println!("closed so: {}", guest::syscall3(__NR_close, copy | garbage, 0, 0));
    let pid = guest::fork();
    if pid == 0 {
        let theirs = map();
        unsafe { theirs.add(1).write_volatile(theirs.read_volatile() + 41) };
        unsafe { mine.add(2).write_volatile(7) }; // inherited, still shared
        guest::exit(0);
    }
    guest::wait(pid);
    let word = |i| unsafe { mine.add(i).read_volatile() };
    guest::println!("shared mapping, the child's writes: {} {}", word(1), word(2));
    // A read far past the file's end in a shared mapping of it: SIGBUS,
    // for the process alone, as Linux's (it had ended the environment).
    let pid = guest::fork();
    if pid == 0 {
        let far = guest::syscall6(__NR_mmap, 0, 4096, shared, MAP_SHARED as u64, fd, 1 << 40);
        unsafe { (far as *const u64).read_volatile() };
        guest::exit(0);
    }
    let signal = guest::wait(pid) & 0x7f;
    guest::println!("a read far past the file in a shared mapping: signal {signal}");
    // A write() shows in the mapping, and the mapping's writes in read(),
    // while it is mapped and after.
    guest::syscall4(__NR_pwrite64, fd, [9u8; 8].as_ptr() as u64, 8, 24);
    guest::println!("after pwrite: {}", word(3) == u64::from_ne_bytes([9; 8]));
    unsafe { mine.write_volatile(5) };
    let mut back = [0u64; 3];
    guest::syscall4(__NR_pread64, fd, back.as_mut_ptr() as u64, 24, 0);
    guest::println!("read while mapped: {back:?}");
    // Python's mmap.flush: astropy's FITS tests fail on its warning if it
    // can't.
    let msync = guest::syscall3(__NR_msync, mine as u64, 4096, MS_SYNC as u64);
    guest::println!("msync: {msync}");
    guest::syscall3(__NR_munmap, mine as u64, 4096, 0);
    let mut back = [0u64; 3];
    guest::syscall4(__NR_pread64, fd, back.as_mut_ptr() as u64, 24, 0);
    guest::println!("written back: {back:?}");
    // A file open only to read maps shared, but not writable, at mmap or
    // by mprotect after (EACCES), where a write would change the file; a
    // private mapping of it is writable.
    let path = c"data/read-only".as_ptr() as u64;
    let flags = (O_WRONLY | O_CREAT) as u64;
    let made = guest::syscall4(__NR_openat, AT_FDCWD as u64, path, flags, 0o644) as u64;
    guest::write(made, &[0; 4096]);
    guest::close(made);
    let ro = guest::open(c"data/read-only", O_RDONLY) as u64;
    let map =
        |prot: u64, flags: u32| guest::syscall6(__NR_mmap, 0, 4096, prot, flags as u64, ro, 0);
    let eacces = |r: i64| -r == EACCES as i64;
    let writable = map(shared, MAP_SHARED);
    let read = map(PROT_READ as u64, MAP_SHARED);
    let made_writable = guest::syscall3(__NR_mprotect, read as u64, 4096, shared);
    let private = map(shared, MAP_PRIVATE);
    guest::println!(
        "open to read, shared and writable: EACCES {}, made so: EACCES {}; private: {}",
        eacces(writable),
        eacces(made_writable),
        private > 0
    );
    guest::close(ro);

    // Shared anonymous memory is shared across fork, pages touched before
    // it and after (Python's mmap.mmap(-1, n), then os.fork), and
    // /proc/self/maps names it as Linux does.
    let anon = (MAP_SHARED | MAP_ANONYMOUS) as u64;
    let both = guest::syscall6(__NR_mmap, 0, 2 * 4096, shared, anon, u64::MAX, 0) as *mut u64;
    unsafe { both.write_volatile(1) };
    let pid = guest::syscall6(__NR_clone, SIGCHLD as u64, 0, 0, 0, 0, 0);
    if pid == 0 {
        unsafe { both.write_volatile(both.read_volatile() + 1) };
        unsafe { both.byte_add(4096).write_volatile(3) };
        guest::exit(0);
    }
    guest::syscall6(__NR_wait4, pid as u64, 0, 0, 0, 0, 0);
    let seen = unsafe { [both.read_volatile(), both.byte_add(4096).read_volatile()] };
    guest::println!("shared anonymous mapping, after the child's writes: {seen:?}");
    let mut maps = [0u8; 8192];
    let fd = guest::open(c"/proc/self/maps", O_RDONLY) as u64;
    let n = guest::read(fd, &mut maps).max(0) as usize;
    guest::close(fd);
    let named = maps[..n].split(|&b| b == b'\n').any(|l| l.ends_with(b" /dev/zero (deleted)"));
    guest::println!("in maps as /dev/zero (deleted): {named}");

    // Mappings of one file in a row, and of two files between each other,
    // each listed by its own file's path (maps finds a path once a run).
    let file = |name: &core::ffi::CStr| {
        let fd = guest::open(name, O_RDWR | O_CREAT) as u64;
        guest::write(fd, &[0; 2 * 4096]);
        fd
    };
    let (a, b) = (file(c"data/a"), file(c"data/b"));
    let room = mmap(5 * 4096) as u64;
    let fixed = (MAP_PRIVATE | MAP_FIXED) as u64;
    // Each apart from its neighbours: its protection, or its offset.
    let runs = [
        (a, PROT_READ, 0),
        (a, PROT_READ | PROT_WRITE, 1),
        (b, PROT_READ, 0),
        (a, PROT_READ, 0),
        (a, PROT_READ, 0),
    ];
    for (i, (fd, prot, page)) in runs.into_iter().enumerate() {
        let at = room + i as u64 * 4096;
        guest::syscall6(__NR_mmap, at, 4096, prot as u64, fixed, fd, page * 4096);
    }
    let fd = guest::open(c"/proc/self/maps", O_RDONLY) as u64;
    let n = guest::read(fd, &mut maps).max(0) as usize;
    guest::close(fd);
    // The lines in address order: each file's name, its path's last byte.
    let mut names = [0u8; 5];
    let mut count = 0;
    for l in maps[..n].split(|&b| b == b'\n') {
        let ours = l.ends_with(b"/data/a") || l.ends_with(b"/data/b");
        if ours && count < names.len() {
            names[count] = *l.last().unwrap();
            count += 1;
        }
    }
    guest::println!(
        "five mappings of two files, named: {:?}",
        core::str::from_utf8(&names[..count])
    );
    guest::close(a);
    guest::close(b);

    // A read of one page of a private file mapping maps those around it
    // too, read-only (as Linux's fault-around does; natively, mincore
    // counts the file's pages in the page cache, mapped or not). Page i of
    // the file holds i + 1.
    const WINDOW: usize = 8 * 4096;
    let fd = guest::open(c"data/around", O_RDWR | O_CREAT) as u64;
    for i in 0..16 {
        guest::write(fd, &[i + 1; 4096]);
    }
    let room = mmap(4 * WINDOW as u64) as u64;
    let aligned = room.next_multiple_of(WINDOW as u64);
    let map = |at: u64, prot: u32, offset: u64| {
        let fixed = (MAP_PRIVATE | MAP_FIXED) as u64;
        guest::syscall6(__NR_mmap, at, WINDOW as u64, prot as u64, fixed, fd, offset)
    };
    map(aligned, PROT_READ, 0);
    unsafe { (aligned as *const u8).read_volatile() };
    let mut resident = [0u8; 8];
    guest::syscall3(__NR_mincore, aligned, WINDOW as u64, resident.as_mut_ptr() as u64);
    guest::println!("file pages mapped after a read of one: {}", resident.iter().sum::<u8>());
    // Writable, from the file's page 8: a page written stays the copy when
    // a read maps its neighbours, and a neighbour written is copied too.
    let rw = aligned + WINDOW as u64;
    map(rw, PROT_READ | PROT_WRITE, WINDOW as u64);
    let page = |i: u64| (rw + i * 4096) as *mut u8;
    unsafe { page(3).write_volatile(99) };
    guest::syscall3(__NR_madvise, rw, 4096, MADV_DONTNEED as u64);
    let first = unsafe { page(0).read_volatile() };
    unsafe { page(1).write_volatile(77) };
    let bytes =
        [first, unsafe { page(1).read() }, unsafe { page(3).read() }, unsafe { page(5).read() }];
    let mut file = [0u8; 2];
    guest::syscall4(__NR_pread64, fd, file.as_mut_ptr() as u64, 1, 9 * 4096);
    guest::syscall4(__NR_pread64, fd, file[1..].as_mut_ptr() as u64, 1, 11 * 4096);
    guest::println!("private file mapping around a read: {bytes:?}, the file {file:?}");
    // Shared, the same: a read maps those around it, and a write to one of
    // them is the file's.
    let shared_map = rw + WINDOW as u64;
    let fixed = (MAP_SHARED | MAP_FIXED) as u64;
    let rw_prot = (PROT_READ | PROT_WRITE) as u64;
    guest::syscall6(__NR_mmap, shared_map, WINDOW as u64, rw_prot, fixed, fd, 0);
    let first = unsafe { (shared_map as *const u8).read_volatile() };
    guest::syscall3(__NR_mincore, shared_map, WINDOW as u64, resident.as_mut_ptr() as u64);
    let around = resident.iter().sum::<u8>();
    unsafe { ((shared_map + 2 * 4096) as *mut u8).write_volatile(55) };
    guest::syscall4(__NR_pread64, fd, file.as_mut_ptr() as u64, 1, 2 * 4096);
    guest::println!("shared file mapping: {first}, {around} pages mapped, the file {}", file[0]);
    guest::close(fd);

    // Reads at the last page a 2 MiB page table maps and at the first the
    // next one does, each faulting the window around it in, which stays in
    // its own table (page i of the file holds i % 251 + 1).
    const TABLE: u64 = 2 << 20;
    let pages = TABLE / 4096 + 8;
    let fd = guest::open(c"data/across", O_RDWR | O_CREAT) as u64;
    for i in 0..pages {
        guest::write(fd, &[(i % 251) as u8 + 1; 4096]);
    }
    let start = (mmap(3 * TABLE) as u64).next_multiple_of(TABLE);
    let fixed = (MAP_PRIVATE | MAP_FIXED) as u64;
    guest::syscall6(__NR_mmap, start, pages * 4096, PROT_READ as u64, fixed, fd, 0);
    let read = |i: u64| unsafe { ((start + i * 4096) as *const u8).read_volatile() };
    let edges = [read(TABLE / 4096 - 1), read(TABLE / 4096), read(0), read(pages - 1)];
    let all = (0..pages).all(|i| read(i) == (i % 251) as u8 + 1);
    guest::println!("a file mapping across page tables: {edges:?}, every page as written: {all}");
    guest::close(fd);

    // A shared mapping of a file from the image: a write through it is in
    // the file; unlinked, it still takes writes. One of a file the run
    // made, cut to nothing and grown again, reads zeros (one of a file from
    // the image keeps its pages, unlike Linux's).
    let fd = guest::open(c"data/hello.txt", O_RDWR) as u64;
    let p = guest::syscall6(__NR_mmap, 0, 4096, shared, MAP_SHARED as u64, fd, 0) as *mut u8;
    unsafe { p.write_volatile(b'J') };
    let mut hello = [0u8; 5];
    guest::syscall4(__NR_pread64, fd, hello.as_mut_ptr() as u64, 5, 0);
    guest::println!("image file, shared: {:?}", core::str::from_utf8(&hello));
    let cut = c"data/cut".as_ptr() as u64;
    let flags = (O_RDWR | O_CREAT) as u64;
    let made = guest::syscall4(__NR_openat, AT_FDCWD as u64, cut, flags, 0o644) as u64;
    guest::write(made, &[1; 4096]);
    let q = guest::syscall6(__NR_mmap, 0, 4096, shared, MAP_SHARED as u64, made, 0) as *mut u8;
    unsafe { q.write_volatile(3) };
    guest::syscall3(__NR_ftruncate, made, 0, 0);
    guest::syscall3(__NR_ftruncate, made, 4096, 0);
    guest::println!("cut and grown, mapped: {}", unsafe { q.read_volatile() });
    let at = AT_FDCWD as u64;
    guest::syscall3(__NR_unlinkat, at, c"data/hello.txt".as_ptr() as u64, 0);
    unsafe { p.add(1).write_volatile(1) };
    guest::syscall3(__NR_munmap, p as u64, 4096, 0);
    guest::println!("unlinked, written, unmapped");

    // A file read into, or written from, a mapping of itself not touched
    // yet: the copy faults the page in from the same file. Page i of the
    // file holds i + 1, page 4 zeros.
    let fd = guest::open(c"data/self", O_RDWR | O_CREAT) as u64;
    for i in 0..5 {
        guest::write(fd, &[if i < 4 { i + 1 } else { 0 }; 4096]);
    }
    let page = |flags: u32, prot: u32, index: u64| {
        let p = guest::syscall6(__NR_mmap, 0, 4096, prot as u64, flags as u64, fd, index * 4096);
        p as *mut u8
    };
    let (rw, ro) = (PROT_READ | PROT_WRITE, PROT_READ);
    let ends = |p: *mut u8| unsafe { (p.read(), p.add(4095).read()) };
    let mut seen = [(0, 0); 4];
    // read and pread into private and shared mappings, of a page they
    // overwrite with another's bytes.
    let p = page(MAP_PRIVATE, rw, 0);
    guest::syscall3(__NR_lseek, fd, 4096, SEEK_SET as u64);
    let n = guest::syscall3(__NR_read, fd, p as u64, 4096);
    seen[0] = ends(p);
    let p = page(MAP_PRIVATE, rw, 0);
    let pn = guest::syscall4(__NR_pread64, fd, p as u64, 4096, 2 * 4096);
    seen[1] = ends(p);
    let p = page(MAP_SHARED, rw, 3);
    let sn = guest::syscall3(__NR_read, fd, p as u64, 4096); // from page 2, where read left it
    seen[2] = ends(p);
    let p = page(MAP_SHARED, rw, 2);
    let spn = guest::syscall4(__NR_pread64, fd, p as u64, 4096, 0);
    seen[3] = ends(p);
    guest::println!("read into a mapping of the file: {n} {pn} {sn} {spn}, the pages {seen:?}");
    // write and pwrite from private and shared mappings, each to another
    // page, which changes (the file is [1, 2, 1, 3, 0] now).
    guest::syscall3(__NR_lseek, fd, 4096, SEEK_SET as u64);
    let n = guest::syscall3(__NR_write, fd, page(MAP_PRIVATE, ro, 3) as u64, 4096);
    let pn = guest::syscall4(__NR_pwrite64, fd, page(MAP_PRIVATE, ro, 4) as u64, 4096, 0);
    let sn = guest::syscall3(__NR_write, fd, page(MAP_SHARED, ro, 1) as u64, 4096); // to page 2
    let spn = guest::syscall4(__NR_pwrite64, fd, page(MAP_SHARED, rw, 0) as u64, 4096, 3 * 4096);
    let mut file = [0u8; 5];
    for (i, b) in file.iter_mut().enumerate() {
        guest::syscall4(__NR_pread64, fd, b as *mut u8 as u64, 1, i as u64 * 4096 + 4095);
    }
    guest::println!("write from a mapping of the file: {n} {pn} {sn} {spn}, the file {file:?}");
    // splice's offset in a mapping of the file it reads (page 4's zeros):
    // it copies through a buffer of its own, so this holds it to that.
    let off = page(MAP_PRIVATE, rw, 4) as u64;
    let (r, w) = guest::pipe(0);
    let n = guest::syscall6(__NR_splice, fd, off, w, 0, 8, 0);
    let mut bytes = [0u8; 8];
    guest::read(r, &mut bytes);
    let after = unsafe { (off as *const u64).read() };
    guest::println!("splice with its offset in a mapping of the file: {n} {bytes:?}, at {after}");
    // Last: it leaves the stack in two mappings here, not Linux's one.
    top();
    0
}
