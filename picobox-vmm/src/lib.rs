//! Minimal KVM VMM (x86-64). Maps guest RAM and a disk (the file system
//! image, mapped private) into the guest, copies the kernel it is given
//! and the command into guest RAM, and starts the kernel, which does
//! everything else. The memory map and the calls are `picobox-abi`'s.
//!
//! Sections, in order:
//! - Policy: what the guest may do, checked, and nothing else.
//! - The host and the run loop: `Host`, `Vm`, and each call answered.
//! - Lifecycle: save, freeze, resume.
//! - Memory: guest RAM and the image, mapped.
//! - x86 and KVM: the CPUID, a new vCPU in 64-bit mode, the MSR filter.
//! - Probes: the run loop's constants for a probe's exit.

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

pub mod respond;

use kvm_bindings::*;
use kvm_ioctls::{Kvm, MsrFilterDefaultAction, MsrFilterRange, MsrFilterRangeFlags};
use kvm_ioctls::{VcpuExit, VcpuFd, VmFd};
use picobox_abi::*;
use std::error::Error;
use std::fs::File;
use std::io;
use std::os::fd::RawFd;
use std::{ptr, slice};

// ## Policy
//
// What the guest may ask is a `Hypercall`, which only abi's
// `Hypercall::decode` makes; this section checks what needs the VM's
// facts, and never acts: the port write's length (`request_len`), each
// response against its call before the guest sees it (`check_response`); the
// MSRs the guest may touch are abi's `GUEST_MSRS`, which the x86 section's
// `msr_filter` installs; and the pages the guest's free counts say it
// gives back (`free_runs`). (A guest's addresses are not checked: they go
// to the host's sockets as they are, docs/design.md's "Limits" says why.)
// A security review reads abi's `decode` and this section; the fuzzer's
// `decode` and `vmm` targets drive them, and `free_runs`'s test tries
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
/// as the guest may be handed it, a live host's or a journal's: a read's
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

/// The guest's 2 MiB pages its free `counts` (one a page of RAM, the
/// guest's words) say are all free, in runs of adjacent ones, by byte
/// range: whole pages of RAM, never the first, whatever the counts
/// (`free_runs_are_whole_pages_of_ram_past_the_first`).
fn free_runs(counts: &[[u8; 2]]) -> Vec<std::ops::Range<usize>> {
    let free = |&page: &usize| u16::from_le_bytes(counts[page]) == HUGE_PAGE_FRAMES;
    let free_pages: Vec<usize> = (1..counts.len()).filter(free).collect();
    let huge = HUGE_PAGE_SIZE as usize;
    let runs = free_pages.chunk_by(|a, b| b - a == 1);
    runs.map(|run| run[0] * huge..(run[run.len() - 1] + 1) * huge).collect()
}

// ## The host and the run loop

/// What the guest asks of the host while it runs: all of the boundary
/// after boot. (A journal records a run by wrapping one, and a replay
/// responds in its place.)
pub trait Host {
    /// What the guest sends out on `channel`, one from boot: the program's
    /// output (STDOUT, fd 1), its errors (STDERR, fd 2), kernel messages
    /// (CONSOLE), or init's messages (CONTROL).
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()>;
    /// A call whose response comes from outside the VM (all but output
    /// and the end): a live host's (the picobox-host crate's `respond`),
    /// or a replay's from its journal. The response's data goes in
    /// `data`; returns its head (`Response::to`'s), the data's length, and
    /// whether the VM stops after it. The VMM checks it (`check_response`) and
    /// writes it. `give_back` gives the host the guest's free memory
    /// lazily (`Memory::give_back`): a live host's wait calls it once the
    /// guest has waited idle a while; a wrapper passes it on.
    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        give_back: &mut dyn FnMut(),
    ) -> io::Result<(Response, usize, Then)>;
}

/// Whether the VM goes on or stops after a `Host`'s response (for a branch
/// or a snapshot), which `Host::respond` gives with the response's length.
/// A VM stops only after a response, so no call is ever in flight in a
/// stopped one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    Run,
    Stop,
}

