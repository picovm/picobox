//! Minimal KVM VMM (x86-64). Maps guest RAM and a disk (the file system
//! image, mapped private) into the guest, copies the kernel it is given
//! and the command into guest RAM, and starts the kernel, which does everything else. The memory map and
//! the hypercall's calls are defined in `kernook-abi`; arch.rs
//! sets up the vCPU.

use kernook_abi::{
    ANSWER_HEAD, Answer, BOOT, Boot, EXIT, EXIT_PANIC, HYPERCALL, HYPERCALL_BUF,
    HYPERCALL_BUF_SIZE, KERNEL_ADDR, KERNEL_VIRT, LOG, MAX_RECV, MEMORY_MAX, PAGE_SIZE, RELEASE,
    REQUEST_HEAD, Request, SEND, STDERR, STDIN, STDOUT, WAIT, read_head, write_head,
};
use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use std::error::Error;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::{ptr, slice};

mod arch;
mod net;

pub use arch::State;
pub use net::Net;

/// The host's time, in ns since 1970: what answers that bring something
/// from outside carry (stdin's WAIT's by `Host::now`), and what
/// a live environment's or a run's clock catches up to when input comes
/// (see the kernel's time.rs).
fn host_time() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |d| d.as_nanos() as u64)
}

/// What the kernel logs (`Host::log`): nothing, its messages, or those
/// and a line per syscall.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Log {
    #[default]
    Off,
    On,
    Trace,
}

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
    /// Whether fd 0 reads the host's stdin; otherwise it is /dev/null.
    pub stdin: bool,
    /// RAM, in bytes: 64 MiB at least.
    pub memory: u64,
}

/// What the guest asks of the host while it runs: all of the boundary
/// after boot. (A journal records a run by wrapping one, and a replay
/// answers in its place.)
pub trait Host {
    /// The program's output (channel STDOUT, fd 1).
    fn stdout(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// The program's errors (STDERR, fd 2): with its output, unless kept
    /// apart.
    fn stderr(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stdout(bytes)
    }
    /// Kernel messages (LOG).
    fn log(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// Read stdin, for a WAIT on it (asked only if the VM has it): 0 at
    /// its end. An `Interrupted` error pauses the VM there
    /// (`Exit::Paused`).
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }
    /// When the input just read came, in ns since 1970, or 0 for no real
    /// time: the guest's wall clock catches up to it (a live environment's
    /// clock moves on between commands, as real time does).
    fn now(&mut self) -> io::Result<u64> {
        Ok(host_time())
    }
    /// A call whose answer comes from outside the VM (all but output,
    /// RELEASE, and EXIT), unless the host answers it itself (a replay,
    /// from its journal): a WAIT on stdin here, which reads it with `read`
    /// (it blocks, and may pause the VM there) for the RECV after; the rest
    /// from `net`, the VM's host sockets (and that RECV). The answer goes
    /// in `answer`; returns its length.
    fn call(&mut self, net: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        let Request { op, .. } = read_head(request);
        // The channel a WAIT lists first, after its timeout: the kernel
        // waits on stdin alone, so a WAIT that starts with it waits on
        // nothing else (one that listed more would need both here).
        if op != WAIT || read_head::<u32>(&request[REQUEST_HEAD + size_of::<u64>()..]) != STDIN {
            return Ok(net.call(request, answer));
        }
        let mut bytes = [0; MAX_RECV];
        let n = self.read(&mut bytes)?;
        net.stdin = Some(bytes[..n].to_vec());
        // Ready, and no time passed, as far as the guest knows.
        write_head(answer, Answer { result: 0, time: self.now()? });
        answer[ANSWER_HEAD..][..4].copy_from_slice(&(libc::POLLIN as u32).to_le_bytes());
        Ok(ANSWER_HEAD + 4)
    }
}

/// How the guest ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// The program exited with this code.
    Code(u8),
    KernelPanic,
    /// The host paused the VM at a WAIT for stdin (and for good): `run`
    /// resumes it, with the WAIT, and `save` reads it for a
    /// branch or snapshot.
    Paused,
}

/// Page-aligned host memory from `mmap`, unmapped on drop. Untouched pages
/// cost nothing, so guest RAM can be generous.
pub struct Mmap {
    ptr: *mut u8,
    len: usize,
    /// An image's file (a layer, or its index), which each VM maps again
    /// into its disk.
    file: Option<File>,
}

// A layer is mapped read-only, so VMs on several threads can share it.
unsafe impl Send for Mmap {}
unsafe impl Sync for Mmap {}

