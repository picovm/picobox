//! Minimal KVM VMM (x86-64). Maps guest RAM and a disk (the file system
//! image, mapped private) into the guest, copies the kernel it is given
//! and the command into guest RAM, and starts the kernel, which does
//! everything else. The memory map and the calls are `picobox-abi`'s.
//!
//! Sections, in order:
//! - Policy: what the guest may do, checked, and nothing else.
//! - The responder and the run loop: `Responder`, `Vm`, and each call answered.
//! - Lifecycle: save, snapshot, resume.
//! - Memory: guest RAM and the image, mapped.
//! - x86 and KVM: the CPUID, a new vCPU in 64-bit mode, the MSR filter.

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

pub mod live;

use kvm_bindings::*;
use kvm_ioctls::{Kvm, MsrFilterDefaultAction, MsrFilterRange, MsrFilterRangeFlags};
use kvm_ioctls::{VcpuExit, VcpuFd, VmFd};
use picobox_abi::*;
use std::error::Error;
use std::io;
use std::ops::Range;
use std::os::fd::RawFd;
use std::{mem, ptr, slice};

// ## Policy
//
// What the guest may ask is a `Hypercall`, which only abi's
// `Hypercall::decode` makes; this section checks what needs the VM's
// facts, and never acts: the port write's length (`request_len`), each
// response against its call before the guest sees it (`check_response`); the
// MSRs the guest may touch are abi's `GUEST_MSRS`, which the x86 section's
// `msr_filter` installs; and the pages the guest's counts of frames allocated say it
// gives back (`free_ranges`). (A guest's addresses are not checked: they go
// to the host's sockets as they are, docs/design.md's "Limits" says why.)
// A security review reads abi's `decode` and this section; the fuzzer's
// `decode` and `vmm` targets drive them, and `free_ranges`'s test tries
// every way its counts can be.

/// The request's length, from the hypercall's port write `port`: as the
/// kernel writes it, 4 bytes, a head and at most the request area. Any
/// other write (a taken-over kernel's) is refused.
fn request_len(port: &[u8]) -> Result<usize, String> {
    let written = port.try_into().map(|bytes| u32::from_le_bytes(bytes) as usize);
    let len = written.ok().filter(|len| (REQUEST_HEAD..=REQUEST_HEAD + MAX_SEND).contains(len));
    len.ok_or_else(|| format!("a hypercall write the kernel never makes: {port:?}"))
}

/// Whether `response` (its head, and `len` bytes of data) answers `call`
/// as the guest may be handed it, a live responder's or a journal's: a read's
/// count at most what it asked, an accept's channel the one it named, a
/// POLL's data a word for each pair, and the host's time only where input
/// comes (`brings_input`, `Response::to`'s rule, which a journal's bytes
/// must keep too).
/// The host and its journals are trusted: one that doesn't fit is our
/// side's error (a corrupted journal, a bug), which ends the run loudly
/// before the guest sees it.
pub fn check_response(call: &Hypercall, response: &Response, len: usize) -> Result<(), String> {
    let result = response.result;
    let fits = match *call {
        Hypercall::Recv { most, .. } => result <= most as i64,
        Hypercall::Accept { into, .. } => result < 0 || result == into.number() as i64,
        Hypercall::Poll { channels, .. } => result >= 0 && len == channels.len() * size_of::<u32>(),
        _ => true,
    };
    let timed = response.time == 0 || call.brings_input();
    if fits && timed {
        return Ok(());
    }
    Err(format!("a response to {call:?} the guest can't be handed: {response:?}"))
}

/// The byte ranges, from RAM's start, of adjacent 2 MiB pages whose
/// records (the guest's words; only `allocated` is read) count no frame allocated:
/// whole pages of RAM, whatever the records
/// (`free_ranges_are_whole_pages_of_ram`). By runs, in one pass: RAM never
/// touched counts 0, so most of a large VM is one run.
fn free_ranges(pages: &[HugePage]) -> Vec<std::ops::Range<usize>> {
    let huge = HUGE_PAGE_SIZE as usize;
    let free = |page: &HugePage| page.allocated == 0;
    let mut ranges = Vec::new();
    let mut page = 0;
    for run in pages.chunk_by(|a, b| free(a) == free(b)) {
        if free(&run[0]) {
            ranges.push(page * huge..(page + run.len()) * huge);
        }
        page += run.len();
    }
    ranges
}

// ## The responder and the run loop

/// What answers the guest's calls while it runs: all of the boundary
/// after boot. (A journal records a run by wrapping one, and a replay
/// responds in its place.)
pub trait Responder {
    /// What the guest sends out on `channel`, one from boot: the program's
    /// output (STDOUT, fd 1), its errors (STDERR, fd 2), kernel messages
    /// (CONSOLE), or init's messages (CONTROL).
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()>;
    /// A call whose response comes from outside the VM (all but output
    /// and the end): a live one's (`live::Live`),
    /// or a replay's from its journal. The response's data goes in
    /// `data`; returns its head (`Response::to`'s), the data's length, and
    /// whether the VM stops after it. The VMM checks it (`check_response`) and
    /// writes it. `give_back` gives the host the guest's free memory
    /// lazily (`Memory::give_back`): a live one's wait calls it once the
    /// guest has waited idle a while; a wrapper passes it on.
    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        give_back: &mut dyn FnMut(),
    ) -> io::Result<(Response, usize, Then)>;
}

/// Whether the VM goes on or stops after a `Responder`'s response (for a branch
/// or a snapshot), which `Responder::respond` gives with the response's length.
/// A VM stops only after a response, so no call is ever in flight in a
/// stopped one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    Run,
    Stop,
}

/// How a run stopped: the guest ended, or the host stopped it after a
/// response (`run` goes on from there, and `save_cpu` reads it for a branch or
/// snapshot).
#[derive(Debug, PartialEq, Eq)]
pub enum Ran {
    Exited(Exit),
    Stopped,
    /// A debug exception, which KVM sends here once the host armed a probe
    /// (`picobox_host::profile::probe`): a probe's, the guest about to
    /// run the instruction at `pc` (a breakpoint's bit in `dr6`), or a
    /// program's own (its trap flag's), each the host's to handle
    /// (`profile::debugged`); `run` goes on from there, past a probe's
    /// only once the host set RF (`Trace::hit`), else at it again.
    Debug {
        pc: u64,
        dr6: u64,
    },
    /// A signal interrupted the guest (the profiler's: picobox-host's `profile::signal_mask`;
    /// a wall limit's); `run` goes on from there.
    Signal,
}

/// How the guest ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// The program exited with this code.
    Code(u8),
    KernelPanic,
    /// The guest broke the contract (a request the kernel never makes, an
    /// exit no guest of ours makes: a write to the image, an MSR not its
    /// own, a triple fault): why. (A response that doesn't fit its call is
    /// the host's error, not this.)
    Violation(String),
}

/// A VM: its memory (the kernel's part and RAM, the image's metadata and
/// layers) and one vCPU. With no devices
/// or interrupts, this and its memory are all of its state.
pub struct Vm {
    // Dropped in this order: the vCPU before the memory it maps. The KVM
    // VM's fd closes once the vCPU is made: the vCPU's fd holds the VM (its
    // slots and MSR filter), as the VM holds KVM, whose fd `kvm_vm` closes.
    vcpu: VcpuFd,
    memory: Memory,
}

