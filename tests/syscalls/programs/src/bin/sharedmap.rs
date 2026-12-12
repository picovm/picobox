//! Two processes sharing a file's pages the way Wine 10+ shares its
//! session memory (server/mapping.c, ntdll's map_file_into_view): the
//! server makes a temporary file, grows it (a byte written past the end,
//! then truncated back), unlinks it, and maps it MAP_SHARED to write; the
//! client gets the fd over a unix socket (SCM_RIGHTS) and maps it to read,
//! MAP_PRIVATE (Wine counts on Linux showing a file's later changes in a
//! private mapping's pages not written), or MAP_SHARED. Each sees the
//! other's writes, a page the client read before the server first wrote
//! it too, and so after the server grows the file and maps the new part.
//! Then a mapping far past a file's end, which the kernel can't write.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::net::{AF_UNIX, SCM_RIGHTS, SOCK_STREAM, SOL_SOCKET};
use guest::{println, syscall3, syscall6};

guest::entry!(main);

const PAGE: u64 = 4096;
/// The session mapping's first size, 64 KiB, and its size grown.
const FIRST: u64 = 16 * PAGE;
const GROWN: u64 = 24 * PAGE;

/// Wine's grow_file: a byte past the new end, then truncated to it.
fn grow(fd: u64, size: u64) {
    syscall6(__NR_pwrite64, fd, [0u8].as_ptr() as u64, 1, size, 0, 0);
    syscall3(__NR_ftruncate, fd, size, 0);
}

fn map(len: u64, prot: u32, flags: u32, fd: u64, offset: u64) -> *mut u64 {
    syscall6(__NR_mmap, 0, len, prot as u64, flags as u64, fd, offset) as *mut u64
}

/// The u64 at the start of page `page` of a mapping.
fn at(base: *mut u64, page: u64) -> *mut u64 {
    base.wrapping_add((page * PAGE / 8) as usize)
}

fn peek(base: *mut u64, page: u64) -> u64 {
    unsafe { at(base, page).read_volatile() }
}

fn poke(base: *mut u64, page: u64, value: u64) {
    unsafe { at(base, page).write_volatile(value) }
}

/// A byte on `fd`, to say a step is done; then waits for the other's.
fn step(to: u64, from: u64) {
    guest::write(to, b"s");
    guest::read(from, &mut [0]);
}

fn send_fd(socket: u64, fd: u64) {
    let control = [20, SOL_SOCKET as u64 | (SCM_RIGHTS as u64) << 32, fd];
    let iov = [b"f".as_ptr() as u64, 1];
    let msg = [0, 0, iov.as_ptr() as u64, 1, control.as_ptr() as u64, 24, 0];
    syscall6(__NR_sendmsg, socket, msg.as_ptr() as u64, 0, 0, 0, 0);
}

fn recv_fd(socket: u64) -> u64 {
    let mut byte = [0u8];
    let mut control = [0u64; 4];
    let iov = [byte.as_mut_ptr() as u64, 1];
    let msg = [0, 0, iov.as_ptr() as u64, 1, control.as_mut_ptr() as u64, 32, 0];
    syscall6(__NR_recvmsg, socket, msg.as_ptr() as u64, 0, 0, 0, 0);
    control[2] & 0xffff_ffff
}