impl Mmap {
    /// A VM's memory: `ram` bytes of zeroed RAM, then its own copy of each
    /// of an image's files (its layers, then its index), one after another.
    /// Each file is mapped private, so its pages load on first touch, VMs
    /// share those they only read in the host's page cache (any image with
    /// the layer), and the host copies one when the guest first writes it;
    /// fork copies them as it does RAM. RAM is in 2 MiB host pages where
    /// possible: shorter EPT walks make memory-heavy programs up to 20%
    /// faster. Not below `small_pages`, where the kernel touches little,
    /// nor in RAM's top `SMALL_TOP`, where program pages start (frames go
    /// from the top down) and an idle shell holds a few hundred KB: whole
    /// 2 MiB pages there would cost each VM MBs for nothing.
    pub fn memory(ram: usize, image: &[Mmap]) -> io::Result<Self> {
        const SMALL_TOP: usize = 2 << 20;
        let len = ram + image.iter().map(|f| f.len).sum::<usize>();
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let m = Self::new(len, prot, flags, -1)?;
        let low = kernook_abi::small_pages(len as u64) as usize;
        let high = ram - SMALL_TOP;
        unsafe { libc::madvise(m.ptr.add(low).cast(), high - low, libc::MADV_HUGEPAGE) };
        let mut at = ram;
        for file in image {
            let fd = file.file.as_ref().unwrap().as_raw_fd();
            let flags = libc::MAP_PRIVATE | libc::MAP_FIXED;
            let to = unsafe { m.ptr.add(at) }.cast();
            if unsafe { libc::mmap(to, file.len, prot, flags, fd, 0) } == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            at += file.len;
        }
        Ok(m)
    }

    /// An image's file (a layer, or its index), read-only, rounded up to
    /// whole pages.
    pub fn layer(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        let mut m = Self::new(len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd())?;
        m.file = Some(file);
        Ok(m)
    }

    fn new(len: usize, prot: i32, flags: i32, fd: i32) -> io::Result<Self> {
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
    memory: Mmap,
    /// RAM's size: where the image starts.
    ram: u64,
    net: Net,
    /// Paused at this WAIT, for stdin and for good.
    paused: Option<Vec<u8>>,
    /// With profiling on (`profile`), where the guest was at each SIGPROF.
    pub samples: Option<Vec<Vec<u64>>>,
}

impl Vm {
    /// A fresh VM about to start `kernel` (a flat binary), which will do
    /// `run` on the file system of `image` (kernook-image format: its
    /// layers, oldest first, then its index), and send its log
    /// (`Host::log`) as `log` says.
    pub fn new(kernel: &[u8], image: &[Mmap], run: &Run, log: Log) -> Result<Self, Box<dyn Error>> {
        let ram = run.memory.next_multiple_of(PAGE_SIZE);
        let image_len: u64 = image.iter().map(|f| f.len as u64).sum();
        if ram < 64 << 20 || ram + image_len > MEMORY_MAX {
            return Err("a VM's RAM is 64 MiB or more, and 512 GiB at most with the image".into());
        }
        let mut memory = Mmap::memory(ram as usize, image)?;
        let mem = memory.as_mut_slice();
        mem[KERNEL_ADDR as usize..][..kernel.len()].copy_from_slice(kernel);
        let head = Boot {
            index: image[..image.len() - 1].iter().map(|f| f.len as u64).sum(),
            boot_time_ns: run.time,
            argc: run.cmd.len() as u32,
            envc: run.env.len() as u32,
            stdin: run.stdin,
            log: log != Log::Off,
            trace: log == Log::Trace,
            memory: ram,
        };
        let mut boot = vec![0; size_of::<Boot>()];
        write_head(&mut boot, head);
        for s in run.cmd.iter().chain(&run.env).chain([&run.cwd]) {
            boot.extend(s.as_bytes());
            boot.push(0);
        }
        if boot.len() > (HYPERCALL_BUF - BOOT) as usize {
            return Err("the command and its environment are too long".into());
        }
        mem[BOOT as usize..][..boot.len()].copy_from_slice(&boot);

        let vm = kvm_vm(&memory)?;
        let vcpu = arch::create_vcpu(&vm, memory.as_mut_slice())?;
        Ok(Vm { vcpu, _vm: vm, memory, ram, net: Net::default(), paused: None, samples: None })
    }

    /// Where the guest's memory (RAM, then the image) is in this process,
    /// for measuring what the host holds of it.
    pub fn memory(&self) -> std::ops::Range<usize> {
        self.memory.ptr as usize..self.memory.ptr as usize + self.memory.len
    }

    /// The state of this paused VM's vCPU, read here, where its KVM VM was
    /// made.
    pub fn save(&mut self) -> Result<State, Box<dyn Error>> {
        arch::save(&mut self.vcpu)
    }

