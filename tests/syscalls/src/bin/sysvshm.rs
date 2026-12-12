//! System V shared memory as X's MIT-SHM uses it (Xvfb, x11vnc): a
//! segment made, attached, shared with a fork, counted by shm_nattch,
//! attached read-only, and removed while attached, gone at its last
//! detach. IPC_PRIVATE's alone: a key is the kernel's ENOSYS.

#![no_std]
#![no_main]

use guest::linux::*;
use guest::{println, syscall3};

guest::entry!(main);

const IPC_PRIVATE: u64 = 0;
const IPC_CREAT: u64 = 0o1000;
const IPC_RMID: u64 = 0;
const IPC_STAT: u64 = 2;
const SHM_RDONLY: u64 = 0o10000;
const SIZE: u64 = 3 * 4096 + 100;

/// IPC_STAT's result, and the fields of struct shmid64_ds that X's
/// MIT-SHM reads: whether its owner and creator are this process's user
/// (Xvfb checks a client's access by them), its mode, size, and
/// attachments. The mode's permission bits alone: Linux adds SHM_DEST once
/// it is removed, which nothing reads.
fn stat(id: i64) -> (i64, bool, u64, u64, u64) {
    let mut ds = [0u64; 14];
    let ret = syscall3(__NR_shmctl, id as u64, IPC_STAT, ds.as_mut_ptr() as u64);
    let euid = syscall3(__NR_geteuid, 0, 0, 0) as u64;
    let mine = ds[0] >> 32 == euid && ds[1] >> 32 == euid; // uid, cuid
    (ret, mine, (ds[2] >> 32) & 0o777, ds[6], ds[11])
}

fn attach(id: i64, flags: u64) -> *mut u64 {
    syscall3(__NR_shmat, id as u64, 0, flags) as *mut u64
}

fn main() -> u64 {
    let id = syscall3(__NR_shmget, IPC_PRIVATE, SIZE, IPC_CREAT | 0o600);
    println!("created: {}", id >= 0);
    println!("new: {:?}", stat(id));
    let shared = attach(id, 0);
    unsafe { shared.add(3 * 512).write_volatile(0x5a) }; // its last page
    println!("attached: {:?}", stat(id));
    let child = guest::fork();
    if child == 0 {
        println!(
            "child sees {:#x}, attached {}",
            unsafe { shared.add(3 * 512).read() },
            stat(id).4
        );
        unsafe { shared.write_volatile(0xc0) };
        guest::exit(0);
    }
    guest::wait(child);
    println!("parent sees {:#x}, attached {}", unsafe { shared.read() }, stat(id).4);
    // Read-only: a write is SIGSEGV's.
    let child = guest::fork();
    if child == 0 {
        let read_only = attach(id, SHM_RDONLY);
        println!("read-only reads {:#x}", unsafe { read_only.read() });
        unsafe { read_only.write_volatile(1) };
        guest::exit(0);
    }
    // The signal alone: whether a core is dumped is the host's setting.
    println!("read-only write: signal {}", guest::wait(child) & 0x7f);
    // Removed while attached: it stays until its last detach.
    println!("removed: {}", syscall3(__NR_shmctl, id as u64, IPC_RMID, 0));
    println!("after removal: {:?}", stat(id));
    println!("not a segment: {}", syscall3(__NR_shmdt, shared as u64 + 4096, 0, 0));
    println!("detached: {}", syscall3(__NR_shmdt, shared as u64, 0, 0));
    println!("after detach: {:?}", stat(id).0);
    println!("detached again: {}", syscall3(__NR_shmdt, shared as u64, 0, 0));
    println!("size 0: {}", syscall3(__NR_shmget, IPC_PRIVATE, 0, IPC_CREAT));
    // Shared memory not a segment's, at its start.
    let flags = (MAP_SHARED | MAP_ANONYMOUS) as u64;
    let other = guest::syscall6(__NR_mmap, 0, 4096, 3, flags, u64::MAX, 0);
    println!("shared memory not a segment's: {}", syscall3(__NR_shmdt, other as u64, 0, 0));
    // IPC_STAT into the segment's own attachment, untouched yet.
    let id = syscall3(__NR_shmget, IPC_PRIVATE, 4096, IPC_CREAT | 0o600);
    let into = attach(id, 0);
    let ret = syscall3(__NR_shmctl, id as u64, IPC_STAT, into as u64);
    println!("IPC_STAT into itself: {ret}, size {}", unsafe { into.add(6).read() });
    syscall3(__NR_shmctl, id as u64, IPC_RMID, 0);
    0
}
