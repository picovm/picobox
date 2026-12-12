//! What isn't supported fails as Linux would, or is ignored, and is logged:
//! an unknown syscall (-ENOSYS, exits 38), and the flags, options, and
//! commands of other calls that aren't there, each asked so the host acts
//! on none. Two flags ignored print what they gave: a receive's
//! MSG_WAITALL (with MSG_DONTWAIT, so it returns what is there on Linux
//! too) and mmap's MAP_32BIT (where it maps is not printed).

#![no_std]
#![no_main]

use guest::errno::*;
use linux_raw_sys::general::*;
use linux_raw_sys::net::{AF_INET, AF_PACKET, SO_RCVTIMEO, SO_SNDTIMEO, SOCK_DGRAM, SOCK_RAW};
use linux_raw_sys::net::{AF_UNIX, MSG_DONTWAIT, MSG_WAITALL};
use linux_raw_sys::net::{SO_LINGER, SO_REUSEADDR, SOCK_STREAM, SOL_SOCKET, SOL_TCP, TCP_MAXSEG};

guest::entry!(main);

fn main() -> u64 {
    let _ = guest::stat(c"/proc/no-such-file", 0);
    let _ = guest::stat(c"/proc/no-such-file", 0);
    let _ = guest::stat(c"/dev/no-such-device", 0);
    let _ = guest::syscall3(__NR_socket, AF_PACKET as u64, SOCK_RAW as u64, 0);
    let mut fds = [0u32; 2];
    let (inet, stream) = (AF_INET as u64, SOCK_STREAM as u64);
    let _ = guest::syscall6(__NR_socketpair, inet, stream, 0, fds.as_mut_ptr() as u64, 0, 0);
    // A datagram socket's bind, to 127.0.0.1 and port 0 (a sockaddr_in:
    // the family, the port, the address).
    let mut addr = [0u8; 16];
    addr[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    addr[4..8].copy_from_slice(&[127, 0, 0, 1]);
    let udp = guest::syscall3(__NR_socket, inet, SOCK_DGRAM as u64, 0) as u64;
    let _ = guest::syscall3(__NR_bind, udp, addr.as_ptr() as u64, 16);
    // A network device's hardware address, asked of a socket (Wine's
    // ipconfig): a struct ifreq, the device's name first.
    const SIOCGIFHWADDR: u64 = 0x8927;
    let mut ifreq = [0u8; 40];
    ifreq[..2].copy_from_slice(b"lo");
    let _ = guest::syscall3(__NR_ioctl, udp, SIOCGIFHWADDR, ifreq.as_mut_ptr() as u64);
    // A request of none of the kernel's on a file not a terminal
    // (FS_IOC_FIEMAP, which cp asks), ENOTTY.
    const FS_IOC_FIEMAP: u64 = 0xc020660b;
    let file = guest::open(c"/dev/null", O_RDONLY) as u64;
    let _ = guest::syscall3(__NR_ioctl, file, FS_IOC_FIEMAP, 0);
    // An ICMP stream, which would be a TCP one here (an ICMP datagram
    // socket is a ping socket, the host's).
    const IPPROTO_ICMP: u64 = 1;
    let _ = guest::syscall3(__NR_socket, inet, stream, IPPROTO_ICMP);
    // On no fd, so the host allocates nothing.
    let _ = guest::syscall6(__NR_fallocate, u64::MAX, 0, 0, 4096, 0, 0);
    let _ = guest::syscall3(__NR_arch_prctl, 0x9999, 0, 0);
    // The same with an address past the program's half: EINVAL still, as
    // Linux checks the address only for a code that sets a base.
    if -guest::syscall3(__NR_arch_prctl, 0x9998, u64::MAX, 0) != EINVAL as i64 {
        return 7;
    }
    let _ = guest::syscall6(__NR_futex, 0, 99, 0, 0, 0, 0);
    // A wake of bit 1 alone, taken as of any (none waits: 0 either way).
    let word = 0u32;
    let wake = (FUTEX_WAKE_BITSET | FUTEX_PRIVATE_FLAG) as u64;
    let _ = guest::syscall6(__NR_futex, (&raw const word) as u64, wake, 1, 0, 0, 1);
    let dir = guest::open(c"/", O_RDONLY) as u64;
    let _ = guest::syscall3(__NR_lseek, dir, 0, 99);
    let _ = guest::syscall3(__NR_fcntl, dir, 9999, 0);
    let _ = guest::syscall3(__NR_fcntl, dir, F_OFD_GETLK as u64, 0);
    let _ = guest::syscall3(__NR_getpgid, 999_999, 0, 0);
    const PR_CAP_AMBIENT: u64 = 47;
    const PR_GET_PDEATHSIG: u64 = 2;
    let _ = guest::syscall3(__NR_prctl, PR_CAP_AMBIENT, 0, 0);
    let _ = guest::syscall3(__NR_prctl, PR_GET_PDEATHSIG, 0, 0);
    let (old, new) = (c"/no-such-file", c"/no-such-file-either");
    let at = AT_FDCWD as u64;
    let exchange = RENAME_EXCHANGE as u64;
    let _ = guest::syscall6(
        __NR_renameat2,
        at,
        old.as_ptr() as u64,
        at,
        new.as_ptr() as u64,
        exchange,
        0,
    );
    // preadv2 at the file's position (-1), and pwritev2 with a flag
    // (RWF_HIPRI): neither there yet.
    let none = [0u64, 0];
    let _ = guest::syscall6(__NR_preadv2, 0, none.as_ptr() as u64, 1, u64::MAX, 0, 0);
    let _ = guest::syscall6(__NR_pwritev2, 1, none.as_ptr() as u64, 1, 0, 0, 1);
    // faccessat2's flags: AT_SYMLINK_NOFOLLOW is ignored, AT_EACCESS changes
    // nothing (no ids are checked), so only the first is logged.
    let root = c"/".as_ptr() as u64;
    for flag in [AT_SYMLINK_NOFOLLOW, AT_EACCESS] {
        let _ = guest::syscall4(__NR_faccessat2, at, root, F_OK as u64, flag as u64);
    }
    // A device, which mknod doesn't make (a FIFO and a regular file it
    // does). Its directory isn't there, so the host makes no file either.
    let _ = guest::syscall6(
        __NR_mknodat,
        at,
        c"/no-such-dir/file".as_ptr() as u64,
        (S_IFCHR | 0o600) as u64,
        0,
        0,
        0,
    );
    // Removing an xattr, of a file not there, so the host removes nothing.
    let (file, name) = (c"/no-such-file".as_ptr() as u64, c"user.x".as_ptr() as u64);
    let _ = guest::syscall3(__NR_removexattr, file, name, 0);
    // Calls kept out: the legacy eventfd (glibc and musl call eventfd2),
    // CLONE_FILES for a new process (with CLONE_SIGHAND but no CLONE_VM,
    // which Linux fails too), and setgroups (the host, not root, gets EPERM).
    let _ = guest::syscall3(__NR_eventfd, 0, 0, 0);
    let _ = guest::syscall3(__NR_setgroups, 0, 0, 0);
    // Tracing another process (Wine's server reads and writes a child's
    // memory so): of a pid not there, so the host traces nothing.
    const PTRACE_PEEKDATA: u64 = 2;
    let _ = guest::syscall4(__NR_ptrace, PTRACE_PEEKDATA, 999_999, 0, 0);
    // glibc's rseq registration, with no area (EINVAL natively), and its
    // robust list's, with none (natively unregisters, 24 its head's size).
    let _ = guest::syscall4(__NR_rseq, 0, 0, 0, 0);
    let _ = guest::syscall3(__NR_set_robust_list, 0, 24, 0);
    let shared = (CLONE_FILES | CLONE_SIGHAND) as u64;
    if -guest::syscall6(__NR_clone, shared, 0, 0, 0, 0, 0) != EINVAL as i64 {
        return 1;
    }
    // clone3's set_tid and cgroup, asked so that Linux fails them too.
    let size = size_of::<clone_args>() as u64;
    let clone3 = |args: clone_args| {
        -guest::syscall3(__NR_clone3, &raw const args as u64, size, 0) == EINVAL as i64
    };
    let none: clone_args = unsafe { core::mem::zeroed() };
    let into_cgroup = clone_args { flags: CLONE_INTO_CGROUP, cgroup: u64::MAX, ..none };
    if !clone3(clone_args { set_tid: 1, ..none }) || !clone3(into_cgroup) {
        return 2;
    }
    // clone's namespace and pidfd flags, asked so that Linux fails them too.
    let clone = |flags: u32, ptid: u64| guest::syscall6(__NR_clone, flags as u64, 0, ptid, 0, 0, 0);
    let mut pidfd = 0u32;
    if -clone(CLONE_NEWNS | CLONE_FS, 0) != EINVAL as i64
        || -clone(CLONE_PIDFD | CLONE_PARENT_SETTID, &raw mut pidfd as u64) != EINVAL as i64
    {
        return 3;
    }
    // A child with no exit signal (SIGCHLD sent all the same); a parent's
    // tid at a bad address, not written, the child made anyway.
    if clone(0, 0) == 0 {
        guest::exit(0);
    }
    let child = clone(CLONE_PARENT_SETTID | SIGCHLD, 8);
    if child == 0 {
        guest::exit(0);
    }
    if child < 0 || guest::syscall4(__NR_wait4, child as u64, 0, 0, 0) != child {
        return 5;
    }
    // mremap's MREMAP_DONTUNMAP, without MREMAP_MAYMOVE so that Linux
    // fails it too.
    let (len, rw) = (4096, (PROT_READ | PROT_WRITE) as u64);
    let anon = (MAP_PRIVATE | MAP_ANONYMOUS) as u64;
    let page = guest::syscall6(__NR_mmap, 0, len, rw, anon, u64::MAX, 0) as u64;
    let dontunmap = MREMAP_DONTUNMAP as u64;
    if -guest::syscall6(__NR_mremap, page, len, len, dontunmap, 0, 0) != EINVAL as i64 {
        return 6;
    }
    // A socket's receive and send timeouts, kept but not kept to.
    let timeout = [1u64, 0]; // struct timeval: 1 s
    for option in [SO_RCVTIMEO, SO_SNDTIMEO] {
        let (level, at) = (SOL_SOCKET as u64, timeout.as_ptr() as u64);
        guest::syscall6(__NR_setsockopt, udp, level, option as u64, at, 16, 0);
    }
    // Other options not taken, each logged once (SO_LINGER, set twice),
    // but one programs work without (SO_REUSEADDR).
    let linger = [1u32, 0]; // struct linger: on, 0 s
    for option in [SO_LINGER, SO_LINGER, SO_REUSEADDR] {
        let (level, at) = (SOL_SOCKET as u64, linger.as_ptr() as u64);
        guest::syscall6(__NR_setsockopt, udp, level, option as u64, at, 8, 0);
    }
    // An option never set, read: TCP_MAXSEG of a stream (Linux's 536, ours 0).
    let tcp = guest::syscall3(__NR_socket, inet, stream, 0) as u64;
    let (mut value, mut size) = (0u32, 4u32);
    let (value_at, size_at) = ((&raw mut value) as u64, (&raw mut size) as u64);
    guest::syscall6(__NR_getsockopt, tcp, SOL_TCP as u64, TCP_MAXSEG as u64, value_at, size_at, 0);
    // A limit but the files' set: no core files (none is written here).
    let no_core = [0u64, 0];
    let core = (RLIMIT_CORE as u64, no_core.as_ptr() as u64);
    guest::syscall6(__NR_prlimit64, 0, core.0, core.1, 0, 0, 0);
    // A 32-bit syscall from 64-bit code, in a child: exit(0) on a Linux
    // with IA32_EMULATION, SIGSEGV here (and on one without).
    let int80 = guest::fork();
    if int80 == 0 {
        unsafe { core::arch::asm!("int 0x80", in("eax") 1) };
        guest::exit(0);
    }
    guest::wait(int80);
    let pair = (AF_UNIX as u64, SOCK_STREAM as u64);
    guest::syscall6(__NR_socketpair, pair.0, pair.1, 0, fds.as_mut_ptr() as u64, 0, 0);
    guest::write(fds[1] as u64, b"ab");
    let mut buf = [0u8; 4];
    let flags = (MSG_WAITALL | MSG_DONTWAIT) as u64;
    let (at, len) = (buf.as_mut_ptr() as u64, buf.len() as u64);
    let received = guest::syscall6(__NR_recvfrom, fds[0] as u64, at, len, flags, 0, 0);
    guest::println!("MSG_WAITALL: {received}");
    let prot = (PROT_READ | PROT_WRITE) as u64;
    let map = (MAP_PRIVATE | MAP_ANONYMOUS | MAP_32BIT) as u64;
    let mapped = guest::syscall6(__NR_mmap, 0, 4096, prot, map, u64::MAX, 0);
    guest::println!("MAP_32BIT: mapped {}", mapped > 0);
    guest::syscall3(999, 0, 0, 0);
    let enosys = -guest::syscall3(999, 0, 0, 0) as u64;
    // More distinct missing things than the kernel's table of those
    // logged holds (256): each is logged all the same.
    for nr in 1000..1257 {
        let _ = guest::syscall3(nr, 0, 0, 0);
    }
    enosys
}
