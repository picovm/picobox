//! Minimal KVM VMM (x86-64). Maps guest RAM and a disk (the file system
//! image, mapped private) into the guest, copies the kernel it is given
//! and the command into guest RAM, and starts the kernel, which does everything else. The memory map and
//! the hypercall's calls are defined in `kernook-abi`; arch.rs
//! sets up the vCPU.

use kernook_abi::*;
use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use std::error::Error;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::{ptr, slice};

mod arch;

pub use arch::State;
pub use kvm_bindings::kvm_regs;

/// What a VM runs: a command, as `docker run` gives it.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    /// The command (argv), its environment, and its directory (created if
    /// missing).
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    /// The wall clock at boot, in ns since 1970.
    pub time: u64,
    /// The random stream's seed (the boot block's).
    pub seed: u32,
    /// RAM, in bytes: 64 MiB at least.
    pub memory: u64,
}

impl Run {
    /// The VM's RAM, `memory` rounded up to a page.
    pub fn ram(&self) -> u64 {
        self.memory.next_multiple_of(PAGE_SIZE)
    }

    /// The boot block that starts this run, on an image whose metadata is
    /// at `meta` (past its layers), the kernel logging as `log` says.
    pub fn boot_block(&self, meta: u64, log: bool) -> Vec<u8> {
        let head = Boot {
            meta,
            boot_time_ns: self.time,
            seed: self.seed,
            argc: self.cmd.len() as u32,
            envc: self.env.len() as u32,
            log,
            ram: self.ram(),
        };
        boot_block(head, self.cmd.iter().chain(&self.env).chain([&self.cwd]))
    }
}

/// What the guest asks of the host while it runs: all of the boundary
/// after boot. (A journal records a run by wrapping one, and a replay
/// answers in its place.)
pub trait Host {
    /// What the guest sends out on `channel`: the program's output
    /// (STDOUT, fd 1), its errors (STDERR, fd 2), or kernel messages (LOG).
    fn out(&mut self, channel: u32, bytes: &[u8]) -> io::Result<()>;
    /// A call whose answer comes from outside the VM (all but output,
    /// RELEASE, and EXIT), as `parse` made it: a live host's (the host
    /// crate's `answer`), or a replay's from its journal. The answer goes
    /// in `answer`, which holds the request as it came, so the answer's
    /// head keeps the request's op and channel where they are (and a
    /// host reads them there); returns its length, and whether the VM
    /// stops after it.
    fn call(&mut self, call: Call, answer: &mut [u8]) -> io::Result<Reply>;
}

/// What a `Host` gives a call: its answer's length, and whether the VM
/// goes on or stops after it (for a branch or a snapshot). A VM stops only
/// after an answer, so no call is ever in flight in a stopped one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Bytes(usize),
    Stop(usize),
}

/// RFLAGS' resume flag: the instruction at rip runs without its breakpoint.
const RFLAGS_RF: u64 = 1 << 16;
/// The debug exception's vector.
const DEBUG_VECTOR: u8 = 1;

/// How a run stopped: the guest ended, or the host stopped it after an
/// answer (`run` goes on from there, and `save` reads it for a branch or
/// snapshot).
#[derive(Debug, PartialEq, Eq)]
pub enum Ran {
    Exited(Exit),
    Paused,
    /// The guest is about to run the instruction at this address, one of
    /// `Vm::probe`'s; `run` goes on from there.
    Probe(u64),
}

/// How the guest ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// The program exited with this code.
    Code(u8),
    KernelPanic,
}

/// Page-aligned host memory from `mmap`, unmapped on drop. Untouched pages
/// cost nothing, so guest RAM can be generous.
pub struct Mmap {
    ptr: *mut u8,
    len: usize,
    /// An image's file (a layer, or its metadata), which each VM maps again
    /// into its disk.
    file: Option<File>,
}

// A layer is mapped read-only, so VMs on several threads can share it.
unsafe impl Send for Mmap {}
unsafe impl Sync for Mmap {}