impl Vm {
    /// A fresh VM of `ram` bytes of RAM about to start `image`'s kernel (a
    /// flat binary) on its file system (picobox-image format, which the VMM
    /// doesn't read), handing it `boot`, the boot block as abi encodes it
    /// (what to run, and RAM's size, `ram` again). Neither is checked
    /// here: the host checks both fit (`picobox_host::boot`).
    pub fn new(image: &Image, ram: u64, boot: &[u8]) -> Result<Self, Box<dyn Error>> {
        let mut memory = Memory::new(ram, image)?;
        let mem = memory.guest_bytes_mut();
        mem[HYPERCALL_AREA.0 as usize..][..boot.len()].copy_from_slice(boot);

        let vm = kvm_vm(&memory)?;
        let vcpu = create_vcpu(&vm)?;
        Ok(Vm { vcpu, memory })
    }

    /// The memory the guest writes (the kernel's part and RAM), as this
    /// process has it: the host reads the kernel's words in it (a trace's,
    /// a profile's) and measures what it holds of it.
    pub fn guest_memory(&self) -> &[u8] {
        &self.memory.map
    }

    /// Where the image's mapping is in this process, for the tests to
    /// measure what the host holds of it.
    pub fn image_place(&self) -> std::ops::Range<*const u8> {
        let image = &self.memory.image;
        image.ptr.cast_const()..image.ptr.wrapping_add(image.len).cast_const()
    }

    /// The vCPU: the host's profiler and trace (`picobox-host/src/profile.rs`)
    /// arm its probes, set its signal mask, and read its registers where
    /// `run` returned.
    pub fn vcpu(&self) -> &VcpuFd {
        &self.vcpu
    }

    /// Run until the program exits, the kernel panics, `responder` stops the VM,
    /// a probe is hit, or a signal comes, asking `responder` for what the guest
    /// needs.
    pub fn run(&mut self, responder: &mut dyn Responder) -> Result<Ran, Box<dyn Error>> {
        loop {
            let exit = match self.vcpu.run() {
                Err(e) if e.errno() == libc::EINTR => return Ok(Ran::Signal),
                // KVM can't fault in the image's room no file fills, kept
                // unreadable (`map_image`): the guest's bad access, refused
                // as one outside its memory is; or the host can't back guest
                // memory (out of memory under RAM), which ends the VM all the
                // same.
                Err(e) if e.errno() == libc::EFAULT => {
                    let why = "KVM_RUN's EFAULT: a guest access to the image's unmapped room, or the host unable to back guest memory";
                    return Ok(Ran::Exited(Exit::Violation(why.into())));
                }
                exit => exit?,
            };
            match exit {
                VcpuExit::IoOut(HYPERCALL_PORT, port) => {
                    if let Some(exit) = hypercall(&mut self.memory, responder, port)? {
                        return Ok(exit);
                    }
                }
                VcpuExit::Debug(debug) => return Ok(Ran::Debug { pc: debug.pc, dr6: debug.dr6 }),
                exit => {
                    let why = format!("an exit no guest of ours makes: {exit:?}");
                    return Ok(Ran::Exited(Exit::Violation(why)));
                }
            }
        }
    }
}

/// The guest's hypercall, `port` its port write (the request's length),
/// on its `memory`: responded to (None), or the VM's end (a refused
/// request among them; a response `check_response` refuses is the responder's
/// `Err`). A function of the memory alone, so fuzz/ drives one with no KVM.
pub fn hypercall(
    memory: &mut Memory,
    responder: &mut dyn Responder,
    port: &[u8],
) -> Result<Option<Ran>, Box<dyn Error>> {
    // SAFETY: the call area is within `memory`'s kernel part (`Memory::from_map`),
    // mapped read-write (a VM's, or a fuzz target's), and CallArea is bytes
    // alone; the guest is stopped, and no reference of ours to RAM lives
    // across this call.
    let shared = unsafe { &mut *memory.map.ptr.add(HYPERCALL_AREA.0 as usize).cast::<CallArea>() };
    let request = request_len(port).map(|len| &shared.request[..len]);
    let call = match request.and_then(Hypercall::decode) {
        Ok(call) => call,
        Err(why) => return Ok(Some(Ran::Exited(Exit::Violation(why)))),
    };
    // Output (a SEND on a channel from boot: `decode` gives it no
    // address): all taken, nothing from outside.
    let (response, then) = match call {
        Hypercall::Send { channel, bytes, .. } if !channel.is_dialed() => {
            responder.output(channel, bytes)?;
            (Response::to(&call, bytes.len() as i64, 0), Then::Run)
        }
        Hypercall::Exit { code } => return Ok(Some(Ran::Exited(Exit::Code(code)))),
        Hypercall::Panic => return Ok(Some(Ran::Exited(Exit::KernelPanic))),
        _ => {
            let data = &mut shared.response[RESPONSE_HEAD..];
            let (response, len, then) = responder.respond(call, data, &mut || {
                memory.give_back(libc::MADV_FREE);
                memory.give_back_top();
            })?;
            check_response(&call, &response, len)?; // the responder's fault, not the guest's
            (response, then)
        }
    };
    response.write(&mut shared.response);
    Ok((then == Then::Stop).then_some(Ran::Stopped))
}

// ## Lifecycle: save, snapshot, resume

/// A stopped VM without a KVM VM: its memory (as `Vm`'s), the
/// vCPU's state; not its host sockets: in
/// the VM `resume` makes, a call on a channel dialed before is ECONNRESET. A
/// process holding one forks to `resume` it, so that it stays for the
/// next; the host writes one out and reads it back as a checkpoint.
pub struct Snapshot {
    pub memory: Memory,
    pub cpu: Cpu,
}

impl Vm {
    /// The state of this stopped VM's vCPU, read out of KVM here, where its
    /// KVM VM was made (`restore_cpu` sets it into a new vCPU). As a fork
    /// (a branch, a snapshot) follows, two jobs come first. The guest's free
    /// memory is dropped, by MADV_DONTNEED (`Memory::give_back`): shared
    /// after the fork, a copy's write would copy it, and MADV_FREE later
    /// skips a page another process maps. And the port write is finished: its
    /// instruction completes only at the next KVM_RUN (KVM leaves rip on the
    /// `out` until the VMM has responded), so the vCPU runs once with
    /// `immediate_exit`, which finishes it and returns before running
    /// anything more; else a copy would execute the `out` again.
    pub fn save_cpu(&mut self) -> Result<Cpu, Box<dyn Error>> {
        self.memory.give_back(libc::MADV_DONTNEED);
        let vcpu = &mut self.vcpu;
        vcpu.set_kvm_immediate_exit(1);
        let ran = vcpu.run().map(|_| ()).map_err(|e| e.errno());
        vcpu.set_kvm_immediate_exit(0);
        assert_eq!(ran, Err(libc::EINTR), "the vCPU didn't stop");
        let entries = KERNEL_MSRS.map(|index| kvm_msr_entry { index, ..Default::default() });
        let mut msrs = Msrs::from_entries(&entries)?;
        all_msrs(vcpu.get_msrs(&mut msrs)?, &msrs)?;
        Ok(Cpu {
            regs: vcpu.get_regs()?,
            sregs: vcpu.get_sregs()?,
            xsave: vcpu.get_xsave()?,
            xcrs: vcpu.get_xcrs()?,
            msrs: msrs.as_slice().try_into().unwrap(),
        })
    }

    /// This VM in `state` (`save_cpu`'s), its KVM VM let go: in a forked
    /// process, whose guest memory is the host's copy-on-write copy of
    /// ours, a VM to `resume` there (KVM keeps a VM to the process that
    /// made it) or keep as a snapshot. The VM holds no host sockets: the
    /// CLI's copy lets go of its own (`picobox-host/src/env/server.rs`'s `disown`).
    pub fn into_snapshot(self, cpu: Cpu) -> Snapshot {
        Snapshot { memory: self.memory, cpu }
    }
}