/// How a run stopped: the guest ended, or the host stopped it after a
/// response (`run` goes on from there, and `save` reads it for a branch or
/// snapshot).
#[derive(Debug, PartialEq, Eq)]
pub enum Ran {
    Exited(Exit),
    Stopped,
    /// The guest is about to run the instruction at this address, one of
    /// the host's probes (`picobox_host::profile::probe`); `run` goes on from there.
    Probe(u64),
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
    Refused(String),
}

/// A VM: its memory (RAM, then the image) and one vCPU. With no devices
/// or interrupts, this and its memory are all of its state.
pub struct Vm {
    // Dropped in this order: the vCPU and the VM before the memory they map.
    vcpu: VcpuFd,
    #[expect(dead_code, reason = "kept open: the vCPU belongs to it")]
    kvm: VmFd,
    memory: Memory,
    /// The host's count of the guest's branches (picobox-host's
    /// preempt.rs), kept with the VM it counts, across a save.
    pub branches: Branches,
    /// Whether `run` stops after each guest instruction (`step`).
    stepping: bool,
}

/// The host's counter of the guest's user-mode conditional branches, if
/// it counts them, and those counted before it: in the VMs this one was
/// saved from (`Cpu`, which carries `before`).
#[derive(Default)]
pub struct Branches {
    pub counter: Option<File>,
    pub before: u64,
}

impl Vm {
    /// A fresh VM about to start `image`'s kernel (a flat binary) on its file
    /// system (picobox-image format, which the VMM doesn't
    /// read), handing it `boot`, the boot block as abi encodes it (what to
    /// run, and RAM's size, which the VM takes from it). Neither is checked
    /// here: the host checks both fit (`picobox_host::boot`).
    pub fn new(image: &Image, boot: &[u8]) -> Result<Self, Box<dyn Error>> {
        // SAFETY: a Boot is integers alone (packed: no padding; `console` a byte).
        let ram = unsafe { read_head::<Boot>(boot) }.ram;
        let mut memory = Memory::new(ram, image)?;
        let mem = memory.ram_mut();
        mem[HYPERCALL_AREA.0 as usize..][..boot.len()].copy_from_slice(boot);
        boot_page_tables(mem);

        let vm = kvm_vm(&memory)?;
        let vcpu = create_vcpu(&vm)?;
        Ok(Vm { vcpu, kvm: vm, memory, branches: Branches::default(), stepping: false })
    }

    /// Stop `run` (`Ran::Probe`) after each guest instruction while `on`
    /// (a host's replay, landing within a `rep` string instruction, whose
    /// iterations a step each are). Any probes go.
    pub fn step(&mut self, on: bool) -> io::Result<()> {
        let control = if on { KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_SINGLESTEP } else { 0 };
        self.stepping = on;
        Ok(self.vcpu.set_guest_debug(&kvm_guest_debug { control, ..Default::default() })?)
    }

    /// The guest's memory (RAM, then the image), as this process has it:
    /// the host reads the kernel's words in it (a trace's, a profile's)
    /// and measures what it holds of it.
    pub fn guest_memory(&self) -> &[u8] {
        &self.memory.map
    }

    /// The vCPU: the host's profiler and trace (`picobox-host/src/profile.rs`)
    /// arm its probes, set its signal mask, and read its registers where
    /// `run` returned.
    pub fn vcpu(&self) -> &VcpuFd {
        &self.vcpu
    }

    /// Run until the program exits, the kernel panics, `host` stops the VM,
    /// a probe is hit, or a signal comes, asking `host` for what the guest
    /// needs.
    pub fn run(&mut self, host: &mut dyn Host) -> Result<Ran, Box<dyn Error>> {
        loop {
            let exit = match self.vcpu.run() {
                Err(e) if e.errno() == libc::EINTR => return Ok(Ran::Signal),
                exit => exit?,
            };
            match exit {
                VcpuExit::IoOut(HYPERCALL_PORT, port) => {
                    if let Some(exit) = hypercall(&mut self.memory, host, port)? {
                        return Ok(exit);
                    }
                }
                VcpuExit::Debug(debug) if self.stepping || debug.dr6 & DR6_BREAKPOINTS != 0 => {
                    // A probe's: its instruction runs on resuming (RF).
                    let mut regs = self.vcpu.get_regs()?;
                    regs.rflags |= RFLAGS_RF;
                    self.vcpu.set_regs(&regs)?;
                    return Ok(Ran::Probe(debug.pc));
                }
                VcpuExit::Debug(_) => {
                    // With probes armed KVM sends every #DB here, a program's
                    // trap flag's too: it is the guest's, so back to it.
                    let mut events = self.vcpu.get_vcpu_events()?;
                    events.exception.injected = 1;
                    events.exception.nr = DEBUG_VECTOR;
                    events.exception.has_error_code = 0;
                    self.vcpu.set_vcpu_events(&events)?;
                }
                exit => {
                    let why = format!("an exit no guest of ours makes: {exit:?}");
                    return Ok(Ran::Exited(Exit::Refused(why)));
                }
            }
        }
    }
}

