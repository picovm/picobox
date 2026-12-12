//! Checkpoints: a snapshot (`kernook_vmm::State`) as a byte stream,
//! written in one pass and read in one, so that a file, a pipe, or
//! anything that holds a stream can take a VM to another machine. In
//! order: the run's journal header (a journal's first record, a u32
//! length and its bytes, `Header`: the image's digest and the run's boot
//! block, RAM's size among it), the journal so far (a u64 length and its
//! bytes; empty for an environment that wasn't recorded), the vCPU's
//! state (`Cpu`'s bytes), then extents of guest memory, each
//! its guest physical address and page count (u64s) and those pages'
//! bytes, ended by `END`, an extent of no pages at an address no extent
//! has, so that a client sees a stream cut short. The extents are RAM's present pages but those
//! all zeros (a restored VM's RAM starts zeroed). The image isn't in it
//! (the guest never writes it, `files.md`'s I1): the target maps its own
//! copy, by digest. A branch of it records on from that journal, and
//! `nook branch <journal> --at` starts from the nearest one at or before
//! its position.
//! Nothing checks a checkpoint came from this build: one from another may
//! misbehave (by design).

use crate::journal::{self, Header, SoFar};
use kernook_abi::*;
use kernook_vmm::{Cpu, Mmap, State};
use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;

const PAGE: usize = PAGE_SIZE as usize;

/// A checkpoint's last 16 bytes: address `u64::MAX`, no pages.
pub const END: [u8; 16] = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0];

/// Write `snapshot`, of a run of `header` and its `journal` so far (none:
/// an unrecorded run's), to `out`. The pages are found before anything is
/// written.
pub fn write(
    out: &mut dyn Write,
    header: &Header,
    journal: Option<SoFar>,
    snapshot: &State,
) -> io::Result<()> {
    let ram = &snapshot.memory[..snapshot.ram as usize];
    let extents = extents(ram)?;
    let mut out = io::BufWriter::new(out);
    out.write_all(&journal::header_record(header))?;
    write_journal(&mut out, journal)?;
    out.write_all(bytes(&snapshot.cpu))?;
    for extent in extents {
        out.write_all(&(extent.start as u64).to_le_bytes())?;
        out.write_all(&((extent.len() / PAGE) as u64).to_le_bytes())?;
        out.write_all(&ram[extent])?;
    }
    out.write_all(&END)?;
    out.flush()
}

/// A checkpoint's header and its journal so far's length (0 for none),
/// its first parts. Next comes the journal (`journal` or `journal_is`),
/// then, with the image mapped, the snapshot (`read`).
pub fn header(input: &mut dyn Read) -> Result<(Header, u64), Box<dyn Error>> {
    Ok((journal::header(&read_field(input)?)?, u64_of(input)?))
}

/// The journal so far, the `len` bytes of `input` after its `header`.
pub fn journal(input: &mut dyn Read, len: u64) -> io::Result<Vec<u8>> {
    let mut journal = vec![0; len as usize];
    input.read_exact(&mut journal)?;
    Ok(journal)
}

/// How much of a journal a copy or a compare holds at once.
pub const JOURNAL_CHUNK: usize = 1 << 20;