impl Snapshot {
    /// A VM again, in a KVM VM of its own.
    pub fn resume(self) -> Result<Vm, Box<dyn Error>> {
        let vm = kvm_vm(&self.memory)?;
        let vcpu = restore_cpu(&vm, &self.cpu)?;
        Ok(Vm { vcpu, memory: self.memory })
    }
}

/// A vCPU's state: all a copy needs, as the guest has no devices. regs:
/// the general registers, rip, and rflags; sregs: segments, control
/// registers, and EFER; xsave: the x87, SSE, and AVX registers;
/// xcrs: XCR0, which of those sets are on; msrs: the model-specific
/// registers `syscall` uses (where it enters, the kernel's, and which
/// rflags bits it clears: `create_vcpu`), which neither of the others
/// holds.
/// Plain bytes, with no padding (KVM's structs spell theirs out, and each
/// is a multiple of 8 bytes long: the assert below), so a checkpoint
/// holds it as they are (`as_bytes`, `from_bytes`).
#[repr(C)]
pub struct Cpu {
    regs: kvm_regs,
    sregs: kvm_sregs,
    xsave: kvm_xsave,
    xcrs: kvm_xcrs,
    msrs: [kvm_msr_entry; KERNEL_MSRS.len()],
}
// Its fields' sizes add up to its own: no padding between or after them.
const REGISTERS: usize = size_of::<kvm_regs>() + size_of::<kvm_sregs>() + size_of::<kvm_xsave>();
const MSRS: usize = size_of::<kvm_msr_entry>() * KERNEL_MSRS.len();
const _: () = assert!(size_of::<Cpu>() == REGISTERS + size_of::<kvm_xcrs>() + MSRS);

impl Cpu {
    /// Its bytes as they are in memory.
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: self's bytes, borrowed as long as it is; no padding (the
        // assert above), so all are set.
        unsafe { slice::from_raw_parts((self as *const Cpu).cast(), size_of::<Cpu>()) }
    }

    /// The state `bytes` (`as_bytes`'s) hold.
    pub fn from_bytes(bytes: &[u8; size_of::<Cpu>()]) -> Cpu {
        // SAFETY: a Cpu's size, read unaligned; KVM's structs are integers
        // alone, so any bytes are one.
        unsafe { bytes.as_ptr().cast::<Cpu>().read_unaligned() }
    }
}

/// A new vCPU in `vm`, in `state`.
fn restore_cpu(vm: &VmFd, state: &Cpu) -> Result<VcpuFd, Box<dyn Error>> {
    let vcpu = new_vcpu(vm)?;
    vcpu.set_sregs(&state.sregs)?;
    vcpu.set_xcrs(&state.xcrs)?;
    // SAFETY: no state component is enabled dynamically (XCR0 is x87,
    // SSE, and AVX; AMX would be), so the classic 4 KiB area holds it all.
    unsafe { vcpu.set_xsave(&state.xsave)? };
    let msrs = Msrs::from_entries(&state.msrs)?;
    all_msrs(vcpu.set_msrs(&msrs)?, &msrs)?;
    vcpu.set_regs(&state.regs)?;
    Ok(vcpu)
}

// ## Memory

/// Page-aligned host memory from `mmap`, unmapped on drop. Untouched pages
/// cost nothing, so guest RAM can be generous.
pub struct Mmap {
    ptr: *mut u8,
    len: usize,
}

/// Guest memory and RAM's size: the writable mapping's first part is the
/// kernel's (abi's, below `RAM_START`), then RAM, `ram` bytes; the image in a
/// mapping of its own from META, read-only (`new`). Its
/// map and ram are private, so every Memory passes `from_map`'s check: both
/// writable parts are within the mapping, which `give_back`'s madvise,
/// `guest_bytes_mut`, the KVM slots, and `hypercall`'s call area rely on.
pub struct Memory {
    map: Mmap,
    ram: u64,
    /// From META: the image's files (`map_image`), or a fuzz target's or a
    /// test's page reserved, unreadable.
    image: Mmap,
    /// The ranges `map_file` mapped (a restore's), whose pages untouched
    /// are the file's: a checkpoint reads them in (picobox-host's
    /// checkpoint.rs).
    pub mapped: Vec<Range<usize>>,
}

/// An image as a VM maps it: its layers' files, oldest first, and its
/// metadata's, each by fd and length.
pub struct Image {
    pub layers: Vec<(RawFd, usize)>,
    pub meta: (RawFd, usize),
    /// The kernel, a flat binary in a file, by fd and page-padded length.
    pub kernel: (RawFd, usize),
}

// SAFETY: the mapping is the Mmap's own, unmapped only by its drop; a
// layer is mapped read-only, so VMs on several threads can share it, and
// every write to guest RAM (the guest's in KVM_RUN, `hypercall`'s
// response, `give_back`'s madvise, the copies through `Memory::guest_bytes_mut`) goes
// through the `Memory` that owns it, under `&mut`.
unsafe impl Send for Mmap {}
// SAFETY: as Send's.
unsafe impl Sync for Mmap {}

impl Memory {
    /// A VM's memory: the kernel's part and `ram` bytes of RAM, zeroed (but
    /// the kernel's slot, its file's, copy-on-write), then the image's
    /// metadata at META and its layers at LAYERS, each file from a 2 MiB
    /// boundary, read-only: the guest copies a file into RAM before it
    /// changes it (files.md's I1), so its pages load on first touch, VMs
    /// share them in the host's page cache (any image with the layer), and
    /// a guest write to one ends the run (`kvm_vm`'s read-only slot) where
    /// the host would have copied it. RAM is in 2 MiB host pages where
    /// possible: shorter EPT walks make memory-heavy programs up to 20%
    /// faster, as the kernel heap past its first part (abi's
    /// `HEAP_HUGE_PAGES`). Not where an idle environment's few pages are:
    /// the rest of the kernel's part, whose tables are written sparsely,
    /// the heap's first part, RAM's top 2 MiB, where program pages start
    /// (frames go from the top down) and an idle shell holds a few hundred
    /// KB, nor RAM's first 2 MiB, where files' frames start and a python
    /// start writes about 24 KB: whole 2 MiB pages there would cost each
    /// VM MBs for nothing.
    pub fn new(ram: u64, image: &Image) -> io::Result<Self> {
        let huge = HUGE_PAGE_SIZE as usize;
        let ram_end = (RAM_START + ram) as usize;
        let m = reserve(ram_end, RW)?;
        let low = HEAP_HUGE_PAGES as usize;
        let high = ram_end - huge;
        // SAFETY: a hint on the mapping's own range; nothing in it changes.
        unsafe { libc::madvise(m.ptr.wrapping_add(low).cast(), high - low, libc::MADV_HUGEPAGE) };
        // The rest refuse them outright, else a host whose THP is always
        // gives them 2 MiB pages: below the heap's 2 MiB pages, and RAM's
        // first and top 2 MiB.
        for (at, len) in [(0, low), (RAM_START as usize, huge), (high, huge)] {
            // SAFETY: as the hint above.
            unsafe { libc::madvise(m.ptr.wrapping_add(at).cast(), len, libc::MADV_NOHUGEPAGE) };
        }
        // The kernel in its slot, copy-on-write from its file: the guest's
        // writes (.data, .bss) copy a page, its code never does, and a
        // start copies none of it. In the kernel's part, one KVM slot with RAM.
        let (fd, kernel_len) = image.kernel;
        let slot = m.ptr.wrapping_add(KERNEL_SLOT.0 as usize).cast();
        // SAFETY: MAP_FIXED over the kernel's slot, which nothing has
        // touched: the kernel's bytes go where zeros were.
        mmap_result(unsafe { libc::mmap(slot, kernel_len, RW, FIXED, fd, 0) })?;
        Ok(Memory::from_map(m, ram, map_image(image)?))
    }

