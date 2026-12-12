//! Minimal KVM VMM (x86-64). Maps guest RAM and a disk (the file system
//! image, mapped private) into the guest, copies the kernel it is given
//! and the command into guest RAM, and starts the kernel, which does everything else. The memory map and
//! the hypercall's calls are defined in `kernook-abi`; arch.rs
//! sets up the vCPU.

use kernook_abi::{
    BOOT, Boot, CLOSED, Credit, DATA, DIAL, DISK, DISK_SIZE, EXIT, EXIT_PANIC, HANGUP,
    HUGE_PAGE_SIZE, HYPERCALL, HYPERCALL_BUF, HYPERCALL_BUF_SIZE, KERNEL_ADDR, LOG, Messages,
    PAGE_SIZE, RECV, REQUEST_HEAD, Request, SEND, STDERR, STDIN, STDOUT, read_head,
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

/// The host's time, in ns since 1970: what RECV's answers carry, and what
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
    /// Read stdin, for a RECV that waits for it (asked only if the VM has
    /// it): 0 at its end. An `Interrupted` error pauses the VM there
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
    /// A DIAL, a SEND on a dialed channel, or a HANGUP, which the VM's host
    /// sockets, `net`, serve unless the host doesn't (a replay: the
    /// outside world isn't there).
    fn net(&mut self, net: &mut Net, request: &[u8]) -> io::Result<()> {
        net.call(request);
        Ok(())
    }
    /// A RECV, all that comes in, unless the host answers it itself (a
    /// replay, from its journal): stdin from `read`, which blocks, and may
    /// pause the VM there, if it lists stdin (alone); or else what `net`
    /// brings. The answer goes in `answer`; returns its length.
    fn recv(&mut self, net: &mut Net, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        let (timeout, credits, _) = recv_request(request);
        let [Credit { channel: STDIN, bytes }] = credits[..] else {
            return Ok(net.recv(timeout, &credits, Messages::new(answer)));
        };
        let mut messages = Messages::new(answer);
        let n = self.read(&mut messages.bytes()[..bytes as usize])?;
        messages.add(STDIN, if n == 0 { CLOSED } else { DATA }, n);
        Ok(messages.finish(0, self.now()?))
    }
}

/// A RECV's request: its timeout, its credits, and the frames given back.
fn recv_request(request: &[u8]) -> (u64, Vec<Credit>, &[u8]) {
    let data = &request[REQUEST_HEAD..];
    let timeout: u64 = read_head(data);
    let count = read_head::<u32>(&data[8..]) as usize;
    let (credits, frames) = data[12..].split_at(count * size_of::<Credit>());
    (timeout, credits.as_chunks::<8>().0.iter().map(|c| read_head(c)).collect(), frames)
}

