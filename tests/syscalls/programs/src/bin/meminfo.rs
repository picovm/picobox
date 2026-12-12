//! /proc/meminfo against sysinfo(2), as xfce4-about's libgtop reads it:
//! MemTotal is totalram, MemFree near freeram (another program's use moves
//! it between the two reads), and each line libgtop reads is there, as
//! Linux writes it (fs/proc/meminfo.c: the name and its colon padded to 16
//! columns, the number to 8, then " kB").

#![no_std]
#![no_main]

use guest::linux::*;
use guest::println;
use linux_raw_sys::system::sysinfo;

guest::entry!(main);

/// The lines libgtop reads (glibtop_get_mem's and _swap's).
const KEYS: [&str; 9] = [
    "MemTotal",
    "MemFree",
    "MemAvailable",
    "Buffers",
    "Cached",
    "Shmem",
    "Slab",
    "SwapTotal",
    "SwapFree",
];

/// How far MemFree may be from freeram: the host's moves under load.
const NEAR: u64 = 64 << 20;

static mut BUF: [u8; 1 << 14] = [0; 1 << 14];

/// /proc/meminfo's text.
fn meminfo() -> &'static str {
    let fd = guest::open(c"/proc/meminfo", O_RDONLY);
    if fd < 0 {
        println!("/proc/meminfo doesn't open");
        guest::exit(1);
    }
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(BUF) };
    let mut len = 0;
    loop {
        let n = guest::read(fd as u64, &mut buf[len..]);
        if n <= 0 {
            break;
        }
        len += n as usize;
    }
    guest::close(fd as u64);
    assert!(len < buf.len(), "the file fills the buffer");
    core::str::from_utf8(&buf[..len]).unwrap()
}

/// Line `key`'s number of kB, if it is there in Linux's form.
fn kb(text: &str, key: &str) -> Option<u64> {
    let line = text.lines().find(|line| line.split(':').next() == Some(key))?;
    let (name, rest) = line.split_at_checked(16)?;
    let padding = name.strip_prefix(key)?.strip_prefix(':')?;
    let number = rest.strip_suffix(" kB")?;
    let padded = padding.bytes().all(|b| b == b' ') && number.len() >= 8;
    if !padded {
        return None;
    }
    number.trim_start().parse().ok()
}

fn main() -> u64 {
    let text = meminfo();
    let mut info: sysinfo = unsafe { core::mem::zeroed() };
    guest::syscall3(__NR_sysinfo, &mut info as *mut _ as u64, 0, 0);
    let unit = info.mem_unit as u64;
    for key in KEYS {
        println!("{key}: {}", kb(text, key).is_some());
    }
    let total = kb(text, "MemTotal").unwrap() * 1024;
    let free = kb(text, "MemFree").unwrap() * 1024;
    println!("MemTotal is totalram: {}", total == info.totalram * unit);
    println!("MemFree near freeram: {}", free.abs_diff(info.freeram * unit) < NEAR);
    0
}