impl Mmap {
    /// A VM's memory: `ram` bytes of zeroed RAM, then each of an image's
    /// files (its layers, then its metadata), one after another, read-only:
    /// the guest copies a file into RAM before it changes it (files.md's
    /// I1), so its pages load on first touch, VMs share them in the host's
    /// page cache (any image with the layer), and a guest write to one ends
    /// the run (`kvm_vm`'s read-only slot) where the host would have copied
    /// it. RAM is in 2 MiB host pages where possible: shorter EPT walks
    /// make memory-heavy programs up to 20% faster. Not below
    /// `small_pages_end`, where the kernel touches little, nor in RAM's top `SMALL_TOP`, where program pages start (frames go
    /// from the top down) and an idle shell holds a few hundred KB: whole
    /// 2 MiB pages there would cost each VM MBs for nothing.
    pub fn memory(ram: usize, image: &[Mmap]) -> io::Result<Self> {
        const SMALL_TOP: usize = 2 << 20;
        let len = ram + image.iter().map(|f| f.len).sum::<usize>();
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        // Whole 2 MiB pages, which Linux (6.7 on) places on a 2 MiB
        // boundary: KVM maps a 2 MiB host page as one only where guest and
        // host addresses agree within it. The tail is unmapped after: left,
        // it merged with writable memory mapped just past it (another VM's
        // RAM, in tests), which smaps then counted as this VM's.
        let mut m = Self::new(len.next_multiple_of(2 << 20), prot, flags, -1)?;
        unsafe { libc::munmap(m.ptr.add(len).cast(), m.len - len) };
        m.len = len;
        let meta = unsafe { kernook_image::meta::Meta::at(image.last().unwrap().ptr) };
        let low = kernook_abi::small_pages_end(len as u64, meta.inodes.len() as u64) as usize;
        let high = ram - SMALL_TOP;
        unsafe { libc::madvise(m.ptr.add(low).cast(), high - low, libc::MADV_HUGEPAGE) };
        let mut at = ram;
        for file in image {
            let fd = file.file.as_ref().unwrap().as_raw_fd();
            let flags = libc::MAP_PRIVATE | libc::MAP_FIXED;
            let to = unsafe { m.ptr.add(at) }.cast();
            let read = libc::PROT_READ;
            if unsafe { libc::mmap(to, file.len, read, flags, fd, 0) } == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            at += file.len;
        }
        Ok(m)
    }

    /// An image's file (a layer, or its metadata), read-only, rounded up to
    /// whole pages.
    pub fn layer(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        let mut m = Self::new(len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd())?;
        m.file = Some(file);
        Ok(m)
    }