    /// `map` as guest memory, the kernel's part and then `ram` bytes of
    /// RAM, and `image` from META: `new`'s, or a fuzz target's mapping of
    /// those alone, with a page reserved for its image. The one way to make
    /// a Memory.
    pub fn from_map(map: Mmap, ram: u64, image: Mmap) -> Self {
        assert!((RAM_START + ram) as usize <= map.len, "RAM is in the mapping");
        Memory { map, ram, image, mapped: Vec::new() }
    }

    /// The kernel's part and RAM, all the guest writes, to read.
    pub fn guest_bytes(&self) -> &[u8] {
        &self.map[..(RAM_START + self.ram) as usize]
    }

    /// Give the host back each 2 MiB page of RAM whose frames are all
    /// free, by the kernel's counts of frames allocated (abi's `HUGE_PAGES`). Only ever
    /// with the vCPU stopped at a call, never inside an allocation, so the
    /// counts are a finished state: `&mut`, which only the run loop (a live
    /// responder's wait, through `Responder::respond`'s `give_back`) and the host
    /// holding a stopped VM have. Whole pages only: giving back part of
    /// one splits it into 4 KiB pages, which the next use pays for in EPT
    /// faults. The counts are the guest's words: an address is the host's,
    /// from a count's index, and within RAM, never the kernel's part (the
    /// call area's request a host's wait still reads). A page given back
    /// twice, or one the guest still uses (a kernel's bug), is the guest's
    /// loss alone: it reads zeros, its old data, or a restore's file's
    /// bytes (`map_file`). `advice` is madvise's:
    /// MADV_FREE, lazily (the host takes the pages when it is short of
    /// memory, and until then the guest's next use costs no fault-in, so
    /// the kernel zeroes a frame it reuses), or MADV_DONTNEED, at once
    /// (before a branch's fork, which would share the pages, and MADV_FREE
    /// skips a page another process maps). MADV_FREE takes anonymous
    /// memory alone, so a range with a restore's file-mapped pages goes at
    /// once.
    pub fn give_back(&mut self, advice: libc::c_int) {
        let pages = (self.ram / HUGE_PAGE_SIZE) as usize;
        // SAFETY: the records, one for each of RAM's 2 MiB pages from
        // HUGE_PAGES (any bytes are one), lie in the kernel's part (abi's
        // layout: room for the most RAM), which the mapping holds (`from_map`),
        // past the call area a caller may hold.
        let records = unsafe {
            let at = self.map.ptr.add(HUGE_PAGES.0 as usize);
            slice::from_raw_parts(at.cast::<HugePage>(), pages)
        };
        for range in free_ranges(records) {
            let to = self.map.ptr.wrapping_add(RAM_START as usize + range.start).cast();
            // SAFETY: the range is RAM's (`free_ranges`), the guest's to give
            // up; no reference of ours reads it after.
            let given = unsafe { libc::madvise(to, range.len(), advice) };
            if given != 0 {
                // SAFETY: as above.
                unsafe { libc::madvise(to, range.len(), libc::MADV_DONTNEED) };
            }
        }
    }

    /// Give the host back the freed frames of RAM's top 2 MiB, which 4 KiB
    /// host pages back (`new`), one by one, with MADV_DONTNEED (MADV_FREE's
    /// would stay charged to the host's count of the VM until it reclaims
    /// them): the idle wait's alone, after `give_back` (before a branch's
    /// fork a freed frame costs nothing until a copy writes it). They are
    /// the page's own free list, from its record's `head` through `FRAMES`,
    /// the guest's words: so the walk takes at most a page's frames and
    /// ends at a place past the page, and a bad list gives back only frames
    /// of the guest's own top page.
    ///
    /// A frame at a time: about 450 madvise calls an idle wait, 600-760 us,
    /// once, 10 s after the last command, while nothing waits on the VMM
    /// (one a run of adjacent frames took 125-179 us, for 5 lines more).
    fn give_back_top(&mut self) {
        const PAGE_FRAMES: usize = (HUGE_PAGE_SIZE / PAGE_SIZE) as usize;
        let top = (self.ram / HUGE_PAGE_SIZE) as usize - 1;
        // A u16 of the guest's, or a link's low half: a link is below 513.
        let words = self.guest_bytes();
        let read = |at: usize| u16::from_le_bytes([words[at], words[at + 1]]) as usize;
        let record = HUGE_PAGES.0 as usize + top * HUGE_PAGE_BYTES as usize;
        let mut place = read(record + mem::offset_of!(HugePage, head));
        for _ in 0..PAGE_FRAMES {
            let Some(offset) = place.checked_sub(1).filter(|&offset| offset < PAGE_FRAMES) else {
                break;
            };
            let index = top * PAGE_FRAMES + offset;
            let at = RAM_START as usize + index * PAGE_SIZE as usize;
            let frame = self.map.ptr.wrapping_add(at).cast();
            // SAFETY: a frame of RAM's top page (`offset` is within it), the
            // guest's to give up.
            unsafe { libc::madvise(frame, PAGE_SIZE as usize, libc::MADV_DONTNEED) };
            place = read(FRAMES.0 as usize + index * FRAME_BYTES as usize);
        }
    }

    /// `len` bytes of the file `fd` from `offset` over the kernel's part and
    /// RAM at `at`, copy-on-write: a checkpoint's pages (the host's
    /// checkpoint.rs).
    pub fn map_file(&mut self, at: usize, len: usize, fd: RawFd, offset: u64) -> io::Result<()> {
        assert!(at + len <= self.guest_bytes().len(), "within the kernel's part and RAM");
        let to = self.map.ptr.wrapping_add(at).cast();
        // SAFETY: MAP_FIXED over the mapping's own range (the assert), which
        // `&mut` says nothing else borrows.
        mmap_result(unsafe { libc::mmap(to, len, RW, FIXED, fd, offset as i64) })?;
        self.mapped.push(at..at + len);
        Ok(())
    }

    /// The kernel's part and RAM, to write.
    pub fn guest_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the mapping's first part (within it: `from_map`) lives as long
        // as self and `&mut` borrows it alone; it is mapped read-write
        // (`new`'s, or a caller's of `Mmap::new` with PROT_WRITE).
        unsafe { slice::from_raw_parts_mut(self.map.ptr, (RAM_START + self.ram) as usize) }
    }
}

/// Guest memory's protection.
const RW: i32 = libc::PROT_READ | libc::PROT_WRITE;
/// A mapping over part of guest memory, copy-on-write.
const FIXED: i32 = libc::MAP_PRIVATE | libc::MAP_FIXED;

/// At least `len` bytes of fresh anonymous memory, `prot`, in whole 2 MiB
/// pages, which Linux (6.7 on) places on a 2 MiB boundary: KVM maps a
/// 2 MiB host page as one only where guest and host addresses agree
/// within it.
fn reserve(len: usize, prot: i32) -> io::Result<Mmap> {
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
    Mmap::new(len.next_multiple_of(HUGE_PAGE_SIZE as usize), prot, flags, -1)
}