/// Whether the journal so far, after `header` in `input`, is `prefix`
/// (`header`'s length long), streamed: read a chunk at a time up to the
/// first that differs.
pub fn journal_is(input: &mut dyn Read, prefix: &[u8]) -> io::Result<bool> {
    let mut chunk = vec![0; JOURNAL_CHUNK];
    for expected in prefix.chunks(chunk.len()) {
        let read = &mut chunk[..expected.len()];
        input.read_exact(read)?;
        if read != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The rest of a checkpoint (after its `header`): the snapshot, in fresh
/// memory over `image`, of the size `header` gives, read in eagerly
/// (pages mapped from the stream would split RAM's 2 MiB pages on the
/// guest's next writes).
pub fn read(input: &mut dyn Read, header: &Header, image: &[crate::Layer]) -> io::Result<State> {
    let ram = header.run.ram;
    let mut cpu = [0; size_of::<Cpu>()];
    input.read_exact(&mut cpu)?;
    let cpu = from_bytes(&cpu);
    let mut memory = Mmap::memory(ram as usize, &crate::image(image))?;
    loop {
        let at = u64_of(input)? as usize;
        let pages = u64_of(input)? as usize;
        if pages == 0 {
            break;
        }
        input.read_exact(&mut memory.as_mut_slice()[at..][..pages * PAGE])?;
    }
    Ok(State { memory, ram, cpu })
}

/// The vCPU's state as bytes: plain ones, its fields KVM's structs with
/// no padding (arch.rs).
fn bytes(cpu: &Cpu) -> &[u8] {
    unsafe { std::slice::from_raw_parts((cpu as *const Cpu).cast(), size_of::<Cpu>()) }
}

/// The state `bytes` (`bytes`'s) hold.
fn from_bytes(bytes: &[u8; size_of::<Cpu>()]) -> Cpu {
    unsafe { bytes.as_ptr().cast::<Cpu>().read_unaligned() }
}

fn u64_of(input: &mut dyn Read) -> io::Result<u64> {
    let mut word = [0; 8];
    input.read_exact(&mut word)?;
    Ok(u64::from_le_bytes(word))
}

/// The journal so far (none, empty), after a u64 length: a journal may
/// pass 4 GiB. Copied 1 MiB at a time (`BufReader`'s, which `io::copy`
/// reads into).
fn write_journal(out: &mut dyn Write, journal: Option<SoFar>) -> io::Result<()> {
    let Some(journal) = journal else { return out.write_all(&0u64.to_le_bytes()) };
    out.write_all(&journal.len.to_le_bytes())?;
    io::copy(&mut io::BufReader::with_capacity(JOURNAL_CHUNK, journal), out)?;
    Ok(())
}

fn read_field(input: &mut dyn Read) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let mut bytes = vec![0; u32::from_le_bytes(len) as usize];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The pages of guest `ram` (in this process) a checkpoint holds, as
/// ranges of it: by `PAGEMAP_SCAN` (Linux 6.7), those present or swapped
/// out, not the shared zero page; then not those all zeros, as RAM's 2 MiB
/// pages are mostly.
fn extents(ram: &[u8]) -> io::Result<Vec<Range<usize>>> {
    let pagemap = File::open("/proc/self/pagemap")?;
    let base = ram.as_ptr() as u64;
    let end = base + ram.len() as u64;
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
            category_inverted: PAGE_IS_PFNZERO,
            category_mask: PAGE_IS_PFNZERO,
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
        if ram[page..][..PAGE] == [0; PAGE] {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A journal past 4 GiB keeps its whole length: written as a u64, its
    /// bytes streamed from the file, and read back as one (a stream holding
    /// fewer bytes is cut short, not a shorter journal). Its file is sparse.
    #[test]
    fn a_journal_past_4_gib_keeps_its_length() {
        let len = (1 << 32) + 3;
        let path = std::env::temp_dir().join(format!("kernook-journal-{}", std::process::id()));
        File::create(&path).unwrap().set_len(len as u64).unwrap();
        let journal = Some(SoFar::open(path.to_str().unwrap()).unwrap());
        std::fs::remove_file(&path).unwrap();
        /// The first bytes written, and how many.
        struct Head(Vec<u8>, usize);
        impl Write for Head {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let room = 8usize.saturating_sub(self.0.len()).min(bytes.len());
                self.0.extend(&bytes[..room]);
                self.1 += bytes.len();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut head = Head(Vec::new(), 0);
        write_journal(&mut head, journal).unwrap();
        assert_eq!(head.1, 8 + len);
        let mut stream = &[&head.0[..], b"abc"].concat()[..];
        let read = u64_of(&mut stream).unwrap();
        assert_eq!(read, len as u64);
        let cut = super::journal(&mut stream, read).unwrap_err();
        assert_eq!(cut.kind(), io::ErrorKind::UnexpectedEof);
    }
}