fn main() -> u64 {
    let mut fds = [0u32; 2];
    let fds_at = fds.as_mut_ptr() as u64;
    syscall6(__NR_socketpair, AF_UNIX as u64, SOCK_STREAM as u64, 0, fds_at, 0, 0);
    let (server_end, client_end) = (fds[0] as u64, fds[1] as u64);
    // Steps alternate: the server's pipe says the server is done, the
    // client's the client.
    let (server_done_r, server_done_w) = guest::pipe(0);
    let (client_done_r, client_done_w) = guest::pipe(0);
    let rw = PROT_READ | PROT_WRITE;
    if guest::fork() == 0 {
        let fd = recv_fd(client_end);
        guest::read(server_done_r, &mut [0]);
        let private = map(FIRST, PROT_READ, MAP_PRIVATE, fd, 0);
        let shared = map(FIRST, rw, MAP_SHARED, fd, 0);
        // Page 0 the server wrote; page 5 it hasn't yet: both read now.
        println!("client: page 0 {:#x} {:#x}", peek(private, 0), peek(shared, 0));
        println!("client: page 5 before {} {}", peek(private, 5), peek(shared, 5));
        poke(shared, 2, 0xc2);
        step(client_done_w, server_done_r);
        println!("client: page 5 after {:#x} {:#x}", peek(private, 5), peek(shared, 5));
        println!("client: page 0 again {:#x} {:#x}", peek(private, 0), peek(shared, 0));
        // A read of the part grown, before the server maps and writes it.
        let grown = map(GROWN - FIRST, PROT_READ, MAP_PRIVATE, fd, FIRST);
        println!("client: grown page before {}", peek(grown, 1));
        step(client_done_w, server_done_r);
        println!("client: grown pages after {:#x} {:#x}", peek(grown, 0), peek(grown, 1));
        // The whole file again, as Wine maps a block from an offset to the end.
        let whole = map(GROWN, PROT_READ, MAP_PRIVATE, fd, 0);
        println!("client: whole {:#x} {:#x}", peek(whole, 5), peek(whole, 17));
        guest::exit(0);
    }
    let fd = guest::open(c"data/tmpmap", O_RDWR | O_CREAT | O_EXCL) as u64;
    grow(fd, FIRST);
    syscall3(__NR_unlinkat, AT_FDCWD as u64, c"data/tmpmap".as_ptr() as u64, 0);
    let shared = map(FIRST, rw, MAP_SHARED, fd, 0);
    poke(shared, 0, 0xa0);
    send_fd(server_end, fd);
    guest::write(server_done_w, b"s");
    guest::read(client_done_r, &mut [0]);
    println!("server: page 2 {:#x}", peek(shared, 2));
    poke(shared, 5, 0xa5);
    poke(shared, 0, 0xb0);
    // Grown as Wine's grow_session_mapping, the new part mapped on its
    // own once the client has read it.
    grow(fd, GROWN);
    step(server_done_w, client_done_r);
    let grown = map(GROWN - FIRST, rw, MAP_SHARED, fd, FIRST);
    poke(grown, 0, 0xd0);
    poke(grown, 1, 0xd1);
    guest::write(server_done_w, b"s");
    guest::wait(-1);
    past_the_end();
    0
}

/// Far past the end of a file: the kernel's own write there, a signal's
/// frame on a stack there or a child's tid, finds no page (Linux's
/// SIGBUS, which a kernel's access takes as EFAULT): the process is
/// killed by SIGSEGV, as for a stack it can't write, and the child runs
/// on, its tid not written.
fn past_the_end() {
    const FAR: u64 = 1 << 46;
    let path = c"data/far";
    let fd = guest::open(path, O_RDWR | O_CREAT | O_EXCL) as u64;
    syscall3(__NR_unlinkat, AT_FDCWD as u64, path.as_ptr() as u64, 0);
    let far = map(FIRST, PROT_READ | PROT_WRITE, MAP_SHARED, fd, FAR);
    let child = guest::fork();
    if child == 0 {
        let stack = [far as u64, 0, FIRST]; // stack_t: where, flags, size
        syscall3(__NR_sigaltstack, stack.as_ptr() as u64, 0, 0);
        guest::sigaction(SIGUSR1, on_stack as *const () as u64, SA_ONSTACK);
        syscall3(__NR_kill, syscall3(__NR_getpid, 0, 0, 0) as u64, SIGUSR1 as u64, 0);
        guest::exit(1);
    }
    println!("a signal's frame far past the end: status {:#x}", guest::wait(child));
    let flags = (CLONE_CHILD_SETTID | SIGCHLD) as u64;
    let child = guest::syscall6(__NR_clone, flags, 0, 0, far as u64, 0, 0);
    if child == 0 {
        guest::exit(7);
    }
    println!("a child's tid far past the end: status {:#x}", guest::wait(child));
}

extern "C" fn on_stack() {}