/// The guest's hypercall, `port` its port write (the request's length),
/// on its `memory`: responded to (None), or the VM's end (a refused
/// request among them; a response `check_response` refuses is the host's
/// `Err`). A function of the memory alone, so fuzz/ drives one with no KVM.
pub fn hypercall(
    memory: &mut Memory,
    host: &mut dyn Host,
    port: &[u8],
) -> Result<Option<Ran>, Box<dyn Error>> {
    // SAFETY: the call area is within `memory`'s RAM (`Memory::over`),
    // mapped read-write (a VM's, or a fuzz target's), and Shared is bytes
    // alone; the guest is stopped, and no reference of ours to RAM lives
    // across this call.
    let shared = unsafe { &mut *memory.map.ptr.add(HYPERCALL_AREA.0 as usize).cast::<Shared>() };
    let request = request_len(port).map(|len| &shared.request[..len]);
    let call = match request.and_then(Hypercall::decode) {
        Ok(call) => call,
        Err(why) => return Ok(Some(Ran::Exited(Exit::Refused(why)))),
    };
    // Output (a SEND on a channel from boot: `decode` gives it no
    // address): all taken, nothing from outside.
    let (response, then) = match call {
        Hypercall::Send { channel, bytes, .. } if !channel.dialed() => {
            host.output(channel, bytes)?;
            (Response::to(&call, bytes.len() as i64, 0), Then::Run)
        }
        Hypercall::Exit { code } => return Ok(Some(Ran::Exited(Exit::Code(code)))),
        Hypercall::Panic => return Ok(Some(Ran::Exited(Exit::KernelPanic))),
        _ => {
            let data = &mut shared.response[RESPONSE_HEAD..];
            let (response, len, then) =
                host.respond(call, data, &mut || memory.give_back(libc::MADV_FREE))?;
            check_response(&call, &response, len)?; // the host's fault, not the guest's
            (response, then)
        }
    };
    response.write(&mut shared.response);
    Ok((then == Then::Stop).then_some(Ran::Stopped))
}

// ## Lifecycle: save, freeze, resume

/// A stopped VM without a KVM VM: its memory (RAM, then the image), the
/// vCPU's state; not its host sockets: in
/// the VM `resume` makes, a call on a channel dialed before is ECONNRESET. A
/// process holding one forks to `resume` it, so that it stays for the
/// next; the host writes one out and reads it back as a checkpoint.
pub struct Frozen {
    pub memory: Memory,
    pub cpu: Cpu,
}

impl Vm {
    /// The state of this stopped VM's vCPU, read here, where its KVM VM
    /// was made. A port write's instruction completes only at the next
    /// KVM_RUN (KVM leaves rip on the `out` until the VMM has responded),
    /// so run it once with `immediate_exit`, which finishes it and returns
    /// before running anything more; else a copy would execute the `out`
    /// again. A save is for a fork (a branch, a snapshot), so the guest's
    /// free memory is dropped first (`Memory::give_back`, MADV_DONTNEED):
    /// shared after it, a copy's write would copy it, and MADV_FREE later
    /// skips a page another process maps.
    pub fn save(&mut self) -> Result<Cpu, Box<dyn Error>> {
        self.memory.give_back(libc::MADV_DONTNEED);
        let vcpu = &mut self.vcpu;
        vcpu.set_kvm_immediate_exit(1);
        let ran = vcpu.run().map(|_| ()).map_err(|e| e.errno());
        vcpu.set_kvm_immediate_exit(0);
        assert_eq!(ran, Err(libc::EINTR), "the vCPU didn't stop");
        let entries = KERNEL_MSRS.map(|index| kvm_msr_entry { index, ..Default::default() });
        let mut msrs = Msrs::from_entries(&entries)?;
        vcpu.get_msrs(&mut msrs)?;
        Ok(Cpu {
            regs: vcpu.get_regs()?,
            sregs: vcpu.get_sregs()?,
            xsave: vcpu.get_xsave()?,
            xcrs: vcpu.get_xcrs()?,
            msrs: msrs.as_slice().try_into().unwrap(),
            branches: self.branches.before,
        })
    }