    pub fn new(len: usize, prot: i32, flags: i32, fd: i32) -> io::Result<Self> {
        let len = len.next_multiple_of(PAGE_SIZE as usize);
        let ptr = unsafe { libc::mmap(ptr::null_mut(), len, prot, flags, fd, 0) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mmap { ptr: ptr as *mut u8, len, file: None })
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

/// A VM: its memory (RAM, then the image), one vCPU, and its host
/// sockets. With no devices or interrupts, this and its memory are all of
/// its state.
pub struct Vm {
    // Dropped in this order: the vCPU and the VM before the memory they map.
    vcpu: VcpuFd,
    /// Kept open: the vCPU belongs to it.
    _vm: VmFd,
    guest: Guest,
    /// With profiling on (`profile`), where the guest was at each SIGPROF.
    pub samples: Option<Vec<Vec<u64>>>,
}

/// A VM but its vCPU: all a hypercall reads and changes, so fuzz/
/// drives one with no KVM.
pub struct Guest {
    pub memory: Mmap,
    /// RAM's size: where the image starts.
    pub ram: u64,
}

impl Vm {
    /// A fresh VM about to start `kernel` (a flat binary), which will do
    /// `run` on the file system of `image` (kernook-image format: its
    /// layers, oldest first, then its metadata), and send its log
    /// (`Host::out` on LOG) as `log` says.
    pub fn new(
        kernel: &[u8],
        image: &[Mmap],
        run: &Run,
        log: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let ram = run.ram();
        let image_len: u64 = image.iter().map(|f| f.len as u64).sum();
        if ram < 64 << 20 || ram + image_len > MEMORY_MAX {
            return Err("a VM's RAM is 64 MiB or more, and 512 GiB at most with the image".into());
        }
        let mut memory = Mmap::memory(ram as usize, image)?;
        let mem = memory.as_mut_slice();
        mem[KERNEL_ADDR as usize..][..kernel.len()].copy_from_slice(kernel);
        let boot = run.boot_block(image[..image.len() - 1].iter().map(|f| f.len as u64).sum(), log);
        if boot.len() > (HYPERCALL_BUF - BOOT) as usize {
            return Err("the command and its environment are too long".into());
        }
        mem[BOOT as usize..][..boot.len()].copy_from_slice(&boot);

        let vm = kvm_vm(&memory, ram)?;
        let vcpu = arch::create_vcpu(&vm, memory.as_mut_slice())?;
        let guest = Guest { memory, ram };
        Ok(Vm { vcpu, _vm: vm, guest, samples: None })
    }

    /// Where the guest's memory (RAM, then the image) is in this process,
    /// for measuring what the host holds of it.
    pub fn memory(&self) -> std::ops::Range<usize> {
        let memory = &self.guest.memory;
        memory.ptr as usize..memory.ptr as usize + memory.len
    }

    /// The state of this stopped VM's vCPU, read here, where its KVM VM
    /// was made.
    pub fn save(&mut self) -> Result<State, Box<dyn Error>> {
        arch::save(&mut self.vcpu)
    }

    /// This VM in `state` (`save`'s), its KVM VM let go: in a forked
    /// process, whose guest memory is the host's copy-on-write copy of
    /// ours, a VM to `resume` there (KVM keeps a VM to the process that
    /// made it) or keep as a snapshot. Its host sockets close here: their
    /// connections stay the original's.
    pub fn snapshot(self, state: State) -> Snapshot {
        Snapshot { memory: self.guest.memory, ram: self.guest.ram, state }
    }

    /// Profile the guest: from now on, a SIGPROF sent to this thread (by
    /// the host's counter or timer) interrupts the guest unseen, and
    /// `samples` gets where it was. SIGPROF is blocked here but inside
    /// KVM_RUN, whose mask is empty (nook blocks nothing else), so it never
    /// interrupts a call of the host's own and is never delivered:
    /// `sample` takes it.
    pub fn profile(&mut self) -> io::Result<()> {
        const KVM_SET_SIGNAL_MASK: u64 = 0x4004_ae8b; // _IOW(KVMIO, 0x8b, 4 bytes)
        let none: [u32; 3] = [8, 0, 0]; // the kernel's sigset's length, then the set
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &sigprof(), ptr::null_mut()) };
        if unsafe { libc::ioctl(self.vcpu.as_raw_fd(), KVM_SET_SIGNAL_MASK, &none) } < 0 {
            return Err(io::Error::last_os_error());
        }
        self.samples = Some(Vec::new());
        Ok(())
    }

    /// Sample the guest, as a SIGPROF interrupted KVM_RUN (one that came
    /// while the VMM answered a call ends the next KVM_RUN at once: the
    /// call's site has the VMM's time), and take the signal, pending again
    /// under the thread's mask: where the guest is (`walk`).
    fn sample(&mut self) -> Result<(), Box<dyn Error>> {
        let now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::sigtimedwait(&sigprof(), ptr::null_mut(), &now) };
        let regs = self.vcpu.get_regs()?;
        let sample = walk(&self.guest.memory, regs.rip, regs.rsp, regs.rbp);
        self.samples.as_mut().unwrap().push(sample);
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

    /// The guest's registers, at a `Ran::Probe`.
    pub fn regs(&self) -> io::Result<kvm_regs> {
        Ok(self.vcpu.get_regs()?)
    }

    /// `len` bytes of guest memory at `addr`, a kernel address (the
    /// kernel's image and stack), if there are: a taken-over kernel's
    /// registers can hold any address.
    pub fn kernel_memory(&self, addr: u64, len: usize) -> Option<&[u8]> {
        kernel_slice(&self.guest.memory, addr, len)
    }