/// The image as the guest sees it from META: its metadata, then from
/// LAYERS its layers, each file from a 2 MiB boundary, so the host and
/// KVM map the page cache's 2 MiB pieces of each whole. The rest (the
/// metadata's room past it, the gaps between files) stays reserved,
/// `PROT_NONE`: no other mapping is placed there, and a guest's access
/// ends its VM refused (`Vm::run`, on KVM_RUN's EFAULT).
fn map_image(image: &Image) -> io::Result<Mmap> {
    let huge = HUGE_PAGE_SIZE as usize;
    let mut files = vec![(0, image.meta)];
    let mut end = (LAYERS - META) as usize;
    for &file in &image.layers {
        files.push((end, file));
        end += file.1.next_multiple_of(huge);
    }
    let m = reserve(end, libc::PROT_NONE)?;
    for (at, (fd, len)) in files {
        let to = m.ptr.wrapping_add(at).cast();
        // SAFETY: MAP_FIXED over the reservation's own range, which
        // nothing has touched.
        mmap_result(unsafe { libc::mmap(to, len, libc::PROT_READ, FIXED, fd, 0) })?;
        // SAFETY: a hint on the range just mapped.
        unsafe { libc::madvise(to, len, libc::MADV_HUGEPAGE) };
    }
    Ok(m)
}

impl Mmap {
    pub fn new(len: usize, prot: i32, flags: i32, fd: i32) -> io::Result<Self> {
        let len = len.next_multiple_of(PAGE_SIZE as usize);
        // SAFETY: a new mapping, where the kernel chooses (no MAP_FIXED from
        // our callers): it replaces nothing.
        let ptr = unsafe { libc::mmap(ptr::null_mut(), len, prot, flags, fd, 0) };
        mmap_result(ptr)?;
        Ok(Mmap { ptr: ptr as *mut u8, len })
    }
}

/// What the mmap that returned `ptr` did: its error, if it failed.
fn mmap_result(ptr: *mut libc::c_void) -> io::Result<()> {
    if ptr == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(()) }
}