    /// This VM in `state` (`save`'s), its KVM VM let go: in a forked
    /// process, whose guest memory is the host's copy-on-write copy of
    /// ours, a VM to `resume` there (KVM keeps a VM to the process that
    /// made it) or keep as a snapshot. The VM holds no host sockets: the
    /// CLI's copy lets go of its own (`picobox-host/src/env/server.rs`'s `disown`).
    pub fn freeze(self, cpu: Cpu) -> Frozen {
        Frozen { memory: self.memory, cpu }
    }
}

impl Frozen {
    /// A VM again, in a KVM VM of its own.
    pub fn resume(self) -> Result<Vm, Box<dyn Error>> {
        let vm = kvm_vm(&self.memory)?;
        let vcpu = restore(&vm, &self.cpu)?;
        let branches = Branches { counter: None, before: self.cpu.branches };
        Ok(Vm { vcpu, kvm: vm, memory: self.memory, branches, stepping: false })
    }
}

/// A vCPU's state: all a copy needs, as the guest has no devices. regs:
/// the general registers, rip, and rflags; sregs: segments, control
/// registers, and EFER; xsave: the x87, SSE, and AVX registers;
/// xcrs: XCR0, which of those sets are on; msrs: the model-specific
/// registers `syscall` uses (where it enters, the kernel's, and which
/// rflags bits it clears: `create_vcpu`), which neither of the others
/// holds; and the host's count of the guest's branches (`Branches`),
/// set before the save.
/// Plain bytes, with no padding (KVM's structs spell theirs out, and each
/// is a multiple of 8 bytes long), so a checkpoint holds it as they are
/// (the CLI's checkpoint.rs).
#[repr(C)]
pub struct Cpu {
    regs: kvm_regs,
    sregs: kvm_sregs,
    xsave: kvm_xsave,
    xcrs: kvm_xcrs,
    msrs: [kvm_msr_entry; KERNEL_MSRS.len()],
    branches: u64,
}