    /// This VM in `state` (`save`'s), its KVM VM let go: in a forked
    /// process, whose guest memory is the host's copy-on-write copy of
    /// ours, a VM to `resume` there (KVM keeps a VM to the process that
    /// made it) or keep as a snapshot. Its host sockets close here: their
    /// connections stay the original's.
    pub fn snapshot(self, state: State) -> Snapshot {
        let paused = self.paused.expect("the VM isn't paused");
        Snapshot { memory: self.memory, ram: self.ram, state, paused }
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
    /// under the thread's mask. A sample is the guest's rip and, in the
    /// kernel, the word at the stack's top (where a function without a
    /// frame of its own, compiler_builtins' memcpy, returns to) and the
    /// return addresses its frame pointers chain, as far as they stay in
    /// its image and stack.
    fn sample(&mut self) -> Result<(), Box<dyn Error>> {
        const FRAMES: usize = 16;
        let now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::sigtimedwait(&sigprof(), ptr::null_mut(), &now) };
        let regs = self.vcpu.get_regs()?;
        let mut sample = vec![regs.rip];
        // The kernel's image and its stack below it, a frame's two words
        // within: KERNEL_VIRT maps physical 0.
        let kernel = KERNEL_VIRT..KERNEL_VIRT + BOOT - 2 * size_of::<u64>() as u64;
        let word = |at: u64| read_head::<u64>(&self.memory[(at - KERNEL_VIRT) as usize..]);
        if regs.rip >= KERNEL_VIRT {
            sample.push(if kernel.contains(&regs.rsp) { word(regs.rsp) } else { 0 });
            let mut frame = regs.rbp;
            while sample.len() < FRAMES + 2 && kernel.contains(&frame) {
                let (caller, ret) = (word(frame), word(frame + 8));
                if !kernel.contains(&ret) || caller <= frame {
                    break;
                }
                sample.push(ret);
                frame = caller;
            }
        }
        self.samples.as_mut().unwrap().push(sample);
        Ok(())
    }

    /// Run until the program exits, the kernel panics, or `host` pauses
    /// the VM, asking `host` for what the guest needs.
    pub fn run(&mut self, host: &mut dyn Host) -> Result<Exit, Box<dyn Error>> {
        if let Some(request) = self.paused.take()
            && !self.call(host, request)?
        {
            return Ok(Exit::Paused);
        }
        loop {
            let exit = match self.vcpu.run() {
                Err(e) if e.errno() == libc::EINTR && self.samples.is_some() => {
                    self.sample()?;
                    continue;
                }
                exit => exit?,
            };
            match exit {
                VcpuExit::IoOut(HYPERCALL, data) => {
                    let len = u32::from_le_bytes(data.try_into().unwrap()) as usize;
                    let buf = &mut self.memory.as_mut_slice()[HYPERCALL_BUF as usize..]
                        [..HYPERCALL_BUF_SIZE];
                    let Request { op, channel, flags, .. } = read_head(buf);
                    let data = &buf[REQUEST_HEAD..len];
                    match (op, channel) {
                        (SEND, STDOUT) => host.stdout(data)?,
                        (SEND, STDERR) => host.stderr(data)?,
                        (SEND, LOG) => host.log(data)?,
                        (RELEASE, _) => {
                            let frames = data.to_vec(); // they are in guest RAM
                            release(&frames, &self.memory, self.ram)
                        }
                        (EXIT, _) if flags == EXIT_PANIC => return Ok(Exit::KernelPanic),
                        (EXIT, _) => return Ok(Exit::Code(flags as u8)),
                        _ => {
                            let request = buf[..len].to_vec();
                            if !self.call(host, request)? {
                                return Ok(Exit::Paused);
                            }
                            continue;
                        }
                    }
                    // Output, and frames given back: all taken, nothing
                    // from outside.
                    let result = (len - REQUEST_HEAD) as i64;
                    let buf = &mut self.memory.as_mut_slice()[HYPERCALL_BUF as usize..];
                    write_head(buf, Answer { result, time: 0 });
                }
                exit => return Err(format!("unexpected VM exit: {exit:?}").into()),
            }
        }
    }