impl std::ops::Deref for Mmap {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: the mapping, `len` bytes, lives as long as self, and is
        // readable: our callers map with PROT_READ.
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        // SAFETY: the mapping is self's, and no borrow of it outlives self.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// A KVM VM with `memory`: the kernel's part and RAM one memory slot, and
/// the image another from META, read-only, so that a guest write to it is
/// an exit (`run`'s unexpected one, `MmioWrite`) where the host would make
/// a private copy (a slot's cost grows with its size: `docs/vmm.md`).
fn kvm_vm(memory: &Memory) -> Result<VmFd, Box<dyn Error>> {
    let vm = Kvm::new()?.create_vm()?;
    // First: setting the filter waits out an SRCU grace period, which on
    // a VM with none yet is expedited (40 us); after the slots' it was a
    // normal one, 4 ms of every start (`vmm.md`).
    msr_filter(&vm)?;
    let image = &memory.image;
    for (slot, base, map, flags) in [(0, 0, &memory.map, 0), (1, META, image, KVM_MEM_READONLY)] {
        let region = kvm_userspace_memory_region {
            slot,
            flags,
            guest_phys_addr: base,
            memory_size: map.len as u64,
            userspace_addr: map.ptr as u64,
        };
        // SAFETY: `memory` outlives the VM: a VM's are both `Vm`'s, its
        // vCPU's fd (the VM's last) dropped first, and a teardown child's
        // forgotten together.
        unsafe { vm.set_user_memory_region(region) }?;
    }
    Ok(vm)
}

// ## x86 and KVM
//
// The VMM sets the registers directly, so the vCPU starts in long mode at
// the kernel's first instruction, with no boot loader. Long mode needs
// paging, so the VMM writes minimal page tables into guest RAM first (the
// higher-half layout in picobox-abi). The rest of the CPU's setup, its
// GDT, IDT, and TSS, is the kernel's (its `arch.rs`).

/// The guest's CPU: a fixed CPUID, the same on every host, so that a run
/// (and its journal's replay) takes the same code paths on any of them:
/// glibc, OpenSSL, numpy, and OpenBLAS choose by CPUID. A Haswell's user
/// features, all of which Intel's Core since Haswell and AMD's since Zen 3
/// have: x86-64-v3 (AVX2, FMA, BMI2), AES, PCLMULQDQ, ERMS, XSAVEOPT. Hosts
/// are assumed that recent: on an older one a program would fault on an
/// instruction it was told exists; only the kernel's own are checked
/// (picobox-host's `host_has_kernel_features`). Not AVX-512 or ADX, which
/// hosts vary in having (Haswell lacks them); not RDRAND and RDSEED (KVM
/// then makes them invalid instructions), the hypervisor bit, or KVM's
/// paravirtual leaves (kvmclock reads host time): inputs the journal
/// couldn't record.
const PINNED: &[kvm_cpuid_entry2] = &[
    // Leaf 0: the highest basic leaf there is, and the vendor string in
    // ebx, edx, ecx: "Genu" "ineI" "ntel", as little-endian ASCII. Past
    // the highest, KVM answers as Intel's CPUs do, with the highest's
    // bytes, so it is 0x13, absent from the table, which makes every leaf
    // past ours zero: 0x15 and 0x16 (the TSC's frequency, which programs
    // then calibrate; with 0xd they said 832/7 on an 832 Hz crystal), the
    // hypervisor leaves, and those past 0x8000_0008. Not 0x14 or more: glibc
    // asks 0x14 (processor trace) when the highest reaches it, one CPUID
    // exit an exec.
    leaf(0, 0, [0x13, 0x756e_6547, 0x6c65_746e, 0x4965_6e69]),
    // Leaf 1: eax is the CPU's version, ebx bits 8-15 clflush's line in
    // 8-byte units (8: 64 bytes), ecx and edx the classic feature bits.
    // Family 6, model 0x3f, stepping 2. ecx: SSE3,
    // PCLMULQDQ, SSSE3, FMA, CMPXCHG16B, SSE4.1, SSE4.2, MOVBE, POPCNT, AES,
    // XSAVE, AVX, F16C (KVM adds OSXSAVE once CR4 has it: `create_vcpu`). edx: FPU,
    // DE, PSE, TSC, MSR, PAE, CX8, SEP, PGE, CMOV, PAT, PSE36, CLFSH, MMX,
    // FXSR, SSE, SSE2.
    leaf(1, 0, [0x0003_06f2, 0x0800, 0x36d8_3203, 0x078b_a97d]),
    // Leaf 2, the old cache descriptors (the 01: one call gives all): L1
    // data 0x2c, L1 instruction 0x30, and L2 0x21, the same caches as leaf
    // 4's, and in ebx L3 0xec, 24 MiB, 24 ways, 64-byte lines (leaf 4's
    // L3 is that, as no descriptor has a Haswell's 25 MiB and 20 ways).
    // glibc asks for each cache's size, ways, and line apart (L1 to L4)
    // and finds them all here: 33 fewer CPUID exits an exec than 0xff
    // alone ("read leaf 4"), which walks leaf 4 for every one.
    leaf(2, 0, [0x2130_2c01, 0xec, 0, 0]),
    // Leaf 4, one subleaf per cache: eax its type and level, ebx (ways - 1)
    // << 22 | (line size - 1), ecx sets - 1; size = ways x sets x line.
    // Unshared (eax's sharing bits 0): one core sees all of each. L1 data
    // and instruction 32 KiB, 8 ways; L2 256 KiB, 8 ways; L3 24 MiB, 24
    // ways (leaf 2's); 64-byte lines. oneDNN's xbyak and the like read them, and glibc
    // for a cache leaf 2 doesn't name, so they must be fixed too.
    leaf(4, 0, [0x121, 0x01c0_003f, 0x3f, 0]),
    leaf(4, 1, [0x122, 0x01c0_003f, 0x3f, 0]),
    leaf(4, 2, [0x143, 0x01c0_003f, 0x1ff, 0]),
    leaf(4, 3, [0x163, 0x05c0_003f, 0x3fff, 0]),
    // Leaf 7: the newer feature bits. ebx: BMI1, AVX2, BMI2, ERMS (fast
    // `rep movsb`, which glibc's memcpy then uses).
    leaf(7, 0, [0, 0x328, 0, 0]),
    // Leaf 0xd, xsave: which register sets the `xsave` instruction can save
    // (XCR0: x87, SSE, AVX) and the area's size (KVM sets ebx from the
    // XCR0 `create_vcpu` sets); subleaf 1 its variants; subleaf 2
    // where AVX's upper halves go in the area (256 bytes at offset 576).
    leaf(XSAVE, 0, [XCR0 as u32, XSAVE_SIZE as u32, XSAVE_SIZE as u32, 0]),
    leaf(XSAVE, 1, [XSAVEOPT, 0, 0, 0]),
    leaf(XSAVE, 2, [0x100, 0x240, 0, 0]),
    // Leaves from 0x8000_0000 are the extended ones; the first gives the
    // highest of them.
    leaf(EXT, 0, [EXT_ADDRESS_SIZES, 0, 0, 0]),
    // ecx: LAHF in 64-bit mode, LZCNT. edx: syscall, NX (no-execute pages),
    // 1 GiB pages (the boot page tables'), rdtscp, long mode.
    leaf(EXT_FEATURES, 0, [0, 0, 0x21, 0x2c10_0800]),
    // L2 again, in the extended leaf: OpenBLAS reads it there, and warns
    // without.
    leaf(EXT + 6, 0, [0, 0, 0x0100_6040, 0]),
    // 48 bits virtual; physical, enough for RAM and the image (512 GiB), and
    // as many as the x86-64-v3 CPU with the fewest has (Intel's client CPUs).
    leaf(EXT_ADDRESS_SIZES, 0, [48 << 8 | PHYSICAL_BITS, 0, 0, 0]),
];
const XSAVE: u32 = 0xd;
/// xsaveopt, in leaf 0xd's subleaf 1.
const XSAVEOPT: u32 = 1 << 0;
const EXT: u32 = 0x8000_0000;
const EXT_FEATURES: u32 = EXT + 1;
const EXT_ADDRESS_SIZES: u32 = EXT + 8;
const PHYSICAL_BITS: u32 = 39;
const _: () = assert!(MEMORY_MAX <= 1 << PHYSICAL_BITS);

/// One answer: leaf `function`, subleaf `index`. KVM ignores the subleaf
/// unless told the leaf has them (`SIGNIFCANT_INDEX`, KVM's spelling).
const fn leaf(function: u32, index: u32, [eax, ebx, ecx, edx]: [u32; 4]) -> kvm_cpuid_entry2 {
    let flags = match function {
        4 | 7 | XSAVE => KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
        _ => 0,
    };
    kvm_cpuid_entry2 { function, index, flags, eax, ebx, ecx, edx, padding: [0; 3] }
}

/// One vCPU, in 64-bit mode at the kernel's start, on the boot page tables.
fn create_vcpu(vm: &VmFd) -> Result<VcpuFd, Box<dyn Error>> {
    let vcpu = new_vcpu(vm)?;
    let mut sregs = vcpu.get_sregs()?;
    const CR0_PE: u64 = 1 << 0;
    const CR0_NE: u64 = 1 << 5;
    const CR0_WP: u64 = 1 << 16;
    const CR0_PG: u64 = 1 << 31;
    const CR4_TSD: u64 = 1 << 2;
    const CR4_PAE: u64 = 1 << 5;
    const CR4_PGE: u64 = 1 << 7;
    const CR4_OSFXSR: u64 = 1 << 9;
    const CR4_OSXMMEXCPT: u64 = 1 << 10;
    const CR4_OSXSAVE: u64 = 1 << 18;
    const EFER_SCE: u64 = 1 << 0;
    const EFER_LME: u64 = 1 << 8;
    const EFER_LMA: u64 = 1 << 10;
    // KVM sets a segment register's hidden descriptor directly, so these
    // needn't be in a GDT until the kernel loads its own, at the same
    // selectors (the kernel's arch.rs), which then needn't load any again:
    // they already hold what its GDT says. A program still starts with null
    // data segments, as on Linux: its first entry is by `iret` (arch.rs), which
    // nulls those more privileged than the program (DPL 0, these).
    let code = kvm_segment {
        limit: 0xffff_ffff,
        selector: KERNEL_CS as u16,
        // Code, readable; "accessed" set in advance, so that the CPU needn't
        // write the descriptor to set it on first use.
        type_: 0xb,
        present: 1,
        s: 1,
        l: 1,
        g: 1,
        ..Default::default()
    };
    // Data, writable, accessed.
    let data = kvm_segment { selector: KERNEL_DS as u16, type_: 0x3, db: 1, l: 0, ..code };
    sregs.cs = code;
    // ss too: long mode still needs a valid data segment there.
    (sregs.ds, sregs.es, sregs.fs, sregs.gs, sregs.ss) = (data, data, data, data, data);
    // NE because VMX requires it; WP so that a syscall writing a program's
    // memory in place faults on a page shared (after fork, or a file's)
    // and copies it, as the program's own write does (fork.rs tests it).
    sregs.cr0 = CR0_PE | CR0_NE | CR0_WP | CR0_PG;
    sregs.cr3 = BOOT_PAGE_TABLES.0;
    // PGE so that the kernel's GLOBAL mappings stay in the TLB across a
    // switch between processes. OSFXSR says the kernel saves SSE registers
    // (else SSE instructions are invalid), OSXMMEXCPT that it takes SSE's
    // float exceptions; OSXSAVE enables `xsave` and `xgetbv`, and with XCR0
    // below, AVX: the extended state the CPUID has, as Linux does (programs
    // read XCR0 with xgetbv). TSD (time stamp disable) makes rdtsc in user
    // mode fault, so that the kernel answers it from virtual time.
    sregs.cr4 = CR4_PAE | CR4_PGE | CR4_OSFXSR | CR4_OSXMMEXCPT | CR4_OSXSAVE | CR4_TSD;
    // The CPU sets LMA itself when paging goes on with LME; the vCPU starts
    // with paging on, skipping that step, so LMA is set here. SCE turns
    // `syscall` on.
    sregs.efer = EFER_SCE | EFER_LME | EFER_LMA;
    vcpu.set_sregs(&sregs)?;
    // XCR0 (extended control register 0): which register sets `xsave`
    // saves and the CPU lets programs use.
    let mut xcrs = kvm_xcrs { nr_xcrs: 1, ..Default::default() };
    xcrs.xcrs[0].value = XCR0;
    vcpu.set_xcrs(&xcrs)?;
    // `syscall`: STAR's bits 32-47 the kernel's cs (ss is it + 8), bits
    // 48-63 the base of the user selectors sysret sets; SFMASK the rflags
    // bits it clears on entry, as in Linux: among them TF, as the kernel
    // must not trap after each instruction, and DF, as compiled code
    // assumes string instructions run forwards. Where it enters, LSTAR, is
    // the kernel's to set (its arch.rs's `init`).
    let star = USER32_CS << 48 | KERNEL_CS << 32;
    let mask = RFLAGS_TF | RFLAGS_IF | RFLAGS_DF | RFLAGS_IOPL | RFLAGS_NT | RFLAGS_AC;
    let entry = |index, data| kvm_msr_entry { index, data, ..Default::default() };
    let msrs = Msrs::from_entries(&[entry(MSR_STAR, star), entry(MSR_SFMASK, mask)])?;
    all_msrs(vcpu.set_msrs(&msrs)?, &msrs)?;

    // The kernel's _start (its arch.rs), which the build puts first.
    let rip = KERNEL_VIRT + KERNEL_SLOT.0;
    vcpu.set_regs(&kvm_regs { rip, rflags: RFLAGS_RESERVED, ..Default::default() })?;
    Ok(vcpu)
}

/// The guest's MSRs, `GUEST_MSRS` and no other: its rdmsr or wrmsr of
/// another exits here (`run`'s Violation) where KVM would have answered it,
/// so a copy's saved state (`Cpu`) is all the guest could have set.
fn msr_filter(vm: &VmFd) -> Result<(), Box<dyn Error>> {
    const BASE: u32 = MSR_LSTAR; // the lowest; the bases the highest
    const COUNT: u32 = MSR_GS_BASE - BASE + 1;
    let mut bitmap = [0u8; COUNT.div_ceil(8) as usize];
    for msr in GUEST_MSRS {
        bitmap[(msr - BASE) as usize / 8] |= 1 << ((msr - BASE) % 8);
    }
    let flags = MsrFilterRangeFlags::READ | MsrFilterRangeFlags::WRITE;
    let guest = MsrFilterRange { flags, base: BASE, msr_count: COUNT, bitmap: &bitmap };
    let exit = kvm_enable_cap {
        cap: KVM_CAP_X86_USER_SPACE_MSR,
        args: [KVM_MSR_EXIT_REASON_FILTER as u64, 0, 0, 0],
        ..Default::default()
    };
    vm.enable_cap(&exit)?;
    Ok(vm.set_msr_filter(MsrFilterDefaultAction::DENY, &[guest])?)
}

/// KVM_GET/SET_MSRS's count of MSRs done, which stops at the first one KVM
/// refuses: an error short of all those `asked`.
fn all_msrs(done: usize, asked: &Msrs) -> Result<(), Box<dyn Error>> {
    let asked = asked.as_slice().len();
    if done != asked {
        return Err(format!("KVM did {done} of {asked} MSRs").into());
    }
    Ok(())
}

fn new_vcpu(vm: &VmFd) -> Result<VcpuFd, Box<dyn Error>> {
    let vcpu = vm.create_vcpu(0)?;
    vcpu.set_cpuid2(&CpuId::from_entries(PINNED)?)?;
    Ok(vcpu)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test's image: a page reserved, as a fuzz target's.
    fn no_image() -> Mmap {
        reserve(PAGE_SIZE as usize, libc::PROT_NONE).unwrap()
    }

    /// A VM over 2 MiB of RAM and no kernel or image: its vCPU `create_vcpu`'s,
    /// at the kernel's start, never run.
    fn bare_vm() -> Vm {
        let huge = HUGE_PAGE_SIZE as usize;
        let map = reserve(RAM_START as usize + huge, RW).unwrap();
        let memory = Memory::from_map(map, huge as u64, no_image());
        let vcpu = create_vcpu(&kvm_vm(&memory).unwrap()).unwrap();
        Vm { vcpu, memory }
    }

    /// An MSR KVM doesn't take fails the restore: KVM_SET_MSRS sets those
    /// before it and says how many.
    #[test]
    fn a_restore_of_an_msr_kvm_refuses_is_an_error() {
        let mut vm = bare_vm();
        let mut cpu = vm.save_cpu().unwrap();
        cpu.msrs[KERNEL_MSRS.len() - 1].index = 0x1234_5678; // no MSR
        let error = vm.into_snapshot(cpu).resume().err().unwrap().to_string();
        assert!(error.contains(&format!("of {} MSRs", KERNEL_MSRS.len())), "{error}");
    }

    /// No Memory has RAM past its mapping, which RAM's size alone would
    /// fit, as the kernel's part comes first: `give_back`'s madvise would
    /// reach beyond it.
    #[test]
    #[should_panic(expected = "RAM is in the mapping")]
    fn ram_past_the_mapping_is_refused() {
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let map = Mmap::new(RAM_START as usize, RW, flags, -1);
        Memory::from_map(map.unwrap(), PAGE_SIZE, no_image());
    }

    /// A response is handed to the guest only if it fits its call: a
    /// RECV's count at most what it asked, an accept's channel the one it
    /// named, a POLL's data a word a pair, and the host's time only on a
    /// call that brings input; any other is the host's error (`check_response`).
    #[test]
    fn a_response_must_fit_its_call() {
        let [listener, into] = [5, 6].map(|n| Channel::new(n).unwrap());
        let pairs = [[0; 8]; 2];
        let fits = |call: Hypercall, result, time, len| {
            check_response(&call, &Response::to(&call, result, 0), len).is_ok()
                && check_response(&call, &Response { time, ..Response::to(&call, result, 0) }, len)
                    .is_ok()
        };
        let recv = Hypercall::Recv { channel: listener, most: 10, peek: false };
        assert!(fits(recv, 10, 1, 10) && !fits(recv, 11, 1, 11));
        let accept = Hypercall::Accept { listener, into };
        assert!(fits(accept, 6, 1, 28) && fits(accept, -11, 0, 0) && !fits(accept, 7, 1, 28));
        let poll = Hypercall::Poll { channels: &pairs, timeout: 0 };
        assert!(fits(poll, 0, 1, 8) && !fits(poll, 0, 1, 4) && !fits(poll, -1, 1, 8));
        let hangup = Hypercall::Hangup { channel: into, how: How::All };
        assert!(fits(hangup, 0, 0, 0) && !fits(hangup, 0, 1, 0));
    }

    /// An accept answered with 0 is refused: channel 0 is CONTROL, never
    /// one an accept names.
    #[test]
    fn an_accept_never_answers_control() {
        let [listener, into] = [5, 6].map(|n| Channel::new(n).unwrap());
        let accept = Hypercall::Accept { listener, into };
        assert!(check_response(&accept, &Response::to(&accept, 0, 0), 28).is_err());
    }

    /// The port write is 4 bytes, a length from REQUEST_HEAD to REQUEST_HEAD
    /// plus MAX_SEND; anything else is refused.
    #[test]
    fn a_request_len_within_its_bounds() {
        let len = |len: usize| request_len(&(len as u32).to_le_bytes());
        let most = REQUEST_HEAD + MAX_SEND;
        assert_eq!((len(REQUEST_HEAD), len(most)), (Ok(REQUEST_HEAD), Ok(most)));
        assert!(len(REQUEST_HEAD - 1).is_err() && len(most + 1).is_err());
        let head = (REQUEST_HEAD as u32).to_le_bytes();
        let (short, long) = (&head[..3], [head, [0; 4]].concat());
        assert!(request_len(short).is_err() && request_len(&long).is_err());
    }

    /// For every way of 13 pages' counts (an odd number, so no size of
    /// run divides them) being all free or not (all
    /// `free_ranges` looks at: a count is 0 or it isn't; the others here
    /// 1, 511, 512 and u16::MAX in turn), the ranges are each page counted
    /// free, exactly, as whole 2 MiB pages within RAM, and as few as can
    /// be (no two adjacent).
    #[test]
    fn free_ranges_are_whole_pages_of_ram() {
        const PAGES: usize = 13;
        let huge = HUGE_PAGE_SIZE as usize;
        let others = [1, 511, 512, u16::MAX];
        for free in 0..1u32 << PAGES {
            let is_free = |page: usize| free & (1 << page) != 0;
            let count = |page: usize| if is_free(page) { 0 } else { others[page % 4] };
            let record = |page: usize| HugePage { allocated: count(page), ..HugePage::default() };
            let records: Vec<HugePage> = (0..PAGES).map(record).collect();
            let ranges = free_ranges(&records);
            for range in &ranges {
                let whole = range.start.is_multiple_of(huge) && range.end.is_multiple_of(huge);
                assert!(whole && range.start < range.end && range.end <= PAGES * huge);
            }
            let given: Vec<usize> =
                ranges.iter().flat_map(|range| range.start / huge..range.end / huge).collect();
            let expected: Vec<usize> = (0..PAGES).filter(|&page| is_free(page)).collect();
            assert_eq!(given, expected, "{free:#b}");
            assert!(ranges.windows(2).all(|pair| pair[0].end < pair[1].start), "{free:#b}");
        }
    }

    /// The ranges of the counts a VM has: all free; all taken; a page
    /// taken alone, at either end, and two side by side; and the most
    /// RAM's, its middle never touched, as one range.
    #[test]
    fn free_ranges_of_runs() {
        let huge = HUGE_PAGE_SIZE as usize;
        let of = |pages: usize, taken: &[usize]| {
            let mut records = vec![HugePage::default(); pages];
            for &page in taken {
                records[page].allocated = 1;
            }
            let ranges = free_ranges(&records);
            ranges.iter().map(|range| (range.start / huge, range.end / huge)).collect::<Vec<_>>()
        };
        assert_eq!(of(7, &[]), [(0, 7)]);
        assert_eq!(of(9, &[4]), [(0, 4), (5, 9)]);
        assert_eq!(of(9, &[0, 8]), [(1, 8)]);
        let most = (RAM_MAX / HUGE_PAGE_SIZE) as usize;
        assert_eq!(of(most, &[0, 3, 4, most - 1]), [(1, 3), (5, most - 1)]);
        assert_eq!(of(3, &[0, 1, 2]), []);
    }

    /// What `give_back` gives back is the 2 MiB pages of RAM with no frame
    /// counted taken, dropped whole, and nothing else: not a page with
    /// one, nor one whose count is past any page's (the
    /// guest's word), whatever its list's links (the kernel's alone, never
    /// read), nor the kernel's part (the call area's first 2 MiB
    /// here).
    #[test]
    fn give_back_takes_only_pages_counted_all_free() {
        const PAGES: usize = 6;
        let huge = HUGE_PAGE_SIZE as usize;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let map = Mmap::new(RAM_START as usize + PAGES * huge, RW, flags, -1);
        let mut memory = Memory::from_map(map.unwrap(), (PAGES * huge) as u64, no_image());
        memory.guest_bytes_mut()[..huge].fill(1);
        memory.guest_bytes_mut()[RAM_START as usize..].fill(1);
        for (page, count) in [0, 1, 0, u16::MAX, 0, 0].into_iter().enumerate() {
            let at = HUGE_PAGES.0 as usize + page * HUGE_PAGE_BYTES as usize;
            // The list's fields all ones, which give_back never reads.
            let record = &mut memory.guest_bytes_mut()[at..][..HUGE_PAGE_BYTES as usize];
            record.fill(u8::MAX);
            record[..2].copy_from_slice(&count.to_le_bytes());
        }
        memory.give_back(libc::MADV_DONTNEED);

        let page = |p: usize| &memory.guest_bytes()[RAM_START as usize + p * huge..][..huge];
        let all_are = |byte: u8, bytes: &[u8]| bytes.iter().all(|&b| b == byte);
        assert!(all_are(1, page(1)) && all_are(1, page(3)), "a page kept is changed");
        assert!(all_are(1, &memory.guest_bytes()[..huge]), "the kernel's part is changed");
        let given = [0, 2, 4, 5].iter().all(|&p| all_are(0, page(p)));
        assert!(given, "a page not given back whole");
    }

    /// A free 2 MiB page a restore mapped from its file (`map_file`), and
    /// the guest wrote, goes back at an idle wait's MADV_FREE, which file
    /// mappings refuse: its copy dropped, it reads the file's bytes again.
    #[test]
    fn give_back_takes_a_restores_mapped_page() {
        use std::io::Write;
        use std::os::fd::{AsRawFd, FromRawFd};
        let huge = HUGE_PAGE_SIZE as usize;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let map = Mmap::new(RAM_START as usize + huge, RW, flags, -1);
        let mut memory = Memory::from_map(map.unwrap(), huge as u64, no_image());
        // SAFETY: a new fd, owned by the File alone.
        let mut file =
            unsafe { std::fs::File::from_raw_fd(libc::memfd_create(c"page".as_ptr(), 0)) };
        file.write_all(&vec![2; huge]).unwrap();
        memory.map_file(RAM_START as usize, huge, file.as_raw_fd(), 0).unwrap();
        memory.guest_bytes_mut()[RAM_START as usize..].fill(1);
        memory.give_back(libc::MADV_FREE);
        let page = &memory.guest_bytes()[RAM_START as usize..];
        assert!(page.iter().all(|&b| b == 2), "the guest's copy kept");
    }

    /// `give_back_top` gives back the frames on RAM's top 2 MiB page's own
    /// free list, the guest's words, and only those: from the record's
    /// `head` through `FRAMES`, a frame of the page on no list kept, the
    /// other pages untouched; around a cycle no further than a page's
    /// frames; and no further than a place past the page, the largest a
    /// link holds.
    #[test]
    fn give_back_top_walks_its_page_s_list_within_bounds() {
        const PAGES: usize = 3;
        let page_frames = (HUGE_PAGE_SIZE / PAGE_SIZE) as usize;
        let top = (PAGES - 1) * page_frames;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let map = Mmap::new(RAM_START as usize + PAGES * HUGE_PAGE_SIZE as usize, RW, flags, -1);
        let mut memory =
            Memory::from_map(map.unwrap(), (PAGES * HUGE_PAGE_SIZE as usize) as u64, no_image());
        let head = HUGE_PAGES.0 as usize + (PAGES - 1) * HUGE_PAGE_BYTES as usize + 2;
        // The top page's places given back by a list of `links` (place to
        // place, each plus one), its head the first's.
        let walk = |memory: &mut Memory, links: &[(u32, u32)]| {
            memory.guest_bytes_mut()[RAM_START as usize..].fill(1);
            memory.guest_bytes_mut()[head..][..2]
                .copy_from_slice(&(links[0].0 as u16).to_le_bytes());
            for &(from, to) in links {
                let at = FRAMES.0 as usize + (top + from as usize - 1) * FRAME_BYTES as usize;
                memory.guest_bytes_mut()[at..][..4].copy_from_slice(&to.to_le_bytes());
            }
            memory.give_back_top();
            let frame = |index: usize| {
                let at = RAM_START as usize + index * PAGE_SIZE as usize;
                memory.guest_bytes()[at..][..PAGE_SIZE as usize].iter().all(|&b| b == 0)
            };
            assert!(!frame(top - 1) && !frame(0), "another page's frame given back");
            (0..page_frames).filter(|&place| frame(top + place)).collect::<Vec<_>>()
        };
        assert_eq!(walk(&mut memory, &[(1, 3), (3, 512), (512, 0)]), [0, 2, 511]);
        // A cycle, then a link past the page.
        assert_eq!(walk(&mut memory, &[(5, 6), (6, 5)]), [4, 5]);
        assert_eq!(walk(&mut memory, &[(7, 8), (8, u32::MAX)]), [6, 7]);
        assert_eq!(walk(&mut memory, &[(513, 1)]), []);
    }
}