/// A new vCPU in `vm`, in `state`.
fn restore(vm: &VmFd, state: &Cpu) -> Result<VcpuFd, Box<dyn Error>> {
    let vcpu = new_vcpu(vm)?;
    vcpu.set_sregs(&state.sregs)?;
    vcpu.set_xcrs(&state.xcrs)?;
    // SAFETY: no state component is enabled dynamically (XCR0 is x87,
    // SSE, and AVX; AMX would be), so the classic 4 KiB area holds it all.
    unsafe { vcpu.set_xsave(&state.xsave)? };
    vcpu.set_msrs(&Msrs::from_entries(&state.msrs)?)?;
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

/// Guest memory and RAM's size: the mapping's first `ram` bytes are RAM,
/// the image past them (`new`). Its fields are private, so every Memory
/// passes `over`'s checks: RAM is within the mapping, which `give_back`'s
/// madvise, `ram_mut`, and the KVM slots rely on, and holds the call
/// area, which `hypercall` relies on.
pub struct Memory {
    map: Mmap,
    ram: u64,
}

/// An image as a VM maps it into its disk: each of its files (its layers,
/// oldest first, then its metadata) by fd and length, and where guest
/// memory's 4 KiB pages end (abi's `small_pages_end`, which the host
/// works out).
pub struct Image {
    pub files: Vec<(RawFd, usize)>,
    pub small_pages_end: u64,
    /// The kernel, a flat binary in a file, by fd and page-padded length.
    pub kernel: (RawFd, usize),
}

// SAFETY: the mapping is the Mmap's own, unmapped only by its drop; a
// layer is mapped read-only, so VMs on several threads can share it, and
// every write to guest RAM (the guest's in KVM_RUN, `hypercall`'s
// response, `give_back`'s madvise, the copies through `Memory::ram_mut`) goes
// through the `Memory` that owns it, under `&mut`.
unsafe impl Send for Mmap {}
// SAFETY: as Send's.
unsafe impl Sync for Mmap {}

impl Memory {
    /// A VM's memory: `ram` bytes of zeroed RAM (but the kernel's slot, its
    /// file's, copy-on-write), then each of an image's
    /// files (its layers, then its metadata), each from a 2 MiB boundary,
    /// read-only: the guest copies a file into RAM before it changes it
    /// (files.md's I1), so its pages load on first touch, VMs share them in
    /// the host's page cache (any image with the layer), and a guest write
    /// to one ends the run (`kvm_vm`'s read-only slot) where the host would
    /// have copied it. RAM is in 2 MiB host pages where possible: shorter
    /// EPT walks make memory-heavy programs up to 20% faster. Not below
    /// `small_pages_end`, where the kernel touches little, nor in RAM's top
    /// `SMALL_TOP`, where program pages start (frames go from the top down)
    /// and an idle shell holds a few hundred KB: whole 2 MiB pages there
    /// would cost each VM MBs for nothing.
    pub fn new(ram: u64, image: &Image) -> io::Result<Self> {
        const SMALL_TOP: usize = HUGE_PAGE_SIZE as usize;
        let ram_len = ram as usize;
        let huge = HUGE_PAGE_SIZE as usize;
        let image_len =
            image.files.iter().fold(0usize, |end, (_, len)| end.next_multiple_of(huge) + len);
        let len = ram_len + image_len;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        // Whole 2 MiB pages, which Linux (6.7 on) places on a 2 MiB
        // boundary: KVM maps a 2 MiB host page as one only where guest and
        // host addresses agree within it. The tail is unmapped after: left,
        // it merged with writable memory mapped just past it (another VM's
        // RAM, in tests), which smaps then counted as this VM's.
        let mut m = Mmap::new(len.next_multiple_of(huge), prot, flags, -1)?;
        // SAFETY: the tail past `len` is the mapping's own, and no one's.
        unsafe { libc::munmap(m.ptr.wrapping_add(len).cast(), m.len - len) };
        m.len = len;
        let low = image.small_pages_end as usize;
        let high = ram_len - SMALL_TOP;
        // SAFETY: a hint on the mapping's own range; nothing in it changes.
        unsafe { libc::madvise(m.ptr.wrapping_add(low).cast(), high - low, libc::MADV_HUGEPAGE) };
        // Flags of its own, too: the next VM's memory, placed just below
        // and one writable mapping until its image goes in, merged with it.
        // SAFETY: as the hint above.
        unsafe { libc::madvise(m.ptr.cast(), low, libc::MADV_NOHUGEPAGE) };
        // The kernel in its slot, copy-on-write from its file: the guest's
        // writes (.data, .bss) copy a page, its code never does, and a
        // start copies none of it. Still RAM, one KVM slot with the rest.
        let (fd, kernel_len) = image.kernel;
        let slot = m.ptr.wrapping_add(KERNEL_SLOT.0 as usize).cast();
        let flags = libc::MAP_PRIVATE | libc::MAP_FIXED;
        // SAFETY: MAP_FIXED over RAM's kernel slot, which nothing has
        // touched: the kernel's bytes go where zeros were.
        if unsafe { libc::mmap(slot, kernel_len, prot, flags, fd, 0) } == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let mut at = 0usize; // from RAM's end
        for &(fd, len) in &image.files {
            at = at.next_multiple_of(huge);
            let flags = libc::MAP_PRIVATE | libc::MAP_FIXED;
            let to = m.ptr.wrapping_add(ram_len + at).cast();
            // SAFETY: MAP_FIXED over the mapping's own range past RAM, which
            // nothing has touched: the file's bytes go where zeros were.
            if unsafe { libc::mmap(to, len, libc::PROT_READ, flags, fd, 0) } == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            // So the page cache's 2 MiB pieces map whole, here and in KVM.
            // SAFETY: a hint on the range just mapped.
            unsafe { libc::madvise(to, len, libc::MADV_HUGEPAGE) };
            at += len;
        }
        Ok(Memory::over(m, ram))
    }

    /// `map` as guest memory, its first `ram` bytes RAM: `new`'s, or a
    /// fuzz target's mapping of RAM alone. The one way to make a Memory.
    pub fn over(map: Mmap, ram: u64) -> Self {
        assert!(ram as usize <= map.len, "RAM is in the mapping");
        assert!(ram >= HYPERCALL_AREA.1, "the call area is in RAM");
        Memory { map, ram }
    }

    /// RAM, to read.
    pub fn ram(&self) -> &[u8] {
        &self.map[..self.ram as usize]
    }

    /// Give the host back each 2 MiB page of RAM whose frames are all
    /// free, by the kernel's free counts (abi's `FREE_COUNTS`). Only ever
    /// with the vCPU stopped at a call, never inside an allocation, so the
    /// counts are a finished state: `&mut`, which only the run loop (a
    /// host's wait, through `Host::respond`'s `give_back`) and the host
    /// holding a stopped VM have. Whole pages only: giving back part of
    /// one splits it into 4 KiB pages, which the next use pays for in EPT
    /// faults. The counts are the guest's words: an address is the host's,
    /// from a count's index, and within RAM; not the first 2 MiB, the call
    /// area's, whose request a host's wait still reads. A page given back
    /// twice, or one the guest still uses (a kernel's bug), is the guest's
    /// loss alone: it reads zeros or its old data. `advice` is madvise's:
    /// MADV_FREE, lazily (the host takes the pages when it is short of
    /// memory, and until then the guest's next use costs no fault-in, so
    /// the kernel zeroes a frame it reuses), or MADV_DONTNEED, at once
    /// (before a branch's fork, which would share the pages, and MADV_FREE
    /// skips a page another process maps).
    pub fn give_back(&mut self, advice: libc::c_int) {
        let pages = (self.ram / HUGE_PAGE_SIZE) as usize;
        let counts_end = FREE_COUNTS + pages as u64 * FREE_COUNT_BYTES;
        assert!(counts_end <= self.ram, "the free counts are in RAM");
        // SAFETY: the counts, a u16 for each of RAM's 2 MiB pages from
        // FREE_COUNTS, lie in RAM (asserted), past the call area a
        // caller may hold.
        let counts = unsafe {
            let at = self.map.ptr.add(FREE_COUNTS as usize);
            slice::from_raw_parts(at.cast::<[u8; 2]>(), pages)
        };
        for run in free_runs(counts) {
            // SAFETY: the run is RAM's (`free_runs`), the guest's to give
            // up; no reference of ours reads it after.
            unsafe { libc::madvise(self.map.ptr.add(run.start).cast(), run.len(), advice) };
        }
    }

    /// RAM, to write: the image past it is read-only, so no `&mut`
    /// reaches it.
    pub fn ram_mut(&mut self) -> &mut [u8] {
        // SAFETY: the mapping's first `ram` bytes (within it: `over`) live
        // as long as self and `&mut` borrows them alone; RAM is mapped
        // read-write (`new`'s, or a caller's of `Mmap::new` with PROT_WRITE).
        unsafe { slice::from_raw_parts_mut(self.map.ptr, self.ram as usize) }
    }
}

impl Mmap {
    pub fn new(len: usize, prot: i32, flags: i32, fd: i32) -> io::Result<Self> {
        let len = len.next_multiple_of(PAGE_SIZE as usize);
        // SAFETY: a new mapping, where the kernel chooses (no MAP_FIXED from
        // our callers): it replaces nothing.
        let ptr = unsafe { libc::mmap(ptr::null_mut(), len, prot, flags, fd, 0) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mmap { ptr: ptr as *mut u8, len })
    }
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
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
    }
}

