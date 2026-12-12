//! Checkpoints: a recorded environment's snapshot (`picobox_vmm::Frozen`)
//! as a file, written in one pass, to take a VM to another machine. In
//! order: two frames as a journal's header is (`journal::frame`), the
//! journal so far as a branch of it points at it (`Origin::Branch`: its
//! end and its file name, the checkpoint being the file
//! `<journal>.<name>.checkpoint` beside it), then the run as a journal
//! from boot holds it (`Origin::Boot`: the image's digest and the run's
//! boot block, RAM's size among it), a branch's too, whose own journal
//! holds neither, since a restore reads no journal; the index
//! there (a u64: the events the VM had been given), the vCPU's state
//! (`Cpu`'s bytes), then how many
//! extents of guest memory follow (a u64), each its guest physical address
//! and page count (u64s), then zeros to the next 4 KiB of the file and
//! the extents' pages, each at a page's offset, so a restore kept for
//! branching maps them (`read`; and checks the file is long enough for them). The
//! extents are the present pages of the kernel's first GiB and RAM, and
//! those a restore mapped (`Memory::mapped`), but
//! those all zeros (a restored VM's memory starts zeroed) outside the
//! kernel's slot (which starts as the
//! kernel's file, `picobox_host::kernel`: its pages never written aren't in it).
//! The image isn't in it (the guest never writes it, `files.md`'s I1):
//! the target maps its own copy, by digest; nor its journal, which must
//! be beside it there (`pbox journal --flatten` to move one alone). A branch of it records
//! on from that journal, and
//! `pbox replay <journal> --at` starts from the nearest one at or before
//! its index.
//! Nothing checks a checkpoint came from this build: one from another may
//! misbehave, its untouched kernel pages this build's (no versions
//! between our own components).

use crate::journal::{self, Header, Origin, Prefix};
use picobox_abi::*;
use picobox_vmm::{Cpu, Frozen, Memory};
use std::error::Error;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;

const PAGE: usize = PAGE_SIZE as usize;

/// Write `snapshot`, of a run of `header` and its `journal` so far, `at`
/// its index there, to `out`. The pages are found before anything is
/// written.
pub(crate) fn write(
    out: &mut File,
    header: &Header,
    journal: &Prefix,
    at: u64,
    snapshot: &Frozen,
) -> io::Result<()> {
    let memory = snapshot.memory.writable();
    let extents = extents(memory, &snapshot.memory.mapped)?;
    let mut out = io::BufWriter::new(out);
    // Its journal by its file name, as a branch's journal names its
    // parent: beside it, a directory moved whole still restores.
    out.write_all(&journal::frame(&journal.branch()))?;
    out.write_all(&journal::frame(&Origin::Boot(header.clone())))?;
    out.write_all(&at.to_le_bytes())?;
    out.write_all(bytes(&snapshot.cpu))?;
    out.write_all(&(extents.len() as u64).to_le_bytes())?;
    for extent in &extents {
        out.write_all(&(extent.start as u64).to_le_bytes())?;
        out.write_all(&((extent.len() / PAGE) as u64).to_le_bytes())?;
    }
    // The bytes from a page's offset in the file, so a restore maps them.
    let table_end = out.stream_position()? as usize;
    out.write_all(&vec![0; table_end.next_multiple_of(PAGE) - table_end])?;
    for extent in extents {
        out.write_all(&memory[extent])?;
    }
    out.flush()
}

/// A checkpoint's header, its journal so far, and its index there, its
/// first part. Next, with the image mapped, the snapshot (`read`).
pub fn header(input: &mut dyn Read) -> Result<(Header, Prefix, u64), Box<dyn Error>> {
    // A checkpoint starts with both frames, a journal with one: one from
    // boot is refused here, a branch's at its first event.
    let Origin::Branch(journal) = journal::origin(&read_field(input)?)? else {
        return Err("not a checkpoint".into());
    };
    let run = journal::origin(&read_field(input)?)?;
    let Origin::Boot(header) = run else { return Err("not a checkpoint".into()) };
    Ok((header, journal, u64_of(input)?))
}