    /// Run until the program exits, the kernel panics, `host` stops the VM,
    /// or a probe is hit, asking `host` for what the guest needs.
    pub fn run(&mut self, host: &mut dyn Host) -> Result<Ran, Box<dyn Error>> {
        loop {
            let exit = match self.vcpu.run() {
                Err(e) if e.errno() == libc::EINTR && self.samples.is_some() => {
                    self.sample()?;
                    continue;
                }
                exit => exit?,
            };
            match exit {
                VcpuExit::IoOut(HYPERCALL, port) => {
                    if let Some(exit) = self.guest.hypercall(host, port)? {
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

impl Guest {
    /// The guest's hypercall, `port` its port write (the request's
    /// length): answered (None), or the VM's end.
    pub fn hypercall(
        &mut self,
        host: &mut dyn Host,
        port: &[u8],
    ) -> Result<Option<Ran>, Box<dyn Error>> {
        let len = request_len(port)?;
        let buf = &mut self.memory.as_mut_slice()[HYPERCALL_BUF as usize..][..HYPERCALL_BUF_SIZE];
        let request = &buf[..len];
        // Output, and frames given back: all taken, nothing from outside.
        let taken = match parse(request)? {
            Call::Output { channel, bytes } => host.out(channel, bytes).map(|_| bytes.len())?,
            Call::Release(frames) => {
                let frames = frames.to_vec(); // they are in guest RAM
                release(&frames, &self.memory, self.ram);
                frames.len()
            }
            Call::Exit(exit) => return Ok(Some(Ran::Exited(exit))),
            _ => {
                let request = request.to_vec();
                let reply = host.call(parse(&request)?, buf)?;
                return Ok(matches!(reply, Reply::Stop(_)).then_some(Ran::Paused));
            }
        };
        let buf = &mut self.memory.as_mut_slice()[HYPERCALL_BUF as usize..];
        write_answer(buf, taken as i64, 0);
        Ok(None)
    }
}

/// `len` bytes of `memory` at the kernel address `addr` (KERNEL_VIRT maps
/// physical 0), or None where they aren't all in it.
fn kernel_slice(memory: &[u8], addr: u64, len: usize) -> Option<&[u8]> {
    memory.get(usize::try_from(addr.checked_sub(KERNEL_VIRT)?).ok()?..)?.get(..len)
}

/// A profiler's sample of the guest at `rip`, its stack at `rsp` and its
/// frame at `rbp`: rip and, in the kernel, the word at the stack's top
/// (where a function without a frame of its own, compiler_builtins'
/// memcpy, returns to) and the return addresses its frame pointers chain,
/// as far as they stay in its image and stack.
pub fn walk(memory: &[u8], rip: u64, rsp: u64, rbp: u64) -> Vec<u64> {
    const FRAMES: usize = 16;
    let mut sample = vec![rip];
    // The kernel's image and its stack below it, a frame's two words
    // within: KERNEL_VIRT maps physical 0.
    let kernel = KERNEL_VIRT..KERNEL_VIRT + BOOT - 2 * size_of::<u64>() as u64;
    let word = |at: u64| read_head::<u64>(&memory[(at - KERNEL_VIRT) as usize..]);
    if rip >= KERNEL_VIRT {
        sample.push(if kernel.contains(&rsp) { word(rsp) } else { 0 });
        let mut frame = rbp;
        while sample.len() < FRAMES + 2 && kernel.contains(&frame) {
            let (caller, ret) = (word(frame), word(frame + 8));
            if !kernel.contains(&ret) || caller <= frame {
                break;
            }
            sample.push(ret);
            frame = caller;
        }
    }
    sample
}

/// A guest's request, parsed, its fields in range: each a thing the VMM
/// does. The calls a `Host` answers (`Host::call`) are those but output,
/// RELEASE, and EXIT. `Stdin` is a RECV of stdin, at most its most; a
/// `Dial` a connect, or a datagram socket, to the sockaddr `at` of
/// `family`; a `DialAgain` a dialed stream's connect asked again (`at`
/// only to connect(2), on a socket `Dial` made, an internet one, which the
/// host checks); a `Send` `bytes`, a datagram's to the sockaddr `to` (a
/// stream's empty); a `Recv` at most `most`, `peek` MSG_PEEK or 0; a
/// `Wait` the channels `listed`, each a channel and its events (u32s); a
/// `Hangup` Linux's SHUT_* or HANGUP_CLOSE.
pub enum Call<'a> {
    Output { channel: u32, bytes: &'a [u8] },
    Release(&'a [u8]),
    Exit(Exit),
    Stdin(usize),
    Dial { channel: u32, datagram: bool, family: i32, at: &'a [u8] },
    DialAgain { channel: u32, at: &'a [u8] },
    Send { channel: u32, to: &'a [u8], bytes: &'a [u8] },
    Recv { channel: u32, most: usize, peek: i32 },
    Wait { timeout: u64, listed: &'a [[u8; 8]] },
    Hangup { channel: u32, how: u32 },
}

/// `request` as a `Call`. The kernel is ours, but a program may have taken
/// it over: a request the kernel never makes (an op it doesn't know, a
/// SEND's sockaddr past its data, a RECV past the answer, a WAIT with no
/// timeout, a DIAL of no internet family: the VMM makes only internet
/// sockets, and the kernel checks a program's address first) ends the
/// VM, with an error, before any of it is used; fuzz/ holds it to that.
pub fn parse(request: &[u8]) -> Result<Call<'_>, String> {
    let Request { op, channel, arg, flags } = read_head(request);
    let data = &request[REQUEST_HEAD..];
    let most = arg as usize;
    let family = data.first_chunk().map(|f| u16::from_le_bytes(*f) as i32);
    let internet = family.filter(|&f| f == libc::AF_INET || f == libc::AF_INET6);
    let datagram = flags == DIAL_DATAGRAM;
    let call = match (op, channel) {
        (SEND, STDOUT | STDERR | LOG) => Some(Call::Output { channel, bytes: data }),
        (RELEASE, _) => Some(Call::Release(data)),
        (EXIT, _) if flags == EXIT_PANIC => Some(Call::Exit(Exit::KernelPanic)),
        (EXIT, _) => Some(Call::Exit(Exit::Code(flags as u8))),
        (RECV, STDIN) if most <= MAX_RECV => Some(Call::Stdin(most)),
        (DIAL, _) if flags == DIAL_AGAIN => Some(Call::DialAgain { channel, at: data }),
        (DIAL, _) => internet.map(|family| Call::Dial { channel, datagram, family, at: data }),
        (SEND, _) => {
            data.split_at_checked(most).map(|(to, bytes)| Call::Send { channel, to, bytes })
        }
        (RECV, _) if most <= MAX_RECV => {
            Some(Call::Recv { channel, most, peek: flags as i32 & libc::MSG_PEEK })
        }
        (WAIT, _) => data.split_first_chunk().map(|(timeout, listed)| Call::Wait {
            timeout: u64::from_le_bytes(*timeout),
            listed: listed.as_chunks().0,
        }),
        (HANGUP, _) => Some(Call::Hangup { channel, how: flags }),
        _ => None,
    };
    let (len, never) = (data.len(), "a request the kernel never makes");
    call.ok_or_else(|| {
        format!("{never}: op {op}, channel {channel}, arg {arg}, flags {flags}, {len} bytes")
    })
}

/// The request's length, from the hypercall's port write `port`: as the
/// kernel writes it, 4 bytes, a head and at most the buffer. Any other
/// write (a taken-over kernel's) ends the VM, with an error.
fn request_len(port: &[u8]) -> Result<usize, String> {
    let len = port.try_into().map(|bytes| u32::from_le_bytes(bytes) as usize);
    let len = len.ok().filter(|len| (REQUEST_HEAD..=HYPERCALL_BUF_SIZE).contains(len));
    len.ok_or_else(|| format!("a hypercall write the kernel never makes: {port:?}"))
}

/// A set of SIGPROF alone.
fn sigprof() -> libc::sigset_t {
    let mut set = unsafe { std::mem::zeroed() };
    unsafe { libc::sigaddset(&mut set, libc::SIGPROF) };
    set
}

/// A stopped VM without a KVM VM: its memory (RAM, then the image), the
/// vCPU's state; not its host sockets: in
/// the VM `resume` makes, a call on a channel dialed before is ECONNRESET. A
/// process holding one forks to `resume` it, so that it stays for the
/// next; the host writes one out and reads it back as a checkpoint.
pub struct Snapshot {
    pub memory: Mmap,
    pub ram: u64,
    pub state: State,
}

impl Snapshot {
    /// A VM again, in a KVM VM of its own.
    pub fn resume(self) -> Result<Vm, Box<dyn Error>> {
        let vm = kvm_vm(&self.memory, self.ram)?;
        let vcpu = arch::restore(&vm, &self.state)?;
        let guest = Guest { memory: self.memory, ram: self.ram };
        Ok(Vm { vcpu, _vm: vm, guest, samples: None })
    }
}

/// Give the host back the guest's free `frames`, lazily: the host takes
/// them when it is short of memory, and until then the guest's next use
/// costs no fault-in. So the guest zeroes a frame it reuses.
fn release(frames: &[u8], memory: &Mmap, ram: u64) {
    for run in runs(frames, ram) {
        let addr = unsafe { memory.ptr.add(run.start as usize) };
        unsafe { libc::madvise(addr.cast(), (run.end - run.start) as usize, libc::MADV_FREE) };
    }
}

/// The guest's `frames` (from the guest: only page-aligned ones in its RAM
/// count, each on its own; it frees none of the image's, never written) in
/// runs of adjacent ones.
fn runs(frames: &[u8], ram: u64) -> Vec<std::ops::Range<u64>> {
    let mut frames: Vec<u64> = frames.as_chunks::<8>().0.iter().map(|f| read_head(f)).collect();
    // Each frame on its own, before runs: a run's end, summed, could wrap
    // past 2^64 and pass the bound.
    frames.retain(|&frame| frame % PAGE_SIZE == 0 && frame < ram);
    frames.sort_unstable();
    let runs = frames.chunk_by(|a, b| b - a == PAGE_SIZE);
    runs.map(|run| run[0]..run[run.len() - 1] + PAGE_SIZE).collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A kernel address's bytes are in memory or None, whatever the
    /// address, however it wraps.
    #[test]
    fn kernel_slice_stays_in_memory() {
        let memory = [7u8; 64];
        let at = |offset: u64| KERNEL_VIRT.wrapping_add(offset);
        assert_eq!(kernel_slice(&memory, at(0), 8), Some(&memory[..8]));
        assert_eq!(kernel_slice(&memory, at(56), 8), Some(&memory[56..]));
        for (addr, len) in [(at(57), 8), (at(64), 1), (at(1 << 40), 8), (at(0), usize::MAX)] {
            assert_eq!(kernel_slice(&memory, addr, len), None, "{addr:#x} {len}");
        }
        for addr in [0, KERNEL_VIRT - 1, u64::MAX, at(u64::MAX - 3), at(u64::MAX)] {
            assert_eq!(kernel_slice(&memory, addr, 8), None, "{addr:#x}");
        }
    }

    /// Every run of 1 to 4 frames, from 4 pages below 2^64 to past the end
    /// of 4 pages of guest RAM: its frames in RAM, and nothing else, even
    /// where the run's end wraps past 2^64 to 0 (which would free the VMM's
    /// memory below the guest's). (The fuzzer can't see what `release`
    /// gives back: MADV_FREE is lazy.)
    #[test]
    fn release_only_guest_memory() {
        const PAGES: i64 = 4;
        let page = PAGE_SIZE as i64;
        for start in -PAGES..2 * PAGES {
            for n in 1..=4 {
                let frames: Vec<u8> =
                    (start..start + n).flat_map(|p| (p * page).to_le_bytes()).collect();
                let (from, to) = (start.max(0), (start + n).min(PAGES));
                let expected = (from < to).then_some((from * page) as u64..(to * page) as u64);
                let runs = runs(&frames, (PAGES * page) as u64);
                assert_eq!(runs, Vec::from_iter(expected), "{start} {n}");
            }
        }
    }
}
