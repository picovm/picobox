//! Checkpoints: a snapshot (`kernook_vmm::Snapshot`) as a byte stream,
//! written in one pass and read in one, so that a file, a pipe, or
//! anything that holds a stream can take a VM to another machine. In
//! order: the run's journal header (a u32 length, then `journal`'s `H`
//! record, `Header`: the image's digest, the command, and the rest),
//! RAM's size as the VMM rounded it (u64), the vCPU's state and the RECV
//! the VM is paused at (each a u32 length and its bytes), then extents of
//! guest memory, each its guest physical address and page count (u64s)
//! and those pages' bytes, ended by `END`, an extent of no pages at an
//! address no extent has, so that a client sees a stream cut short. The extents are the pages the guest has made its
//! own: RAM's present ones but those all zeros (a restored VM's RAM starts
//! zeroed), and the image's no longer the file's (written by the guest).
//! The image itself isn't in it: the target maps its own copy, by digest.
//! No journal either: a restored environment's starts afresh, its base
//! the checkpoint (`Header::base`). Nothing checks a checkpoint came from
//! this build: one from another may misbehave (by design,
//! 2026-11-09).

use crate::journal::{self, Header};
use kernook_abi::PAGE_SIZE;
use kernook_vmm::{Mmap, Net, Snapshot, State};
use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;

const PAGE: usize = PAGE_SIZE as usize;

/// A checkpoint's last 16 bytes: address `u64::MAX`, no pages.
pub const END: [u8; 16] = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0];

/// Write `snapshot`, of a run of `header`, to `out`. The pages are found
/// before anything is written.
pub fn write(out: &mut dyn Write, header: &Header, snapshot: &Snapshot) -> io::Result<()> {
    let memory = &snapshot.memory[..];
    let extents = extents(memory, snapshot.ram as usize)?;
    let mut out = io::BufWriter::new(out);
    field(&mut out, &journal::header_record(header))?;
    out.write_all(&snapshot.ram.to_le_bytes())?;
    field(&mut out, bytes(&snapshot.state))?;
    field(&mut out, snapshot.paused.as_deref().expect("a snapshot is paused"))?;
    for extent in extents {
        out.write_all(&(extent.start as u64).to_le_bytes())?;
        out.write_all(&((extent.len() / PAGE) as u64).to_le_bytes())?;
        out.write_all(&memory[extent])?;
    }
    out.write_all(&END)?;
    out.flush()
}

fn field(out: &mut dyn Write, bytes: &[u8]) -> io::Result<()> {
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(bytes)
}

/// A checkpoint's header, its first part: what the rest needs to be read
/// (`read`), the image mapped.
pub fn header(input: &mut dyn Read) -> Result<Header, Box<dyn Error>> {
    Ok(journal::parse(&read_field(input)?)?.0)
}

/// The rest of a checkpoint (after its `header`): the snapshot, in fresh
/// memory over `image`, read in eagerly (pages mapped from the stream
/// would split RAM's 2 MiB pages on the guest's next writes).
pub fn read(input: &mut dyn Read, image: &[Mmap]) -> io::Result<Snapshot> {
    let ram = u64_of(input)?;
    let state = from_bytes(&read_field(input)?);
    let paused = Some(read_field(input)?);
    let mut memory = Mmap::memory(ram as usize, image)?;
    loop {
        let at = u64_of(input)? as usize;
        let pages = u64_of(input)? as usize;
        if pages == 0 {
            break;
        }
        input.read_exact(&mut memory.as_mut_slice()[at..][..pages * PAGE])?;
    }
    Ok(Snapshot { memory, ram, net: Net::default(), state, paused })
}

/// The vCPU's state as bytes: plain ones, its fields KVM's structs with
/// no padding (arch.rs).
fn bytes(state: &State) -> &[u8] {
    unsafe { std::slice::from_raw_parts((state as *const State).cast(), size_of::<State>()) }
}

/// The state `bytes` (`bytes`'s) hold.
fn from_bytes(bytes: &[u8]) -> State {
    assert_eq!(bytes.len(), size_of::<State>());
    unsafe { bytes.as_ptr().cast::<State>().read_unaligned() }
}

fn u64_of(input: &mut dyn Read) -> io::Result<u64> {
    let mut word = [0; 8];
    input.read_exact(&mut word)?;
    Ok(u64::from_le_bytes(word))
}

fn read_field(input: &mut dyn Read) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let mut bytes = vec![0; u32::from_le_bytes(len) as usize];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The pages of guest `memory` (in this process) a checkpoint holds, as
/// ranges of it: by `PAGEMAP_SCAN` (Linux 6.7), those present or swapped
/// out, not the shared zero page, and not the image file's own; then, in
/// RAM (below `ram`), not those all zeros, as RAM's 2 MiB pages are mostly.
fn extents(memory: &[u8], ram: usize) -> io::Result<Vec<Range<usize>>> {
    let pagemap = File::open("/proc/self/pagemap")?;
    let base = memory.as_ptr() as u64;
    let end = base + memory.len() as u64;
    let mut regions = vec![PageRegion::default(); 1024];
    let mut scanned = Vec::new();
    let mut start = base;
    while start < end {
        let mut arg = PmScanArg {
            size: size_of::<PmScanArg>() as u64,
            start,
            end,
            vec: regions.as_mut_ptr() as u64,
            vec_len: regions.len() as u64,
            category_inverted: PAGE_IS_PFNZERO | PAGE_IS_FILE,
            category_mask: PAGE_IS_PFNZERO | PAGE_IS_FILE,
            category_anyof_mask: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
            ..PmScanArg::default()
        };
        let n = unsafe { libc::ioctl(pagemap.as_raw_fd(), PAGEMAP_SCAN, &mut arg) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let found = regions[..n as usize].iter();
        scanned.extend(found.map(|r| (r.start - base) as usize..(r.end - base) as usize));
        start = arg.walk_end;
    }
    let mut extents: Vec<Range<usize>> = Vec::new();
    for page in scanned.into_iter().flat_map(|r| r.step_by(PAGE)) {
        if page < ram && memory[page..][..PAGE] == [0; PAGE] {
            continue;
        }
        match extents.last_mut() {
            Some(last) if last.end == page => last.end += PAGE,
            _ => extents.push(page..page + PAGE),
        }
    }
    Ok(extents)
}

/// Linux's `PAGEMAP_SCAN` (`<linux/fs.h>`), not in libc yet: an ioctl on
/// /proc/<pid>/pagemap filling `vec` with the ranges in `start..end`
/// whose pages match the categories, `walk_end` where it stopped.
const PAGEMAP_SCAN: libc::c_ulong = 0xc060_6610; // _IOWR('f', 16, struct pm_scan_arg)
const PAGE_IS_FILE: u64 = 1 << 2;
const PAGE_IS_PRESENT: u64 = 1 << 3;
const PAGE_IS_SWAPPED: u64 = 1 << 4;
const PAGE_IS_PFNZERO: u64 = 1 << 5;

#[repr(C)]
#[derive(Default)]
struct PmScanArg {
    size: u64,
    flags: u64,
    start: u64,
    end: u64,
    walk_end: u64,
    vec: u64,
    vec_len: u64,
    max_pages: u64,
    category_inverted: u64,
    category_mask: u64,
    category_anyof_mask: u64,
    return_mask: u64,
}

#[repr(C)]
#[derive(Clone, Default)]
struct PageRegion {
    start: u64,
    end: u64,
    categories: u64,
}
const _: () = assert!(size_of::<PmScanArg>() == 96);
