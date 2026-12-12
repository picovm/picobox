//! Minimal KVM VMM (x86-64). Maps a file system image read-only into the
//! guest, copies our guest kernel and the command into guest RAM, and
//! starts the kernel, which does everything else. The memory map and
//! devices are defined in `worldline-abi`; arch.rs sets up the vCPU.

use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use std::error::Error;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::{ptr, slice};
use worldline_abi::{
    BOOT, EXIT, EXIT_PANIC, IMAGE, IO_BUF, IO_BUF_SIZE, KERNEL_ADDR, LOG, NET, RELEASE, STDERR,
    STDIN, STDOUT,
};
pub use worldline_abi::{BOOT_STDIN, RAM_SIZE};

mod arch;
mod net;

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
    /// Zeroed memory of at least `len` bytes, for guest RAM: in 2 MiB host
    /// pages where possible, so the guest's TLB misses walk shorter EPT
    /// tables (memory-heavy programs run up to 20% faster; a VM's pages are
    /// then allocated 2 MiB at a time). Not the first 4 MiB: the kernel and
    /// the start of its heap touch little of them, and whole 2 MiB pages
    /// there cost a VM 3 MB at no gain in speed.
    fn anon(len: usize) -> io::Result<Self> {
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let m = Self::new(len, libc::PROT_READ | libc::PROT_WRITE, flags, -1)?;
        const LOW: usize = 4 << 20;
        unsafe { libc::madvise(m.ptr.add(LOW).cast(), m.len - LOW, libc::MADV_HUGEPAGE) };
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
    /// least; `RAM_SIZE` is the usual). `flags` are `BOOT_*`: whether the
    /// program has stdin.
    pub fn new(
        image: &'a Mmap,
        cmd: &[&str],
        env: &[&str],
        cwd: &str,
        time: u64,
        flags: u32,
        memory: u64,
    ) -> Result<Self, Box<dyn Error>> {
        if !(64 << 20..=STDOUT).contains(&memory) {
            return Err("a VM's memory is 64 MiB to 256 GiB (MMIO is above)".into());
        }
        let mut ram = Mmap::anon(memory as usize)?;
        let mem = ram.as_mut_slice();
        mem[KERNEL_ADDR as usize..][..KERNEL.len()].copy_from_slice(KERNEL);
        let mut boot = (image.len() as u64).to_le_bytes().to_vec();
        boot.extend(time.to_le_bytes());
        boot.extend((cmd.len() as u32).to_le_bytes());
        boot.extend((env.len() as u32).to_le_bytes());
        boot.extend(flags.to_le_bytes());
        boot.extend((mem.len() as u64).to_le_bytes());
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
    pub fn resident(&self) -> usize {
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let start = format!("{:x}-", self.ram.ptr as usize);
        let (_, ram) = smaps.split_once(&start).unwrap();
        let kb = |field: &str| -> usize {
            let line = ram.lines().find(|l| l.starts_with(field)).unwrap();
            line.split_whitespace().nth(1).unwrap().parse().unwrap()
        };
        (kb("Rss:") - kb("LazyFree:")) << 10
    }

    /// A copy of this paused VM in a new process: `fork` returns true
    /// there and false here. The child's guest RAM is the host's
    /// copy-on-write copy of ours, under its own KVM VM (KVM keeps a VM to
    /// the process that made it) and a vCPU in this one's state; the two
    /// go on apart, each with the read to answer.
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
                VcpuExit::MmioWrite(
                    reg @ (STDOUT | STDERR | LOG | STDIN | NET | RELEASE),
                    data,
                ) => {
                    let len = (u64::from_le_bytes(data.try_into()?) as usize).min(IO_BUF_SIZE);
                    let buf = &mut self.ram.as_mut_slice()[IO_BUF as usize..][..IO_BUF_SIZE];
                    match reg {
                        STDOUT => host.stdout(&buf[..len])?,
                        STDERR => host.stderr(&buf[..len])?,
                        LOG => host.log(&buf[..len])?,
                        NET => {
                            let request = buf[..len].to_vec();
                            host.net(&request, buf)?;
                        }
                        RELEASE => {
                            let (frames, _) = buf[..len].as_chunks::<8>();
                            let frames = frames.iter().map(|f| u64::from_le_bytes(*f)).collect();
                            release(&self.ram, frames);
                        }
                        STDIN => {
                            if !self.read(host, len)? {
                                return Ok(Exit::Paused);
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                VcpuExit::MmioWrite(EXIT, data) => {
                    return Ok(match u64::from_le_bytes(data.try_into()?) {
                        EXIT_PANIC => Exit::KernelPanic,
                        code => Exit::Code(code as u8),
                    });
                }
                exit => return Err(format!("unexpected VM exit: {exit:?}").into()),
            }
        }
    }

    /// Answer the guest's read of at most `len` bytes of stdin; false if
    /// `host` paused the VM instead.
    fn read(&mut self, host: &mut dyn Host, len: usize) -> Result<bool, Box<dyn Error>> {
        let buf = &mut self.ram.as_mut_slice()[IO_BUF as usize..][..IO_BUF_SIZE];
        let (head, bytes) = buf.split_at_mut(16);
        match host.read(&mut bytes[..len.min(IO_BUF_SIZE - 16)]) {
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
fn release(ram: &Mmap, mut frames: Vec<u64>) {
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