/// How the guest ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// The program exited with this code.
    Code(u8),
    KernelPanic,
    /// The host paused the VM at a RECV that waits for stdin (and for
    /// good): `run` resumes it, with the RECV, and `save` reads it for a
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
    /// Zeroed memory of at least `len` bytes for guest RAM, in 2 MiB host
    /// pages where possible: shorter EPT walks make memory-heavy programs
    /// up to 20% faster. Not below `small_pages`, where the kernel touches
    /// little, nor in the top `SMALL_TOP`, where program pages start (frames
    /// go from the top down) and an idle shell holds a few hundred KB:
    /// whole 2 MiB pages there would cost each VM MBs for nothing.
    fn anon(len: usize) -> io::Result<Self> {
        const SMALL_TOP: usize = 2 << 20;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let m = Self::new(len, libc::PROT_READ | libc::PROT_WRITE, flags, -1)?;
        let low = kernook_abi::small_pages(len as u64) as usize;
        let high = m.len - SMALL_TOP;
        unsafe { libc::madvise(m.ptr.add(low).cast(), high - low, libc::MADV_HUGEPAGE) };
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

    /// A VM's disk: its own copy of each of an image's files (its layers,
    /// then its index), one after another, then zeros, DISK_SIZE in all.
    /// Each is mapped private, so its pages load on first touch, VMs share
    /// those they only read in the host's page cache (any image with the
    /// layer), and the host copies one when the guest first writes it; fork
    /// copies the disk as it does RAM. The host backs none of the rest
    /// until touched.
    fn disk(layers: &[Mmap]) -> io::Result<Self> {
        let len: usize = layers.iter().map(|l| l.len).sum();
        if len > DISK_SIZE as usize {
            return Err(io::Error::other("the image is larger than the disk"));
        }
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let disk = Self::new(DISK_SIZE as usize, prot, flags, -1)?;
        let mut at = 0;
        for layer in layers {
            let fd = layer.file.as_ref().unwrap().as_raw_fd();
            let flags = libc::MAP_PRIVATE | libc::MAP_FIXED;
            let to = unsafe { disk.ptr.add(at) }.cast();
            if unsafe { libc::mmap(to, layer.len, prot, flags, fd, 0) } == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            at += layer.len;
        }
        // Files' new pages in 2 MiB host pages: a write of many faults once
        // for each 512.
        let new = len.next_multiple_of(HUGE_PAGE_SIZE as usize);
        unsafe { libc::madvise(disk.ptr.add(new).cast(), disk.len - new, libc::MADV_HUGEPAGE) };
        Ok(disk)
    }

    fn new(len: usize, prot: i32, flags: i32, fd: i32) -> io::Result<Self> {
        let len = len.next_multiple_of(PAGE_SIZE as usize);
        let ptr = unsafe { libc::mmap(ptr::null_mut(), len, prot, flags, fd, 0) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mmap { ptr: ptr as *mut u8, len, file: None })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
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

/// A VM: guest RAM, its disk, one vCPU, and its host sockets. With no
/// devices or interrupts, this and its memory are all of its state.
pub struct Vm {
    // Dropped in this order: the vCPU and the VM before the memory they map.
    vcpu: VcpuFd,
    /// Kept open: the vCPU belongs to it.
    _vm: VmFd,
    ram: Mmap,
    disk: Mmap,
    net: Net,
    /// Paused at this RECV, which waits for stdin and for good.
    paused: Option<Vec<u8>>,
}

impl Vm {
    /// A fresh VM about to start `kernel` (a flat binary), which will do
    /// `run` on the file system of `image` (kernook-image format: its
    /// layers, oldest first, then its index), and send its log
    /// (`Host::log`) as `log` says.
    pub fn new(kernel: &[u8], image: &[Mmap], run: &Run, log: Log) -> Result<Self, Box<dyn Error>> {
        if kernel.len() > (BOOT - KERNEL_ADDR) as usize {
            return Err("the kernel overruns the boot block, which follows it".into());
        }
        let memory = run.memory;
        if !(64 << 20..=DISK).contains(&memory) {
            return Err("a VM's memory is 64 MiB to 384 GiB (the disk is above)".into());
        }
        let mut ram = Mmap::anon(memory as usize)?;
        let mem = ram.as_mut_slice();
        mem[KERNEL_ADDR as usize..][..kernel.len()].copy_from_slice(kernel);
        let head = Boot {
            index: image[..image.len() - 1].iter().map(|f| f.len as u64).sum(),
            boot_time_ns: run.time,
            argc: run.cmd.len() as u32,
            envc: run.env.len() as u32,
            stdin: run.stdin,
            log: log != Log::Off,
            trace: log == Log::Trace,
            memory: mem.len() as u64,
        };
        let head = unsafe { slice::from_raw_parts((&raw const head).cast(), size_of::<Boot>()) };
        let mut boot = head.to_vec();
        for s in run.cmd.iter().chain(&run.env).chain([&run.cwd]) {
            boot.extend(s.as_bytes());
            boot.push(0);
        }
        if boot.len() > (HYPERCALL_BUF - BOOT) as usize {
            return Err("the command and its environment are too long".into());
        }
        mem[BOOT as usize..][..boot.len()].copy_from_slice(&boot);

        let disk = Mmap::disk(image)?;
        let vm = kvm_vm(&ram, &disk)?;
        let vcpu = arch::create_vcpu(&vm, ram.as_mut_slice())?;
        Ok(Vm { vcpu, _vm: vm, ram, disk, net: Net::default(), paused: None })
    }

    /// Where guest RAM and the disk are in this process, for measuring what
    /// the host holds of them.
    pub fn memory(&self) -> [std::ops::Range<usize>; 2] {
        [&self.ram, &self.disk].map(|m| m.ptr as usize..m.ptr as usize + m.len)
    }

    /// The state of this paused VM's vCPU, read here, where its KVM VM was
    /// made.
    pub fn save(&mut self) -> Result<State, Box<dyn Error>> {
        assert!(self.paused.is_some(), "the VM isn't paused");
        arch::save(&mut self.vcpu)
    }

    /// This VM in `state` (`save`'s), its KVM VM let go: in a forked
    /// process, whose guest RAM and disk are the host's copy-on-write copy
    /// of ours, a VM to `resume` there (KVM keeps a VM to the process that
    /// made it) or keep as a snapshot. Its host sockets are reset: their
    /// connections stay the original's.
    pub fn snapshot(mut self, state: State) -> Snapshot {
        self.net.reset();
        Snapshot { ram: self.ram, disk: self.disk, net: self.net, state, paused: self.paused }
    }

    /// Run until the program exits, the kernel panics, or `host` pauses
    /// the VM, asking `host` for what the guest needs.
    pub fn run(&mut self, host: &mut dyn Host) -> Result<Exit, Box<dyn Error>> {
        if let Some(request) = self.paused.take()
            && !self.recv(host, request)?
        {
            return Ok(Exit::Paused);
        }
        loop {
            match self.vcpu.run()? {
                VcpuExit::IoOut(HYPERCALL, data) => {
                    let len = u32::from_le_bytes(data.try_into().unwrap()) as usize;
                    let buf = &mut self.ram.as_mut_slice()[HYPERCALL_BUF as usize..]
                        [..HYPERCALL_BUF_SIZE];
                    let Request { op, channel, .. } = read_head(buf);
                    let data = &buf[REQUEST_HEAD..len];
                    match (op, channel) {
                        (SEND, STDOUT) => host.stdout(data)?,
                        (SEND, STDERR) => host.stderr(data)?,
                        (SEND, LOG) => host.log(data)?,
                        (DIAL | SEND | HANGUP, _) => host.net(&mut self.net, &buf[..len])?,
                        (RECV, _) => {
                            let request = buf[..len].to_vec();
                            if !self.recv(host, request)? {
                                return Ok(Exit::Paused);
                            }
                        }
                        (EXIT, EXIT_PANIC) => return Ok(Exit::KernelPanic),
                        (EXIT, code) => return Ok(Exit::Code(code as u8)),
                        _ => unreachable!("request op {op}"),
                    }
                }
                exit => return Err(format!("unexpected VM exit: {exit:?}").into()),
            }
        }
    }

    /// Answer the guest's RECV, `request`, giving back the frames it frees;
    /// false if `host` paused the VM instead. One listing no channel only
    /// gives frames back: nothing comes, so the host isn't asked.
    fn recv(&mut self, host: &mut dyn Host, request: Vec<u8>) -> Result<bool, Box<dyn Error>> {
        let (_, credits, frames) = recv_request(&request);
        release(frames, &self.ram, &self.disk);
        let buf = &mut self.ram.as_mut_slice()[HYPERCALL_BUF as usize..][..HYPERCALL_BUF_SIZE];
        if credits.is_empty() {
            Messages::new(buf).finish(0, 0);
            return Ok(true);
        }
        match host.recv(&mut self.net, &request, buf) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                self.paused = Some(request);
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// A paused VM without a KVM VM: guest RAM, the disk, the vCPU's state,
/// and its host sockets, reset. A process holding one forks to `resume`
/// it, so that it stays for the next.
pub struct Snapshot {
    ram: Mmap,
    disk: Mmap,
    net: Net,
    state: State,
    paused: Option<Vec<u8>>,
}

impl Snapshot {
    /// A VM again, in a KVM VM of its own.
    pub fn resume(self) -> Result<Vm, Box<dyn Error>> {
        let vm = kvm_vm(&self.ram, &self.disk)?;
        let vcpu = arch::restore(&vm, &self.state)?;
        let Snapshot { ram, disk, net, paused, .. } = self;
        Ok(Vm { vcpu, _vm: vm, ram, disk, net, paused })
    }
}

/// Give the host back the guest's free `frames`, in RAM or on its disk
/// (from the guest: only page-aligned ones in them count), a run of
/// adjacent ones at a time,
/// lazily: the host takes them when it is short of memory, and until then
/// the guest's next use costs no fault-in. What they read after is the old
/// data or zeros, so the guest zeroes a frame it reuses.
fn release(frames: &[u8], ram: &Mmap, disk: &Mmap) {
    let mut frames: Vec<u64> = frames.as_chunks::<8>().0.iter().map(|f| read_head(f)).collect();
    frames.sort_unstable();
    for run in frames.chunk_by(|a, b| b - a == PAGE_SIZE) {
        let (memory, at) = if run[0] < DISK { (ram, run[0]) } else { (disk, run[0] - DISK) };
        let len = run.len() * PAGE_SIZE as usize;
        if at % PAGE_SIZE == 0 && at as usize + len <= memory.len {
            let addr = unsafe { memory.ptr.add(at as usize) };
            unsafe { libc::madvise(addr.cast(), len, libc::MADV_FREE) };
        }
    }
}

/// A KVM VM with `ram` and the disk in its memory, a slot each: on 7.0 a
/// slot costs the same whatever its size (`docs/vmm.md`).
fn kvm_vm(ram: &Mmap, disk: &Mmap) -> Result<VmFd, Box<dyn Error>> {
    let vm = Kvm::new()?.create_vm()?;
    map(&vm, 0, 0, ram)?;
    map(&vm, 1, DISK, disk)?;
    Ok(vm)
}

/// Map `memory` into `vm` at `at`, as memory slot `slot`.
fn map(vm: &VmFd, slot: u32, at: u64, memory: &Mmap) -> io::Result<()> {
    let region = kvm_userspace_memory_region {
        slot,
        flags: 0,
        guest_phys_addr: at,
        memory_size: memory.len as u64,
        userspace_addr: memory.ptr as u64,
    };
    unsafe { vm.set_user_memory_region(region) }.map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kernel too large would lose its end to the boot block.
    #[test]
    fn the_kernel_fits_below_the_boot_block() {
        let image = Mmap::layer(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml").as_path());
        let run = Run {
            cmd: vec![],
            env: vec![],
            cwd: "/".into(),
            time: 0,
            stdin: false,
            memory: 64 << 20,
        };
        let kernel = vec![0; (BOOT - KERNEL_ADDR) as usize + 1];
        let err = Vm::new(&kernel, &[image.unwrap()], &run, Log::Off).err().unwrap();
        assert!(err.to_string().contains("boot block"), "{err}");
    }
}