/// A KVM VM with `memory`: its RAM one memory slot, and the image another,
/// read-only, so that a guest write to it is an exit (`run`'s unexpected
/// one, `MmioWrite`) where the host would make a private copy (a slot's
/// cost grows with its size on 6.8, not on 7.0: `docs/vmm.md`).
fn kvm_vm(memory: &Memory) -> Result<VmFd, Box<dyn Error>> {
    let vm = Kvm::new()?.create_vm()?;
    // First: setting the filter waits out an SRCU grace period, which on
    // a VM with none yet is expedited (40 us); after the slots' it was a
    // normal one, 4 ms of every start (`vmm.md`).
    msr_filter(&vm)?;
    let ram = memory.ram;
    let slots = [(0, 0, 0..ram), (1, KVM_MEM_READONLY, ram..memory.map.len as u64)];
    for (slot, flags, range) in slots {
        let region = kvm_userspace_memory_region {
            slot,
            flags,
            guest_phys_addr: range.start,
            memory_size: range.end - range.start,
            userspace_addr: memory.map.ptr as u64 + range.start,
        };
        // SAFETY: `memory` outlives the VM: a VM's are both `Vm`'s, its
        // fds dropped first, and a teardown child's forgotten together.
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
/// are assumed that recent, unchecked: on an older one a program would
/// fault on an instruction it was told exists. Not AVX-512 or ADX, which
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

/// The boot page tables, in `ram`: a PML4 and two PDPTs of 1 GiB pages, a
/// page each, no lower levels: the direct map of the first 512 GiB (RAM and
/// the image, so the kernel reaches any physical address at DIRECT_MAP plus
/// it) and the kernel's 1 GiB at KERNEL_VIRT (where it is linked). The
/// kernel builds the program's half itself.
fn boot_page_tables(ram: &mut [u8]) {
    const HUGE: u64 = 1 << 7; // "PS": page table entry bits beside picobox-abi's
    const ENTRY_SIZE: u64 = 8;
    const PML4_SHIFT: u32 = 39;
    const PDPT_SHIFT: u32 = 30;
    let [direct, kernel] = [1, 2].map(|i| BOOT_PAGE_TABLES.0 + i * PAGE_SIZE);
    let index = |virt: u64, shift: u32| {
        let entry = (virt >> shift) % TABLE_ENTRIES as u64;
        entry * ENTRY_SIZE
    };
    let mut write = |addr: u64, entry: u64| {
        ram[addr as usize..][..ENTRY_SIZE as usize].copy_from_slice(&entry.to_le_bytes());
    };
    write(BOOT_PAGE_TABLES.0 + index(DIRECT_MAP, PML4_SHIFT), direct | PRESENT | WRITABLE);
    for i in 0..TABLE_ENTRIES as u64 {
        write(direct + i * ENTRY_SIZE, (i << PDPT_SHIFT) | PRESENT | WRITABLE | HUGE | GLOBAL);
    }
    write(BOOT_PAGE_TABLES.0 + index(KERNEL_VIRT, PML4_SHIFT), kernel | PRESENT | WRITABLE);
    write(kernel + index(KERNEL_VIRT, PDPT_SHIFT), PRESENT | WRITABLE | HUGE | GLOBAL);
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
    vcpu.set_msrs(&msrs)?;

    // The kernel's _start (its arch.rs), which the build puts first.
    let rip = KERNEL_VIRT + KERNEL_SLOT.0;
    vcpu.set_regs(&kvm_regs { rip, rflags: RFLAGS_RESERVED, ..Default::default() })?;
    Ok(vcpu)
}

/// The guest's MSRs, `GUEST_MSRS` and no other: its rdmsr or wrmsr of
/// another exits here (`run`'s Refused) where KVM would have answered it,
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

fn new_vcpu(vm: &VmFd) -> Result<VcpuFd, Box<dyn Error>> {
    let vcpu = vm.create_vcpu(0)?;
    vcpu.set_cpuid2(&CpuId::from_entries(PINNED)?)?;
    Ok(vcpu)
}

// ## Probes, the host's alone (its trace's): `run` returns on them

/// RFLAGS' resume flag: the instruction at rip runs without its breakpoint.
const RFLAGS_RF: u64 = 1 << 16;
/// The debug exception's vector.
const DEBUG_VECTOR: u8 = 1;
/// DR6's B0 to B3: which breakpoint register's address the guest reached.
const DR6_BREAKPOINTS: u64 = 0xf;

#[cfg(test)]
mod tests {
    use super::*;

    /// No Memory has RAM past its mapping: `give_back`'s madvise would reach
    /// beyond it.
    #[test]
    #[should_panic(expected = "RAM is in the mapping")]
    fn ram_past_the_mapping_is_refused() {
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let map = Mmap::new(PAGE_SIZE as usize, rw, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1);
        Memory::over(map.unwrap(), 2 * PAGE_SIZE);
    }

    /// No Memory has RAM ending before the call area's end: `hypercall`
    /// reads and writes there.
    #[test]
    #[should_panic(expected = "the call area is in RAM")]
    fn ram_short_of_the_call_area_is_refused() {
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let map = Mmap::new(PAGE_SIZE as usize, rw, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1);
        Memory::over(map.unwrap(), PAGE_SIZE);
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

    /// For every way of 12 pages' counts being all free or not (all
    /// `free_runs` looks at: a count is 512 or it isn't; the others here
    /// 0, 511, 513 and u16::MAX in turn), the runs are each page counted
    /// free but the first, exactly, as whole 2 MiB pages within RAM, and
    /// as few as can be (no two adjacent).
    #[test]
    fn free_runs_are_whole_pages_of_ram_past_the_first() {
        const PAGES: usize = 12;
        let huge = HUGE_PAGE_SIZE as usize;
        let others = [0, HUGE_PAGE_FRAMES - 1, HUGE_PAGE_FRAMES + 1, u16::MAX];
        for free in 0..1u32 << PAGES {
            let is_free = |page: usize| free & (1 << page) != 0;
            let count =
                |page: usize| if is_free(page) { HUGE_PAGE_FRAMES } else { others[page % 4] };
            let counts: Vec<[u8; 2]> = (0..PAGES).map(|page| count(page).to_le_bytes()).collect();
            let runs = free_runs(&counts);
            for run in &runs {
                let whole = run.start.is_multiple_of(huge) && run.end.is_multiple_of(huge);
                assert!(
                    whole && huge <= run.start && run.start < run.end && run.end <= PAGES * huge
                );
            }
            let given: Vec<usize> =
                runs.iter().flat_map(|run| run.start / huge..run.end / huge).collect();
            let expected: Vec<usize> = (1..PAGES).filter(|&page| is_free(page)).collect();
            assert_eq!(given, expected, "{free:#b}");
            assert!(runs.windows(2).all(|pair| pair[0].end < pair[1].start), "{free:#b}");
        }
    }

    /// What `give_back` gives back is the 2 MiB pages whose free count is
    /// all their frames, dropped whole, and nothing else: not a page one
    /// frame short, nor one whose count is past any page's (the guest's
    /// word), nor the first 2 MiB, the call area's, whatever its count.
    #[test]
    fn give_back_takes_only_pages_counted_all_free() {
        const PAGES: usize = 6;
        let huge = HUGE_PAGE_SIZE as usize;
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let map = Mmap::new(PAGES * huge, rw, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1);
        let mut memory = Memory::over(map.unwrap(), (PAGES * huge) as u64);
        memory.ram_mut().fill(1);
        let all = HUGE_PAGE_FRAMES;
        for (page, count) in [all, all - 1, all, all, u16::MAX, all].into_iter().enumerate() {
            let at = FREE_COUNTS as usize + page * FREE_COUNT_BYTES as usize;
            memory.ram_mut()[at..][..2].copy_from_slice(&count.to_le_bytes());
        }
        memory.give_back(libc::MADV_DONTNEED);

        let page = |p: usize| &memory.ram()[p * huge..][..huge];
        let all_are = |byte: u8, bytes: &[u8]| bytes.iter().all(|&b| b == byte);
        // Page 1's bytes past the counts, which hold other values.
        let past_counts = FREE_COUNTS as usize + PAGES * FREE_COUNT_BYTES as usize - huge;
        let kept =
            all_are(1, page(0)) && all_are(1, &page(1)[past_counts..]) && all_are(1, page(4));
        assert!(kept, "a page kept is changed");
        assert!([2, 3, 5].iter().all(|&p| all_are(0, page(p))), "a page not given back whole");
    }
}
