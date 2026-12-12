//! Minimal KVM VMM (x86-64). Maps a file system image read-only into the
//! guest, copies our guest kernel and the command into guest RAM, and
//! starts the kernel, which does everything else. The memory map and
//! the one register's requests are defined in `worldline-abi`; arch.rs
//! sets up the vCPU.

use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use std::error::Error;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::{ptr, slice};
use worldline_abi::{
    ANSWER_HEAD, BOOT, Boot, CALL, EXIT, EXIT_PANIC, IMAGE, IO_BUF, IO_BUF_SIZE, KERNEL_ADDR, LOG,
    NET_SOCKET, NET_WAIT, READ, RELEASE, REQUEST_HEAD, STDERR, STDOUT, WRITE,
};

mod arch;
mod net;

/// RAM unless a run asks for another size (`wl run -m`; `Vm::new` takes
/// any). The host allocates only what the guest touches, but registering
/// memory with KVM takes time in proportion to its size (about 0.16 ms a
/// GiB). Large cargo builds need more than 1 GiB; Docker sets no limit.
pub const RAM_SIZE: u64 = 8 << 30;

pub use net::Net;

/// The guest kernel, built by cargo as an artifact dependency for its own
/// target. It is part of the VMM: a VMM version always runs the same kernel.
const KERNEL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WORLDLINE_KERNEL"));
// The boot block follows it in guest RAM.
const _: () = assert!(KERNEL.len() <= (BOOT - KERNEL_ADDR) as usize);

/// What the guest asks of the host while it runs: all of the boundary
/// after boot. (A journal records a run by wrapping one.)
pub trait Host {
    /// The program's output (fd 1).
    fn stdout(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// The program's errors (fd 2): with its output, unless kept apart.
    fn stderr(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stdout(bytes)
    }
    /// Kernel messages.
    fn log(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// Read stdin (asked only if the VM has it): 0 at its end. An
    /// `Interrupted` error pauses the VM there (`Exit::Paused`).
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    /// When the input just read came, in ns since 1970, or 0 for no real
    /// time: the guest's wall clock catches up to it (a live environment's
    /// clock moves on between commands, as real time does).
    fn now(&mut self) -> io::Result<u64> {
        Ok(0)
    }
    /// A network request (`Net` serves them, or refuses: no network): the
    /// answer goes in `answer`; returns its length.
    fn net(&mut self, request: &[u8], answer: &mut [u8]) -> io::Result<usize>;
}

/// How the guest ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// The program exited with this code.
    Code(u8),
    KernelPanic,
    /// The host paused the VM at a read of stdin: `run` resumes it, with
    /// the read, and `fork` copies it.
    Paused,
}

/// Page-aligned host memory from `mmap`, unmapped on drop. Untouched pages
/// cost nothing, so guest RAM can be generous.
pub struct Mmap {
    ptr: *mut u8,
    len: usize,
}

// An image is mapped read-only, so VMs on several threads can share it.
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
        let low = worldline_abi::small_pages(len as u64) as usize;
        let high = m.len - SMALL_TOP;
        unsafe { libc::madvise(m.ptr.add(low).cast(), high - low, libc::MADV_HUGEPAGE) };
        Ok(m)
    }

    /// An image file, read-only, rounded up to whole pages. The guest reads
    /// it in place: pages load on first touch, and VMs running the same
    /// image share them in the host's page cache.
    pub fn image(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        Self::new(len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd())
    }

    fn new(len: usize, prot: i32, flags: i32, fd: i32) -> io::Result<Self> {
        let len = len.next_multiple_of(4096);
        let ptr = unsafe { libc::mmap(ptr::null_mut(), len, prot, flags, fd, 0) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mmap { ptr: ptr as *mut u8, len })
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

/// A VM: guest RAM, the image mapped read-only, and one vCPU. With no
/// devices or interrupts, this and guest RAM are all of its state (but for
/// a run's host sockets, which its `Host` holds).
pub struct Vm<'a> {
    // Dropped in this order: the vCPU and the VM before the memory they map.
    vcpu: VcpuFd,
    /// Kept open: the vCPU belongs to it.
    _vm: VmFd,
    ram: Mmap,
    /// The VM must not outlive the image it maps.
    image: &'a Mmap,
    /// Paused at a read of stdin of at most this many bytes.
    paused: Option<usize>,
}

