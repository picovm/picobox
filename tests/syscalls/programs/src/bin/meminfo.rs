//! /proc/meminfo against sysinfo(2), as xfce4-about's libgtop reads it:
//! MemTotal is totalram, MemFree near freeram (another program's use moves
//! it between the two reads), and each line libgtop reads is there, as
//! Linux writes it (fs/proc/meminfo.c: the name and its colon padded to 16
//! columns, the number to 8, then " kB"). And /proc/uptime as procps' ps
//! reads it (without it ps exits 102, "/proc must be mounted"): two
//! numbers of seconds, each to the hundredth, its shape and not its values.

#![no_std]
#![no_main]

use core::ffi::CStr;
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

/// The text of `path`, a file of /proc (one at a time: one buffer).
fn text(path: &CStr) -> &'static str {
    let fd = guest::open(path, O_RDONLY);
    if fd < 0 {
        println!("{path:?} doesn't open");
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

/// Whether `field` is seconds as /proc/uptime writes them: digits, a
/// point, two digits.
fn is_seconds(field: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let Some((whole, hundredths)) = field.split_once('.') else { return false };
    digits(whole) && digits(hundredths) && hundredths.len() == 2
}

fn main() -> u64 {
    let meminfo = text(c"/proc/meminfo");
    let mut info: sysinfo = unsafe { core::mem::zeroed() };
    guest::syscall3(__NR_sysinfo, &mut info as *mut _ as u64, 0, 0);
    let unit = info.mem_unit as u64;
    for key in KEYS {
        println!("{key}: {}", kb(meminfo, key).is_some());
    }
    let total = kb(meminfo, "MemTotal").unwrap() * 1024;
    let free = kb(meminfo, "MemFree").unwrap() * 1024;
    println!("MemTotal is totalram: {}", total == info.totalram * unit);
    println!("MemFree near freeram: {}", free.abs_diff(info.freeram * unit) < NEAR);
    let uptime = text(c"/proc/uptime");
    let line = uptime.strip_suffix('\n').unwrap_or("");
    let fields = line.split_once(' ').map(|(up, idle)| [up, idle].map(is_seconds));
    println!("/proc/uptime a line of two numbers of seconds: {}", fields == Some([true; 2]));
    0
}