    /// Answer the guest's call, `request`, by `host`; false if `host`
    /// paused the VM instead (at a WAIT for stdin).
    fn call(&mut self, host: &mut dyn Host, request: Vec<u8>) -> Result<bool, Box<dyn Error>> {
        let buf = &mut self.memory.as_mut_slice()[HYPERCALL_BUF as usize..][..HYPERCALL_BUF_SIZE];
        match host.call(&mut self.net, &request, buf) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                self.paused = Some(request);
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// A set of SIGPROF alone.
fn sigprof() -> libc::sigset_t {
    let mut set = unsafe { std::mem::zeroed() };
    unsafe { libc::sigaddset(&mut set, libc::SIGPROF) };
    set
}

/// A paused VM without a KVM VM: its memory (RAM, then the image), the
/// vCPU's state, and the WAIT it is paused at; not its host sockets: in
/// the VM `resume` makes, a call on a channel dialed before is ECONNRESET. A
/// process holding one forks to `resume` it, so that it stays for the
/// next; the host writes one out and reads it back as a checkpoint.
pub struct Snapshot {
    pub memory: Mmap,
    pub ram: u64,
    pub state: State,
    pub paused: Vec<u8>,
}

impl Snapshot {
    /// A VM again, in a KVM VM of its own.
    pub fn resume(self) -> Result<Vm, Box<dyn Error>> {
        let vm = kvm_vm(&self.memory)?;
        let vcpu = arch::restore(&vm, &self.state)?;
        let Snapshot { memory, ram, paused, .. } = self;
        let net = Net::default();
        Ok(Vm { vcpu, _vm: vm, memory, ram, net, paused: Some(paused), samples: None })
    }
}

/// Give the host back the guest's free `frames` (from the guest: only
/// page-aligned ones in its memory count, each on its own), a run of
/// adjacent ones at a time. RAM's lazily: the host takes them when it is
/// short of memory, and until then the guest's next use costs no
/// fault-in. The image's
/// (frames of files deleted) at once, as `MADV_FREE` takes only anonymous
/// memory: the host drops its copy, and they read as the image again. So
/// the guest zeroes a frame it reuses.
fn release(frames: &[u8], memory: &Mmap, ram: u64) {
    let mut frames: Vec<u64> = frames.as_chunks::<8>().0.iter().map(|f| read_head(f)).collect();
    // Each frame on its own, before runs: a run's end, summed, could wrap
    // past 2^64 and pass the bound.
    frames.retain(|&frame| frame % PAGE_SIZE == 0 && frame < memory.len as u64);
    frames.sort_unstable();
    for run in frames.chunk_by(|a, b| b - a == PAGE_SIZE && (*a < ram) == (*b < ram)) {
        let len = run.len() * PAGE_SIZE as usize;
        let addr = unsafe { memory.ptr.add(run[0] as usize) };
        let advice = if run[0] < ram { libc::MADV_FREE } else { libc::MADV_DONTNEED };
        unsafe { libc::madvise(addr.cast(), len, advice) };
    }
}

/// A KVM VM with `memory`, RAM and the image, as one memory slot: a
/// slot's cost grows with its size on 6.8, not on 7.0 (`docs/vmm.md`).
fn kvm_vm(memory: &Mmap) -> Result<VmFd, Box<dyn Error>> {
    let vm = Kvm::new()?.create_vm()?;
    let region = kvm_userspace_memory_region {
        slot: 0,
        flags: 0,
        guest_phys_addr: 0,
        memory_size: memory.len as u64,
        userspace_addr: memory.ptr as u64,
    };
    unsafe { vm.set_user_memory_region(region) }?;
    Ok(vm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::ManuallyDrop;

    /// Every run of 1 to 4 frames, from 4 pages below 2^64 to past the end
    /// of 4 pages of guest memory between 4 of the VMM's own on each side:
    /// its frames in guest memory go, and nothing else, even where the
    /// run's end wraps past 2^64 to 0 (which would zero the VMM's memory
    /// below the guest's). Image frames (RAM's size 0): they go at once, so
    /// a wrong one shows.
    #[test]
    fn release_only_guest_memory() {
        const PAGES: i64 = 4;
        let size = PAGES as usize * PAGE_SIZE as usize;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
        for start in -PAGES..2 * PAGES {
            for n in 1..=4 {
                let mut host = Mmap::new(3 * size, prot, flags, -1).unwrap();
                host.as_mut_slice().fill(1);
                let ptr = unsafe { host.ptr.add(size) };
                let guest = ManuallyDrop::new(Mmap { ptr, len: size, file: None });
                let run = start..start + n;
                let frames = run.clone().flat_map(|p| (p * PAGE_SIZE as i64).to_le_bytes());
                release(&frames.collect::<Vec<_>>(), &guest, 0);
                for (page, bytes) in (-PAGES..).zip(host.chunks(PAGE_SIZE as usize)) {
                    let gone = run.contains(&page) && (0..PAGES).contains(&page);
                    assert!(bytes.iter().all(|&b| b == !gone as u8), "{run:?}");
                }
            }
        }
    }
}