impl<'a> Vm<'a> {
    /// A fresh VM about to start the kernel, which will run `cmd` (argv)
    /// with environment `env` in directory `cwd` (created if missing), on
    /// the file system `image` (worldline-image format), with the wall clock
    /// at `time` (ns since 1970), and `memory` bytes of RAM (64 MiB at
    /// least; `RAM_SIZE` is the usual). With `stdin`, fd 0 reads the
    /// host's; without, it is /dev/null.
    pub fn new(
        image: &'a Mmap,
        cmd: &[&str],
        env: &[&str],
        cwd: &str,
        time: u64,
        stdin: bool,
        memory: u64,
    ) -> Result<Self, Box<dyn Error>> {
        if !(64 << 20..=CALL).contains(&memory) {
            return Err("a VM's memory is 64 MiB to 256 GiB (MMIO is above)".into());
        }
        let mut ram = Mmap::anon(memory as usize)?;
        let mem = ram.as_mut_slice();
        mem[KERNEL_ADDR as usize..][..KERNEL.len()].copy_from_slice(KERNEL);
        let head = Boot {
            image_len: image.len() as u64,
            wall_ns: time,
            argc: cmd.len() as u32,
            envc: env.len() as u32,
            stdin,
            memory: mem.len() as u64,
        };
        let head = unsafe { slice::from_raw_parts((&raw const head).cast(), size_of::<Boot>()) };
        let mut boot = head.to_vec();
        for s in cmd.iter().chain(env).chain([&cwd]) {
            boot.extend(s.as_bytes());
            boot.push(0);
        }
        if boot.len() > (IO_BUF - BOOT) as usize {
            return Err("the command and its environment are too long".into());
        }
        mem[BOOT as usize..][..boot.len()].copy_from_slice(&boot);

        let (kvm, vm) = kvm_vm(&ram, image)?;
        let vcpu = arch::create_vcpu(&kvm, &vm, ram.as_mut_slice(), KERNEL_ADDR)?;
        Ok(Vm { vcpu, _vm: vm, ram, image, paused: None })
    }

    /// How much guest RAM the host holds now and can't take back, in
    /// bytes: resident, less what was freed lazily (`release`).
    /// RAM is several mappings (huge pages or not, `Mmap::anon`): all of
    /// them count.
    pub fn resident(&self) -> usize {
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let ram = self.ram.ptr as usize..self.ram.ptr as usize + self.ram.len;
        let mut kb = 0;
        let mut inside = false;
        for line in smaps.lines() {
            let mut fields = line.split_whitespace();
            let (name, value) = (fields.next().unwrap_or(""), fields.next().unwrap_or(""));
            let parse = |hex| usize::from_str_radix(hex, 16).unwrap();
            match name.split_once('-') {
                Some((from, to)) => inside = parse(from) < ram.end && parse(to) > ram.start,
                None if inside && name == "Rss:" => kb += value.parse::<usize>().unwrap(),
                None if inside && name == "LazyFree:" => kb -= value.parse::<usize>().unwrap(),
                None => {}
            }
        }
        kb << 10
    }

