//! Minimal KVM VMM (x86-64). Maps guest RAM and a disk (the file system
//! image, mapped private) into the guest, copies the kernel it is given
//! and the command into guest RAM, and starts the kernel, which does everything else. The memory map and
//! the hypercall's calls are defined in `kernook-abi`; arch.rs
//! sets up the vCPU.
//!
//! Sections, in order:
//! - Policy: a guest's request checked, and nothing else.
//! - The host and the run loop: `Host`, `Vm`, and each call answered.
//! - Lifecycle: save, snapshot, resume.
//! - Memory: guest RAM and the image, mapped.
//! - Debug hooks, the host's alone.

use kernook_abi::*;
use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use std::error::Error;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, RawFd};
use std::{ptr, slice};

mod arch;

pub use arch::Cpu;
pub use kvm_bindings::kvm_regs;

// ## Policy
//
// This section validates the guest's bytes and never acts on them: a
// request becomes a `Call` (`request_len`, `parse`), RELEASE's pages
// runs within RAM (`runs`), and a sockaddr where it goes on the host
// (`outside`), before anything uses them. A security review
// reads this section; the fuzzer's `parse` target drives its `parse`.

/// A guest's request, parsed, its fields in range: each a thing the VMM
/// does. The calls a `Host` responds to (`Host::respond`) are those but output,
/// RELEASE, and EXIT. `Stdin` is a RECV of stdin, at most its most; a
/// `Dial` a connect, or a datagram socket (of `protocol`: UDP's 0, or a
/// ping socket's ICMP), to the sockaddr `at` of `family`; a `DialAgain`
/// a dialed stream's connect asked again (`at`
/// only to connect(2), on a socket `Dial` made, an internet one, which the
/// host checks); a `Listen` a TCP listener at the sockaddr_in `at`, on
/// the host's 127.0.0.1, whose RECVs accept; a `Send` `bytes`, a datagram's to the
/// sockaddr `to` (a stream's empty); a `Recv` at most `most` (a
/// listener's: the channel its accepted connection takes), `peek`
/// MSG_PEEK or 0; a `Wait` the channels `listed`, each a channel and its events (u32s),
/// and the frames `freed` since the last give-back (the host's policy's); a
/// `Hangup` Linux's SHUT_* or HANGUP_CLOSE.
pub enum Call<'a> {
    Output { channel: u32, bytes: &'a [u8] },
    Release(&'a [u8]),
    Exit(Exit),
    Stdin(usize),
    Dial { channel: u32, datagram: bool, protocol: i32, family: i32, at: &'a [u8] },
    DialAgain { channel: u32, at: &'a [u8] },
    Listen { channel: u32, at: &'a [u8] },
    Send { channel: u32, to: &'a [u8], bytes: &'a [u8] },
    Recv { channel: u32, most: usize, peek: i32 },
    Wait { timeout: u64, freed: u32, listed: &'a [[u8; 8]] },
    Hangup { channel: u32, how: u32 },
}

/// `request` as a `Call`. The kernel is ours, but a program may have taken
/// it over: a request the kernel never makes (an op it doesn't know, a
/// SEND's sockaddr past its data, a RECV past the response, a WAIT with no
/// timeout, or no pairs or one cut short, a DIAL of no internet family: the VMM makes only internet
/// sockets, and the kernel checks a program's address first; a listen
/// beyond 127.0.0.1) ends the
/// VM, with an error, before any of it is used; fuzz/ holds it to that.
pub fn parse(request: &[u8]) -> Result<Call<'_>, String> {
    let Request { op, channel, arg, flags } = read_head(request);
    let data = &request[REQUEST_HEAD..];
    let most = arg as usize;
    let family = data.first_chunk().map(|f| u16::from_le_bytes(*f) as i32);
    let internet = family.filter(|&f| f == libc::AF_INET || f == libc::AF_INET6);
    let ping = flags == DIAL_PING;
    let datagram = flags == DIAL_DATAGRAM || ping;
    // A listen is on the host's loopback only: nothing beyond it reaches in.
    let loopback = family == Some(libc::AF_INET) && data.get(4..8) == Some(&[127, 0, 0, 1]);
    let call = match (op, channel) {
        (SEND, STDOUT | STDERR | LOG) => Some(Call::Output { channel, bytes: data }),
        (RELEASE, _) => Some(Call::Release(data)),
        (EXIT, _) if flags == EXIT_PANIC => Some(Call::Exit(Exit::KernelPanic)),
        (EXIT, _) => Some(Call::Exit(Exit::Code(flags as u8))),
        (RECV, STDIN) if most <= MAX_RECV => Some(Call::Stdin(most)),
        (DIAL, _) if flags == DIAL_AGAIN => Some(Call::DialAgain { channel, at: data }),
        (DIAL, _) if flags == DIAL_LISTEN => loopback.then_some(Call::Listen { channel, at: data }),
        (DIAL, _) => internet.map(|family| {
            // A ping socket is its family's ICMP; another the type's own
            // (TCP, UDP), the host's 0: nothing raw.
            let icmp =
                if family == libc::AF_INET { libc::IPPROTO_ICMP } else { libc::IPPROTO_ICMPV6 };
            let protocol = if ping { icmp } else { 0 };
            Call::Dial { channel, datagram, protocol, family, at: data }
        }),
        (SEND, _) => {
            data.split_at_checked(most).map(|(to, bytes)| Call::Send { channel, to, bytes })
        }
        (RECV, _) if most <= MAX_RECV => {
            Some(Call::Recv { channel, most, peek: flags as i32 & libc::MSG_PEEK })
        }
        (WAIT, _) => data.split_first_chunk().and_then(|(timeout, listed)| {
            let (listed @ [_, ..], []) = listed.as_chunks() else { return None };
            Some(Call::Wait { timeout: u64::from_le_bytes(*timeout), freed: arg, listed })
        }),
        (HANGUP, _) => Some(Call::Hangup { channel, how: flags }),
        _ => None,
    };
    let (len, never) = (data.len(), "a request the kernel never makes");
    call.ok_or_else(|| {
        format!("{never}: op {op}, channel {channel}, arg {arg}, flags {flags}, {len} bytes")
    })
}

/// The host's address on the guest's network (Docker's gateway): the one
/// address of the host's the guest reaches, at its loopback.
pub const GATEWAY: Ipv4Addr = Ipv4Addr::new(172, 17, 0, 1);

/// AWS's IPv6 instance metadata, unique-local where IPv4's is link-local.
const AWS_METADATA_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254);

/// Where the guest's sockaddr `at` (a DIAL's, a DIAL again's, a
/// datagram's SEND's) goes on the host: the gateway, IPv4 or v4-mapped, is
/// the host's 127.0.0.1; the host's other own addresses are refused,
/// None (EPERM, as a cgroup connect hook answers): loopback, any address,
/// link-local (cloud metadata at 169.254.169.254; AWS's IPv6 one at
/// fd00:ec2::254 too), and the rest of
/// 172.17/16 (other containers'). Any other address, family, or a
/// sockaddr too short for one goes as it is, for the host's call to answer.
pub fn outside(at: &[u8]) -> Option<Vec<u8>> {
    let family = at.first_chunk().map(|f| u16::from_le_bytes(*f) as i32);
    // The address: a sockaddr_in's at 4, a sockaddr_in6's at 8. An IPv4
    // UDP socket's sendto reads AF_UNSPEC's as AF_INET's.
    let v4 = at.get(4..8).and_then(|ip| <[u8; 4]>::try_from(ip).ok());
    let v6 = at.get(8..24).and_then(|ip| <[u8; 16]>::try_from(ip).ok());
    let ip = match (family, v4, v6) {
        (Some(libc::AF_INET | libc::AF_UNSPEC), Some(v4), _) => IpAddr::from(v4),
        (Some(libc::AF_INET6), _, Some(v6)) => IpAddr::from(v6),
        _ => return Some(at.to_vec()),
    };
    let mut at = at.to_vec();
    match ip.to_canonical() {
        IpAddr::V4(GATEWAY) => {
            // An IPv4 address's 4 bytes, or a v4-mapped one's last 4.
            let start = if ip.is_ipv4() { 4 } else { 20 };
            at[start..start + 4].copy_from_slice(&Ipv4Addr::LOCALHOST.octets());
        }
        IpAddr::V4(v4) if v4.is_link_local() || v4.octets()[..2] == [172, 17] => return None,
        IpAddr::V6(v6) if v6.is_unicast_link_local() || v6 == AWS_METADATA_V6 => return None,
        ip if ip.is_loopback() || ip.is_unspecified() => return None,
        _ => {}
    }
    Some(at)
}

/// The request's length, from the hypercall's port write `port`: as the
/// kernel writes it, 4 bytes, a head and at most the buffer. Any other
/// write (a taken-over kernel's) ends the VM, with an error.
fn request_len(port: &[u8]) -> Result<usize, String> {
    let len = port.try_into().map(|bytes| u32::from_le_bytes(bytes) as usize);
    let len = len.ok().filter(|len| (REQUEST_HEAD..=HYPERCALL_BUF_SIZE).contains(len));
    len.ok_or_else(|| format!("a hypercall write the kernel never makes: {port:?}"))
}

/// The guest's 2 MiB `pages` (from the guest: only aligned ones in its RAM
/// count, each on its own; it frees none of the image's, never written) in
/// runs of adjacent ones.
pub fn runs(pages: &[u8], ram: u64) -> Vec<std::ops::Range<u64>> {
    let mut pages: Vec<u64> = pages.as_chunks::<8>().0.iter().map(|f| read_head(f)).collect();
    // Each page on its own, before runs: a run's end, summed, could wrap
    // past 2^64 and pass the bound.
    pages.retain(|&page| page % HUGE_PAGE_SIZE == 0 && page < ram && ram - page >= HUGE_PAGE_SIZE);
    pages.sort_unstable();
    let runs = pages.chunk_by(|a, b| b - a == HUGE_PAGE_SIZE);
    runs.map(|run| run[0]..run[run.len() - 1] + HUGE_PAGE_SIZE).collect()
}

// ## The host and the run loop

/// What the guest asks of the host while it runs: all of the boundary
/// after boot. (A journal records a run by wrapping one, and a replay
/// responds in its place.)
pub trait Host {
    /// What the guest sends out on `channel`: the program's output
    /// (STDOUT, fd 1), its errors (STDERR, fd 2), or kernel messages (LOG).
    fn output(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()>;
    /// A call whose response comes from outside the VM (all but output,
    /// RELEASE, and EXIT), as `parse` made it: a live host's (the host
    /// crate's `respond`), or a replay's from its journal. The response goes
    /// in `response`, which holds the request as it came, so the response's
    /// head keeps the request's op and channel where they are (and a
    /// host reads them there); returns its length, and whether the VM
    /// stops after it.
    fn respond(&mut self, call: Call, response: &mut [u8]) -> io::Result<(usize, Then)>;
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
    Paused,
    /// The guest is about to run the instruction at this address, one of
    /// `Vm::probe`'s; `run` goes on from there.
    Probe(u64),
    /// A signal interrupted the guest (the profiler's, `Vm::signal_mask`;
    /// a wall limit's); `run` goes on from there.
    Signal,
}

/// How the guest ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// The program exited with this code.
    Code(u8),
    KernelPanic,
}

/// A VM: its memory (RAM, then the image) and one vCPU. With no devices
/// or interrupts, this and its memory are all of its state.
pub struct Vm {
    // Dropped in this order: the vCPU and the VM before the memory they map.
    vcpu: VcpuFd,
    #[expect(dead_code, reason = "kept open: the vCPU belongs to it")]
    kvm: VmFd,
    memory: Mmap,
    /// RAM's size: where the image starts.
    ram: u64,
}

impl Vm {
    /// A fresh VM about to start `kernel` (a flat binary) on the file
    /// system of `image` (kernook-image format, which the VMM doesn't
    /// read), handing it `boot`, the boot block as abi encodes it (what to
    /// run, and RAM's size, which the VM takes from it). Neither is checked
    /// here: the host checks both fit (`host::boot`).
    pub fn new(kernel: &[u8], image: &Image, boot: &[u8]) -> Result<Self, Box<dyn Error>> {
        let ram = read_head::<Boot>(boot).ram;
        let mut memory = Mmap::memory(ram as usize, image)?;
        let mem = memory.as_mut_slice();
        mem[KERNEL_ADDR as usize..][..kernel.len()].copy_from_slice(kernel);
        mem[BOOT_ADDR as usize..][..boot.len()].copy_from_slice(boot);

        let vm = kvm_vm(&memory, ram)?;
        let vcpu = arch::create_vcpu(&vm, memory.as_mut_slice())?;
        Ok(Vm { vcpu, kvm: vm, memory, ram })
    }

    /// The guest's memory (RAM, then the image), as this process has it:
    /// the host reads the kernel's words in it (a trace's, a profile's)
    /// and measures what it holds of it.
    pub fn guest_memory(&self) -> &[u8] {
        &self.memory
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
                    if let Some(exit) = hypercall(&mut self.memory, self.ram, host, port)? {
                        return Ok(exit);
                    }
                }
                VcpuExit::Debug(debug) if debug.dr6 & 0xf != 0 => {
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
                exit => return Err(format!("unexpected VM exit: {exit:?}").into()),
            }
        }
    }
}

/// The guest's hypercall, `port` its port write (the request's length),
/// on its `memory` (`ram` of it RAM): responded to (None), or the VM's end. A
/// function of the memory alone, so fuzz/ drives one with no KVM.
pub fn hypercall(
    memory: &mut Mmap,
    ram: u64,
    host: &mut dyn Host,
    port: &[u8],
) -> Result<Option<Ran>, Box<dyn Error>> {
    let len = request_len(port)?;
    let buf = &mut memory.as_mut_slice()[HYPERCALL_BUF_ADDR as usize..][..HYPERCALL_BUF_SIZE];
    let request = &buf[..len];
    // Output, and pages given back: all taken, nothing from outside.
    let taken = match parse(request)? {
        Call::Output { channel, bytes } => host.output(channel, bytes).map(|_| bytes.len())?,
        Call::Release(pages) => {
            let pages = pages.to_vec(); // they are in guest RAM
            release(&pages, memory, ram);
            pages.len()
        }
        Call::Exit(exit) => return Ok(Some(Ran::Exited(exit))),
        _ => {
            let request = request.to_vec();
            let (_, then) = host.respond(parse(&request)?, buf)?;
            return Ok((then == Then::Stop).then_some(Ran::Paused));
        }
    };
    let buf = &mut memory.as_mut_slice()[HYPERCALL_BUF_ADDR as usize..];
    write_response(buf, taken as i64, 0);
    Ok(None)
}

/// Give the host back the guest's free 2 MiB pages, lazily: the host takes
/// them when it is short of memory, and until then the guest's next use
/// costs no fault-in. So the guest zeroes a frame it reuses. Whole pages
/// only: giving back part of one splits it into 4 KiB pages, which the next
/// use pays for in EPT faults.
fn release(pages: &[u8], memory: &Mmap, ram: u64) {
    for run in runs(pages, ram) {
        let addr = unsafe { memory.ptr.add(run.start as usize) };
        unsafe { libc::madvise(addr.cast(), (run.end - run.start) as usize, libc::MADV_FREE) };
    }
}

// ## Lifecycle: save, snapshot, resume

/// A stopped VM without a KVM VM: its memory (RAM, then the image), the
/// vCPU's state; not its host sockets: in
/// the VM `resume` makes, a call on a channel dialed before is ECONNRESET. A
/// process holding one forks to `resume` it, so that it stays for the
/// next; the host writes one out and reads it back as a checkpoint.
pub struct State {
    pub memory: Mmap,
    pub ram: u64,
    pub cpu: Cpu,
}

impl Vm {
    /// The state of this stopped VM's vCPU, read here, where its KVM VM
    /// was made.
    pub fn save(&mut self) -> Result<Cpu, Box<dyn Error>> {
        arch::save(&mut self.vcpu)
    }

    /// This VM in `state` (`save`'s), its KVM VM let go: in a forked
    /// process, whose guest memory is the host's copy-on-write copy of
    /// ours, a VM to `resume` there (KVM keeps a VM to the process that
    /// made it) or keep as a snapshot. Its host sockets close here: their
    /// connections stay the original's.
    pub fn snapshot(self, cpu: Cpu) -> State {
        State { memory: self.memory, ram: self.ram, cpu }
    }
}

impl State {
    /// A VM again, in a KVM VM of its own.
    pub fn resume(self) -> Result<Vm, Box<dyn Error>> {
        let vm = kvm_vm(&self.memory, self.ram)?;
        let vcpu = arch::restore(&vm, &self.cpu)?;
        Ok(Vm { vcpu, kvm: vm, memory: self.memory, ram: self.ram })
    }
}

// ## Memory

/// Page-aligned host memory from `mmap`, unmapped on drop. Untouched pages
/// cost nothing, so guest RAM can be generous.
pub struct Mmap {
    ptr: *mut u8,
    len: usize,
}

/// An image as a VM maps it into its disk: each of its files (its layers,
/// oldest first, then its metadata) by fd and length, and the metadata's
/// inode count, which sizes the kernel's inode table (`small_pages_end`).
pub struct Image {
    pub files: Vec<(RawFd, usize)>,
    pub dinodes: u64,
}

// A layer is mapped read-only, so VMs on several threads can share it.
unsafe impl Send for Mmap {}
unsafe impl Sync for Mmap {}

impl Mmap {
    /// A VM's memory: `ram` bytes of zeroed RAM, then each of an image's
    /// files (its layers, then its metadata), each from a 2 MiB boundary, read-only:
    /// the guest copies a file into RAM before it changes it (files.md's
    /// I1), so its pages load on first touch, VMs share them in the host's
    /// page cache (any image with the layer), and a guest write to one ends
    /// the run (`kvm_vm`'s read-only slot) where the host would have copied
    /// it. RAM is in 2 MiB host pages where possible: shorter EPT walks
    /// make memory-heavy programs up to 20% faster. Not below
    /// `small_pages_end`, where the kernel touches little, nor in RAM's top `SMALL_TOP`, where program pages start (frames go
    /// from the top down) and an idle shell holds a few hundred KB: whole
    /// 2 MiB pages there would cost each VM MBs for nothing.
    pub fn memory(ram: usize, image: &Image) -> io::Result<Self> {
        const SMALL_TOP: usize = HUGE_PAGE_SIZE as usize;
        let huge = HUGE_PAGE_SIZE as usize;
        let image_len =
            image.files.iter().fold(0usize, |end, (_, len)| end.next_multiple_of(huge) + len);
        let len = ram + image_len;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        // Whole 2 MiB pages, which Linux (6.7 on) places on a 2 MiB
        // boundary: KVM maps a 2 MiB host page as one only where guest and
        // host addresses agree within it. The tail is unmapped after: left,
        // it merged with writable memory mapped just past it (another VM's
        // RAM, in tests), which smaps then counted as this VM's.
        let mut m = Self::new(len.next_multiple_of(HUGE_PAGE_SIZE as usize), prot, flags, -1)?;
        unsafe { libc::munmap(m.ptr.add(len).cast(), m.len - len) };
        m.len = len;
        let low = kernook_abi::small_pages_end(len as u64, image.dinodes) as usize;
        let high = ram - SMALL_TOP;
        unsafe { libc::madvise(m.ptr.add(low).cast(), high - low, libc::MADV_HUGEPAGE) };
        // Flags of its own, too: the next VM's memory, placed just below
        // and one writable mapping until its image goes in, merged with it.
        unsafe { libc::madvise(m.ptr.cast(), low, libc::MADV_NOHUGEPAGE) };
        let mut at = 0usize; // from RAM's end
        for &(fd, len) in &image.files {
            at = at.next_multiple_of(huge);
            let flags = libc::MAP_PRIVATE | libc::MAP_FIXED;
            let to = unsafe { m.ptr.add(ram + at) }.cast();
            let read = libc::PROT_READ;
            if unsafe { libc::mmap(to, len, read, flags, fd, 0) } == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            // So the page cache's 2 MiB pieces map whole, here and in KVM.
            unsafe { libc::madvise(to, len, libc::MADV_HUGEPAGE) };
            at += len;
        }
        Ok(m)
    }

    pub fn new(len: usize, prot: i32, flags: i32, fd: i32) -> io::Result<Self> {
        let len = len.next_multiple_of(PAGE_SIZE as usize);
        let ptr = unsafe { libc::mmap(ptr::null_mut(), len, prot, flags, fd, 0) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mmap { ptr: ptr as *mut u8, len })
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl std::ops::Deref for Mmap {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
    }
}

/// A KVM VM with `memory`: its first `ram` bytes, RAM, one memory slot,
/// and the image another, read-only, so that a guest write to it is an
/// exit (`run`'s unexpected one, `MmioWrite`) where the host would make a
/// private copy (a slot's cost grows with its size on 6.8, not on 7.0:
/// `docs/vmm.md`).
fn kvm_vm(memory: &Mmap, ram: u64) -> Result<VmFd, Box<dyn Error>> {
    let vm = Kvm::new()?.create_vm()?;
    let slots = [(0, 0, 0..ram), (1, KVM_MEM_READONLY, ram..memory.len as u64)];
    for (slot, flags, range) in slots {
        let region = kvm_userspace_memory_region {
            slot,
            flags,
            guest_phys_addr: range.start,
            memory_size: range.end - range.start,
            userspace_addr: memory.ptr as u64 + range.start,
        };
        unsafe { vm.set_user_memory_region(region) }?;
    }
    Ok(vm)
}

// ## Debug hooks, the host's alone (the profiler's): no guest call reaches them

/// RFLAGS' resume flag: the instruction at rip runs without its breakpoint.
const RFLAGS_RF: u64 = 1 << 16;
/// The debug exception's vector.
const DEBUG_VECTOR: u8 = 1;

impl Vm {
    /// Let any signal reach KVM_RUN, which then ends with `Ran::Signal`
    /// (KVM_RUN's own mask empty, whatever the thread's): a thread that
    /// blocks a signal (the profiler's SIGPROF) sees it only there, never
    /// in a call of its own.
    pub fn signal_mask(&mut self) -> io::Result<()> {
        const KVM_SET_SIGNAL_MASK: u64 = 0x4004_ae8b; // _IOW(KVMIO, 0x8b, 4 bytes)
        let none: [u32; 3] = [8, 0, 0]; // the kernel's sigset's length, then the set
        if unsafe { libc::ioctl(self.vcpu.as_raw_fd(), KVM_SET_SIGNAL_MASK, &none) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Stop `run` (`Ran::Probe`) before the guest runs any instruction at
    /// `addrs` (up to four: the CPU's breakpoint registers), with no change
    /// to what the guest does: a probe's exit runs no guest instruction.
    pub fn probe(&mut self, addrs: &[u64]) -> io::Result<()> {
        let mut debug = kvm_guest_debug {
            control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP,
            ..Default::default()
        };
        for (i, addr) in addrs.iter().enumerate() {
            debug.arch.debugreg[i] = *addr;
            debug.arch.debugreg[7] |= 1 << (2 * i); // enabled, to run (RW and LEN 0)
        }
        Ok(self.vcpu.set_guest_debug(&debug)?)
    }

    /// The guest's registers, where `run` returned (a `Ran::Probe`, a
    /// `Ran::Signal`).
    pub fn regs(&self) -> io::Result<kvm_regs> {
        Ok(self.vcpu.get_regs()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every run of 1 to 4 2 MiB pages, from 4 pages below 2^64 to past
    /// the end of 4 pages of guest RAM: its pages in RAM, and nothing else,
    /// even where the run's end wraps past 2^64 to 0 (which would free the
    /// VMM's memory below the guest's). (The fuzzer can't see what
    /// `release` gives back: MADV_FREE is lazy.)
    #[test]
    fn release_only_guest_memory() {
        const PAGES: i64 = 4;
        let page = HUGE_PAGE_SIZE as i64;
        for start in -PAGES..2 * PAGES {
            for n in 1..=4 {
                let pages: Vec<u8> =
                    (start..start + n).flat_map(|p| (p * page).to_le_bytes()).collect();
                let (from, to) = (start.max(0), (start + n).min(PAGES));
                let expected = (from < to).then_some((from * page) as u64..(to * page) as u64);
                let runs = runs(&pages, (PAGES * page) as u64);
                assert_eq!(runs, Vec::from_iter(expected), "{start} {n}");
            }
        }
        // A page past a RAM that ends within it is not RAM's.
        assert_eq!(runs(&(3 * page).to_le_bytes(), (3 * page + 4096) as u64), vec![]);
    }

    /// What `release` gives back is whole 2 MiB pages, never part of one,
    /// which would split the host's page: a 2 MiB page's 4 KiB
    /// frames past its first, or any address not on a 2 MiB boundary, give
    /// nothing back.
    /// What the host then does with the pages (keeps them huge, splits or
    /// reclaims them under pressure) is its own; this is all of ours.
    #[test]
    fn release_only_whole_2_mib_pages() {
        let ram = 4 * HUGE_PAGE_SIZE;
        let frames: Vec<u8> = (1..HUGE_PAGE_SIZE / PAGE_SIZE)
            .flat_map(|i| (HUGE_PAGE_SIZE + i * PAGE_SIZE).to_le_bytes())
            .collect();
        assert_eq!(runs(&frames, ram), vec![]);
        let pages = [HUGE_PAGE_SIZE, 3 * HUGE_PAGE_SIZE, 2 * HUGE_PAGE_SIZE + PAGE_SIZE];
        let pages: Vec<u8> = pages.iter().flat_map(|p| p.to_le_bytes()).collect();
        let whole = |r: &std::ops::Range<u64>| {
            r.start.is_multiple_of(HUGE_PAGE_SIZE) && r.end.is_multiple_of(HUGE_PAGE_SIZE)
        };
        let runs = runs(&pages, ram);
        assert!(runs.iter().all(whole), "{runs:x?}");
        assert_eq!(runs, vec![HUGE_PAGE_SIZE..2 * HUGE_PAGE_SIZE, 3 * HUGE_PAGE_SIZE..ram]);
    }
}