/// The rest of a checkpoint (after its `header`): the snapshot, in fresh
/// memory over `image`, of the size `header` gives. A snapshot `kept` for
/// branching has its extents mapped copy-on-write from the file: a page
/// loads on first touch, its branches sharing it in the page cache. One
/// that becomes one environment has them read in, its own 2 MiB pages,
/// which its writes keep whole (no other holder shares them).
pub fn read(
    input: &mut BufReader<File>,
    header: &Header,
    image: &[crate::ImageFile],
    kept: bool,
) -> io::Result<Frozen> {
    crate::host_has_kernel_features().map_err(io::Error::other)?;
    let ram = header.run.ram;
    let mut cpu = [0; size_of::<Cpu>()];
    input.read_exact(&mut cpu)?;
    let cpu = from_bytes(&cpu);
    let mut memory = Memory::new(ram, &crate::image(image)?)?;
    let (extents, mut offset) = table(input)?;
    input.seek(io::SeekFrom::Start(offset))?;
    for (at, pages) in extents {
        let len = pages * PAGE;
        if kept {
            memory.map_file(at, len, input.get_ref().as_raw_fd(), offset)?;
        } else {
            input.read_exact(&mut memory.writable_mut()[at..][..len])?;
        }
        offset += len as u64;
    }
    // Pages past a file cut short would fault the VM's process when touched.
    if offset > input.get_ref().metadata()?.len() {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Frozen { memory, cpu })
}

/// The rest of a checkpoint (after its `header`) as pages: each one's
/// guest address and bytes to `page`, in order, the vCPU's state skipped
/// (the benchmark harness diffs successive checkpoints' pages).
pub fn pages(input: &mut (impl Read + Seek), mut page: impl FnMut(usize, &[u8])) -> io::Result<()> {
    input.read_exact(&mut [0; size_of::<Cpu>()])?;
    let mut bytes = [0; PAGE];
    let (extents, data) = table(input)?;
    input.seek(io::SeekFrom::Start(data))?;
    for (at, pages) in extents {
        for i in 0..pages {
            input.read_exact(&mut bytes)?;
            page(at + i * PAGE, &bytes);
        }
    }
    Ok(())
}

/// The extents' table, each one's guest address and page count, and the
/// file offset their bytes start at, the next page's.
fn table(input: &mut (impl Read + Seek)) -> io::Result<(Vec<(usize, usize)>, u64)> {
    let extents = (0..u64_of(input)?).map(|_| extent(input)).collect::<io::Result<_>>()?;
    Ok((extents, input.stream_position()?.next_multiple_of(PAGE as u64)))
}

/// The next extent's guest address and page count.
fn extent(input: &mut dyn Read) -> io::Result<(usize, usize)> {
    let at = u64_of(input)? as usize;
    let pages = u64_of(input)? as usize;
    Ok((at, pages))
}

/// The vCPU's state as bytes: plain ones, its fields KVM's structs with
/// no padding (picobox-vmm's lib.rs).
fn bytes(cpu: &Cpu) -> &[u8] {
    // SAFETY: `cpu`'s bytes, borrowed as long as it is; no padding, so all
    // are set.
    unsafe { std::slice::from_raw_parts((cpu as *const Cpu).cast(), size_of::<Cpu>()) }
}

/// The state `bytes` (`bytes`'s) hold.
fn from_bytes(bytes: &[u8; size_of::<Cpu>()]) -> Cpu {
    // SAFETY: a Cpu's size, read unaligned; integers alone, so any bytes
    // are one.
    unsafe { bytes.as_ptr().cast::<Cpu>().read_unaligned() }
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

/// The pages of guest `memory` (in this process: the kernel's first
/// GiB and RAM, `Memory::writable`) a checkpoint holds, as
/// ranges of it: by `PAGEMAP_SCAN` (Linux 6.7), those present or swapped
/// out, not the shared zero page nor a file's (the kernel's slot's pages
/// never written, still its file's, which a restore maps again), and
/// those `mapped` from a restore's file, touched or not; then not those
/// all zeros, as RAM's 2 MiB pages are mostly.
fn extents(memory: &[u8], mapped: &[Range<usize>]) -> io::Result<Vec<Range<usize>>> {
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
            category_inverted: PAGE_IS_FILE | PAGE_IS_PFNZERO,
            category_mask: PAGE_IS_FILE | PAGE_IS_PFNZERO,
            category_anyof_mask: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
            ..PmScanArg::default()
        };
        // SAFETY: the kernel reads `arg` and writes at most `vec_len` of
        // `regions`, both live; it only reads the scanned range's page table.
        let n = unsafe { libc::ioctl(pagemap.as_raw_fd(), PAGEMAP_SCAN, &mut arg) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let offset = |address: u64| (address - base) as usize;
        let found = regions[..n as usize].iter();
        scanned.extend(found.map(|r| offset(r.start)..offset(r.end)));
        start = arg.walk_end;
    }
    scanned.extend_from_slice(mapped);
    let mut pages: Vec<usize> = scanned.into_iter().flat_map(|r| r.step_by(PAGE)).collect();
    pages.sort_unstable();
    pages.dedup();
    let mut extents: Vec<Range<usize>> = Vec::new();
    for page in pages {
        // The kernel's slot starts as its file, not zeros (`Memory::new`).
        let kernel = (KERNEL_SLOT.0..KERNEL_SLOT.1).contains(&(page as u64));
        if !kernel && memory[page..][..PAGE] == [0; PAGE] {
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