    /// A copy of this paused VM in a new process: `fork` returns true
    /// there and false here. The child's guest RAM is the host's
    /// copy-on-write copy of ours, under its own KVM VM (KVM keeps a VM to
    /// the process that made it) and a vCPU in this one's state; both then
    /// run on their own, each with the read to answer.
    pub fn fork(&mut self) -> Result<bool, Box<dyn Error>> {
        if self.paused.is_none() {
            return Err("fork: the VM isn't paused".into());
        }
        let state = arch::save(&mut self.vcpu)?;
        match unsafe { libc::fork() } {
            -1 => Err(io::Error::last_os_error().into()),
            0 => {
                let (kvm, vm) = kvm_vm(&self.ram, self.image)?;
                self.vcpu = arch::restore(&kvm, &vm, &state)?;
                self._vm = vm;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Run until the program exits, the kernel panics, or `host` pauses
    /// the VM, asking `host` for what the guest needs.
    pub fn run(&mut self, host: &mut dyn Host) -> Result<Exit, Box<dyn Error>> {
        if let Some(len) = self.paused.take()
            && !self.read(host, len)?
        {
            return Ok(Exit::Paused);
        }
        loop {
            match self.vcpu.run()? {
                VcpuExit::MmioWrite(CALL, data) => {
                    let len = (u64::from_le_bytes(data.try_into()?) as usize).min(IO_BUF_SIZE);
                    let buf = &mut self.ram.as_mut_slice()[IO_BUF as usize..][..IO_BUF_SIZE];
                    if len < REQUEST_HEAD {
                        return Err("a request shorter than its head".into());
                    }
                    let op = u32::from_le_bytes(buf[..4].try_into()?);
                    let handle = u32::from_le_bytes(buf[4..8].try_into()?);
                    let data = REQUEST_HEAD..len;
                    match (op, handle) {
                        (WRITE, STDOUT) => host.stdout(&buf[data])?,
                        (WRITE, STDERR) => host.stderr(&buf[data])?,
                        (WRITE, LOG) => host.log(&buf[data])?,
                        (READ, _) => {
                            let size = buf[data].get(..4).ok_or("a READ without its size")?;
                            let max = u32::from_le_bytes(size.try_into()?);
                            if !self.read(host, max as usize)? {
                                return Ok(Exit::Paused);
                            }
                            continue;
                        }
                        (RELEASE, _) => {
                            let frames = buf[data].as_chunks::<8>().0.iter();
                            release(frames.map(|f| u64::from_le_bytes(*f)).collect(), &self.ram);
                        }
                        (EXIT, EXIT_PANIC) => return Ok(Exit::KernelPanic),
                        (EXIT, code) => return Ok(Exit::Code(code as u8)),
                        (NET_SOCKET..=NET_WAIT, _) => {
                            let request = buf[..len].to_vec(); // the answer goes in buf
                            host.net(&request, buf)?;
                            continue;
                        }
                        _ => return Err(format!("an unknown request: op {op}").into()),
                    }
                    // Nothing to answer: a result of 0, and no time, or the
                    // kernel would take the request's bytes for the host's.
                    self.ram.as_mut_slice()[IO_BUF as usize..][..ANSWER_HEAD].fill(0);
                }
                exit => return Err(format!("unexpected VM exit: {exit:?}").into()),
            }
        }
    }

    /// Answer the guest's read of at most `len` bytes of stdin; false if
    /// `host` paused the VM instead.
    fn read(&mut self, host: &mut dyn Host, len: usize) -> Result<bool, Box<dyn Error>> {
        let buf = &mut self.ram.as_mut_slice()[IO_BUF as usize..][..IO_BUF_SIZE];
        let (head, bytes) = buf.split_at_mut(ANSWER_HEAD);
        match host.read(&mut bytes[..len.min(IO_BUF_SIZE - ANSWER_HEAD)]) {
            Ok(n) => {
                head[..8].copy_from_slice(&(n as u64).to_le_bytes());
                head[8..].copy_from_slice(&host.now()?.to_le_bytes());
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                self.paused = Some(len);
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        }
        Ok(true)
    }
}

/// Give the host back the guest's free `frames` (from the guest: only
/// page-aligned ones in RAM count), a run of adjacent ones at a time,
/// lazily: the host takes them when it is short of memory, and until then
/// the guest's next use costs no fault-in. What they read after is the old
/// data or zeros, so the guest zeroes a frame it reuses.
fn release(mut frames: Vec<u64>, ram: &Mmap) {
    frames.retain(|&f| f % 4096 == 0 && f < ram.len as u64);
    frames.sort_unstable();
    let mut runs = frames.chunk_by(|a, b| b - a == 4096);
    for run in &mut runs {
        let addr = unsafe { ram.ptr.add(run[0] as usize) };
        unsafe { libc::madvise(addr.cast(), run.len() * 4096, libc::MADV_FREE) };
    }
}

/// A KVM VM with `ram` and `image` in its memory.
fn kvm_vm(ram: &Mmap, image: &Mmap) -> Result<(Kvm, VmFd), Box<dyn Error>> {
    let kvm = Kvm::new()?;
    let vm = kvm.create_vm()?;
    let region = |slot, guest_phys_addr, memory_size, userspace_addr, flags| {
        let r = kvm_userspace_memory_region {
            slot,
            flags,
            guest_phys_addr,
            memory_size,
            userspace_addr,
        };
        unsafe { vm.set_user_memory_region(r) }
    };
    region(0, 0, ram.len as u64, ram.ptr as u64, 0)?;
    region(1, IMAGE, image.len() as u64, image.as_ptr() as u64, KVM_MEM_READONLY)?;
    Ok((kvm, vm))
}
