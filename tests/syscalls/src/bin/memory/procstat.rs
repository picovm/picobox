//! /proc/stat and sysfs's CPU list in Linux's format, as libgtop and
//! lscpu read them. VM only, with `fixed`: our layer's values.

use guest::println;

/// The lines libgtop reads.
const KEYS: [&str; 8] =
    ["cpu", "cpu0", "intr", "ctxt", "btime", "processes", "procs_running", "procs_blocked"];

/// lscpu's lists of CPUs.
const CPU_LISTS: [&core::ffi::CStr; 3] = [
    c"/sys/devices/system/cpu/possible",
    c"/sys/devices/system/cpu/present",
    c"/sys/devices/system/cpu/online",
];

/// A host's /proc/stat, its intr line one number an interrupt, fits.
const SIZE: usize = 1 << 16;
static mut BUF: [u8; SIZE] = [0; SIZE];

/// File `path`'s bytes, read to its end, or none if it doesn't open.
fn read(path: &core::ffi::CStr) -> Option<&'static [u8]> {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(BUF) };
    let bytes = guest::read_file(path, buf)?;
    assert!(bytes.len() < SIZE, "the file fills the buffer");
    Some(bytes)
}

/// The line of /proc/stat (`stat`) that `key` begins.
fn line<'a>(stat: &'a str, key: &str) -> Option<&'a str> {
    stat.lines().find(|line| line.split(' ').next() == Some(key))
}

pub fn run() -> u64 {
    if guest::args().nth(1) == Some(c"fixed") {
        return fixed();
    }
    let Some(stat) = read(c"/proc/stat") else {
        println!("/proc/stat doesn't open");
        return 1;
    };
    let stat = core::str::from_utf8(stat).unwrap();
    println!("cpu's line begins \"cpu  \": {}", stat.starts_with("cpu  "));
    for key in KEYS {
        let Some(line) = line(stat, key) else {
            println!("{key}: none");
            continue;
        };
        let numbers = line.split(' ').skip(1).filter(|word| !word.is_empty());
        let all_parse = numbers.clone().all(|word| word.parse::<u64>().is_ok());
        let count = numbers.count();
        let counted = if key.starts_with("cpu") { count } else { count.min(1) };
        println!("{key}: numbers {all_parse}, {counted}");
    }
    0
}

/// Our layer's values: btime 2026-01-01, and one CPU.
fn fixed() -> u64 {
    let stat = core::str::from_utf8(read(c"/proc/stat").unwrap()).unwrap();
    println!("{}", line(stat, "btime").unwrap());
    for path in CPU_LISTS {
        let text = core::str::from_utf8(read(path).unwrap()).unwrap();
        println!("{}: {text:?}", path.to_str().unwrap());
    }
    0
}
