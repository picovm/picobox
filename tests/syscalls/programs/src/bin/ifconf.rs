//! A socket's ioctls of network devices, in the order the JDK's
//! NetworkInterface makes them (Gradle's look for an address): SIOCGIFCONF
//! with no buffer sizes the list, a struct ifreq an interface, and again
//! with a buffer of that size lists each interface's name and IPv4
//! address, loopback first; then of an interface by its name its flags,
//! broadcast address, netmask, and index. Only the interface named by the
//! argument (lo by default: the host's others are its own) is printed. A
//! buffer too short for the next whole ifreq stops the list, its length
//! then the bytes written, and a negative length lists none; an unknown
//! name is ENODEV, and the bytes of an ifreq past an answer are left as
//! they were.

#![no_std]
#![no_main]

use guest::errno::ENODEV;
use guest::ioctl::*;
use guest::linux::*;
use guest::net::{AF_INET, SOCK_DGRAM};
use guest::{println, syscall6};

guest::entry!(main);

/// struct ifreq: a name, then a union (an address, the flags, the index).
const IFREQ: usize = 40;
const NAME: usize = 16;
/// The bytes a buffer starts with, to see which an ioctl wrote.
const UNTOUCHED: u8 = 0xaa;

fn ioctl(fd: u64, req: u32, arg: *mut u8) -> i64 {
    syscall6(__NR_ioctl, fd, req as u64, arg as u64, 0, 0, 0)
}

/// SIOCGIFCONF into `buf` (NULL if None) of `len` bytes: the length it
/// gives back, or the error.
fn ifconf(fd: u64, buf: Option<&mut [u8]>, len: i32) -> i64 {
    // struct ifconf: an int, padding, then the buffer's address.
    let mut conf = [0u8; 16];
    conf[..4].copy_from_slice(&len.to_le_bytes());
    let at = buf.map_or(0, |b| b.as_mut_ptr() as u64);
    conf[8..].copy_from_slice(&at.to_le_bytes());
    let r = ioctl(fd, SIOCGIFCONF, conf.as_mut_ptr());
    if r < 0 { r } else { i32::from_le_bytes(conf[..4].try_into().unwrap()) as i64 }
}

fn name(ifreq: &[u8]) -> &str {
    let name = &ifreq[..NAME];
    core::str::from_utf8(&name[..name.iter().position(|&c| c == 0).unwrap()]).unwrap()
}

/// A struct sockaddr_in: its family, port, and address.
fn inet(sa: &[u8]) -> (u16, u16, [u8; 4]) {
    let family = u16::from_le_bytes([sa[0], sa[1]]);
    let port = u16::from_be_bytes([sa[2], sa[3]]);
    (family, port, sa[4..8].try_into().unwrap())
}

/// An ifreq of `name`, the rest UNTOUCHED.
fn ifreq_of(name: &str) -> [u8; IFREQ] {
    let mut ifreq = [UNTOUCHED; IFREQ];
    ifreq[..name.len()].copy_from_slice(name.as_bytes());
    ifreq[name.len()] = 0;
    ifreq
}

/// How many bytes of `b` are still UNTOUCHED.
fn untouched(b: &[u8]) -> usize {
    b.iter().filter(|&&c| c == UNTOUCHED).count()
}

fn main() -> u64 {
    let wanted = guest::args().nth(1).map_or("lo", |a| a.to_str().unwrap());
    let fd = syscall6(__NR_socket, AF_INET as u64, SOCK_DGRAM as u64, 0, 0, 0, 0) as u64;

    let needed = ifconf(fd, None, 0);
    println!("sized: whole ifreqs {}, at least two {}", needed % IFREQ as i64 == 0, needed >= 80);
    let mut buf = [UNTOUCHED; 4096];
    let len = ifconf(fd, Some(&mut buf), needed as i32);
    println!("listed: the size {}", len == needed);
    let list = &buf[..len as usize];
    println!("first: {}", name(list));
    for ifreq in list.chunks(IFREQ).filter(|r| name(r) == wanted) {
        let (family, port, a) = inet(&ifreq[NAME..]);
        let rest_zero = ifreq[NAME + 8..].iter().all(|&b| b == 0);
        println!("{wanted}: family {family}, port {port}, {a:?}, the rest zeros {rest_zero}");
    }

    let mut short = [UNTOUCHED; 100];
    let len = ifconf(fd, Some(&mut short), 60);
    println!("60 bytes: {len}, {} untouched, first {}", untouched(&short), name(&short));
    let len = ifconf(fd, Some(&mut short), -1);
    println!("-1 bytes: {len}");

    let mut ifreq = ifreq_of(wanted);
    let r = ioctl(fd, SIOCGIFFLAGS, ifreq.as_mut_ptr());
    let flags = u16::from_le_bytes([ifreq[NAME], ifreq[NAME + 1]]);
    println!("flags: {r}, {flags:#x}, {} untouched", untouched(&ifreq));
    let mut ifreq = ifreq_of(wanted);
    let r = ioctl(fd, SIOCGIFBRDADDR, ifreq.as_mut_ptr());
    println!("broadcast: {r}, {:?}, {} untouched", inet(&ifreq[NAME..]), untouched(&ifreq));
    let mut ifreq = ifreq_of(wanted);
    let r = ioctl(fd, SIOCGIFNETMASK, ifreq.as_mut_ptr());
    println!("netmask: {r}, {:?}, {} untouched", inet(&ifreq[NAME..]), untouched(&ifreq));
    let mut ifreq = ifreq_of(wanted);
    let r = ioctl(fd, SIOCGIFINDEX, ifreq.as_mut_ptr());
    let index = i32::from_le_bytes(ifreq[NAME..NAME + 4].try_into().unwrap());
    println!("index: {r}, {index}, {} untouched", untouched(&ifreq));

    let mut ifreq = ifreq_of("nosuch0");
    let r = ioctl(fd, SIOCGIFFLAGS, ifreq.as_mut_ptr());
    println!("an unknown name: ENODEV {}", -r == ENODEV as i64);
    0
}
