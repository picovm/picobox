//! Minimal KVM VMM (x86-64). Maps guest RAM and a disk (the file system
//! image, mapped private) into the guest, copies the kernel it is given
//! and the command into guest RAM, and starts the kernel, which does everything else. The memory map and
//! the one register's requests are defined in `worldline-abi`; arch.rs
//! sets up the vCPU.

use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use std::error::Error;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::{ptr, slice};
use worldline_abi::{
    ANSWER_HEAD, Answer, BOOT, Boot, CALL, DISK, DISK_SIZE, EXIT, EXIT_PANIC, GROW, HUGE_PAGE_SIZE,
    IO_BUF, IO_BUF_SIZE, KERNEL_ADDR, LOG, NET_SOCKET, NET_WAIT, PAGE_SIZE, READ, RELEASE,
    REQUEST_HEAD, Request, STDERR, STDOUT, WRITE, read_head, write_head,
};

mod arch;
mod net;

/// RAM unless a run asks for another size (`wl run -m`; `Vm::new` takes
/// any). The host allocates only what the guest touches, but on kernels
/// that track writes for every slot (Ubuntu 24.04's 6.8) registering it
/// costs 0.16 ms and 0.5 MiB of host memory a GiB. Files aren't in it:
/// SWE-bench Multilingual's tokio builds and tests in 1 GiB, ruff in 2.
pub const RAM_SIZE: u64 = 2 << 30;

pub use net::{Net, Reach, socket_addr};

/// The host's time, in ns since 1970: what the network's answers carry,
/// and what a live environment's or a run's clock catches up to when input
/// comes (see the kernel's time.rs).
pub fn host_time() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |d| d.as_nanos() as u64)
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
    /// RAM, in bytes: 64 MiB at least; `RAM_SIZE` is the usual.
    pub memory: u64,
}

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
    /// An image's file, which each VM maps again as its disk.
    file: Option<File>,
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

    /// An image file, read-only, rounded up to whole pages.
    pub fn image(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        let mut m = Self::new(len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd())?;
        m.file = Some(file);
        Ok(m)
    }

    /// A VM's disk: its own copy of `image`, then zeros, DISK_SIZE in all.
    /// The image is mapped private, so its pages load on first touch, VMs
    /// running it share those they only read in the host's page cache, and
    /// the host copies one when the guest first writes it; fork copies the
    /// disk as it does RAM. Untouched, the rest costs nothing here; the
    /// guest has only what it grew it to (`Vm::disk_ends`).
    fn disk(image: &Mmap) -> io::Result<Self> {
        if image.len > DISK_SIZE as usize {
            return Err(io::Error::other("the image is larger than the disk"));
        }
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let disk = Self::new(DISK_SIZE as usize, prot, flags, -1)?;
        let fd = image.file.as_ref().unwrap().as_raw_fd();
        let at = disk.ptr.cast();
        let flags = libc::MAP_PRIVATE | libc::MAP_FIXED;
        if unsafe { libc::mmap(at, image.len, prot, flags, fd, 0) } == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // Files' new pages in 2 MiB host pages: a write of many faults once
        // for each 512.
        let new = image.len.next_multiple_of(HUGE_PAGE_SIZE as usize);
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

/// A VM: guest RAM, its disk, and one vCPU. With no devices or
/// interrupts, this and its memory are all of its state (but for a run's
/// host sockets, which its `Host` holds).
pub struct Vm {
    // Dropped in this order: the vCPU and the VM before the memory they map.
    vcpu: VcpuFd,
    /// Kept open: the vCPU belongs to it.
    vm: VmFd,
    ram: Mmap,
    disk: Mmap,
    /// Where the disk's memory slots start and end: 0, the image's end,
    /// then one more for each time the guest grew it (GROW): where KVM
    /// keeps 2 bytes for each page of a slot, used or not (6.8: 0.16 ms and
    /// 0.5 MiB a GiB), the disk is as large as files have needed.
    disk_ends: Vec<u64>,
    /// Paused at a read of stdin of at most this many bytes.
    paused: Option<usize>,
}

impl Vm {
    /// A fresh VM about to start `kernel` (a flat binary), which will do
    /// `run` on the file system `image` (worldline-image format), and send
    /// its log (`Host::log`) if `log`.
    pub fn new(kernel: &[u8], image: &Mmap, run: &Run, log: bool) -> Result<Self, Box<dyn Error>> {
        let memory = run.memory;
        if !(64 << 20..=CALL).contains(&memory) {
            return Err("a VM's memory is 64 MiB to 256 GiB (MMIO is above)".into());
        }
        let mut ram = Mmap::anon(memory as usize)?;
        let mem = ram.as_mut_slice();
        mem[KERNEL_ADDR as usize..][..kernel.len()].copy_from_slice(kernel);
        let head = Boot {
            image_len: image.len() as u64,
            wall_ns: run.time,
            argc: run.cmd.len() as u32,
            envc: run.env.len() as u32,
            stdin: run.stdin,
            log,
            memory: mem.len() as u64,
        };
        let head = unsafe { slice::from_raw_parts((&raw const head).cast(), size_of::<Boot>()) };
        let mut boot = head.to_vec();
        for s in run.cmd.iter().chain(&run.env).chain([&run.cwd]) {
            boot.extend(s.as_bytes());
            boot.push(0);
        }
        if boot.len() > (IO_BUF - BOOT) as usize {
            return Err("the command and its environment are too long".into());
        }
        mem[BOOT as usize..][..boot.len()].copy_from_slice(&boot);

        let disk = Mmap::disk(image)?;
        let disk_ends = vec![0, image.len as u64];
        let (kvm, vm) = kvm_vm(&ram, &disk, &disk_ends)?;
        let vcpu = arch::create_vcpu(&kvm, &vm, ram.as_mut_slice())?;
        Ok(Vm { vcpu, vm, ram, disk, disk_ends, paused: None })
    }

    /// Where guest RAM and the disk are in this process, for measuring what
    /// the host holds of them.
    pub fn memory(&self) -> [std::ops::Range<usize>; 2] {
        [&self.ram, &self.disk].map(|m| m.ptr as usize..m.ptr as usize + m.len)
    }

    /// A copy of this paused VM in a new process: `fork` returns true
    /// there and false here. The child's guest RAM is the host's
    /// copy-on-write copy of ours, under its own KVM VM (KVM keeps a VM to
    /// the process that made it) and a vCPU in this one's state; both then
    /// run on their own, each with the read to answer.
    pub fn fork(&mut self) -> Result<bool, Box<dyn Error>> {
        assert!(self.paused.is_some(), "fork: the VM isn't paused");
        let state = arch::save(&mut self.vcpu)?;
        match unsafe { libc::fork() } {
            -1 => Err(io::Error::last_os_error().into()),
            0 => {
                let (kvm, vm) = kvm_vm(&self.ram, &self.disk, &self.disk_ends)?;
                self.vcpu = arch::restore(&kvm, &vm, &state)?;
                self.vm = vm;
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
                    let len = u64::from_le_bytes(data.try_into().unwrap()) as usize;
                    let buf = &mut self.ram.as_mut_slice()[IO_BUF as usize..][..IO_BUF_SIZE];
                    let Request { op, handle } = read_head(buf);
                    let data = &buf[REQUEST_HEAD..len];
                    match (op, handle) {
                        (WRITE, STDOUT) => host.stdout(data)?,
                        (WRITE, STDERR) => host.stderr(data)?,
                        (WRITE, LOG) => host.log(data)?,
                        (READ, _) => {
                            let max: u32 = read_head(data);
                            if !self.read(host, max as usize)? {
                                return Ok(Exit::Paused);
                            }
                            continue;
                        }
                        (RELEASE, _) => {
                            let frames = data.as_chunks::<8>().0.iter();
                            let frames = frames.map(|f| u64::from_le_bytes(*f)).collect();
                            release(frames, &self.ram, &self.disk);
                        }
                        (GROW, _) => {
                            let end: u64 = read_head(data);
                            let start = *self.disk_ends.last().unwrap();
                            // Past the disk, the slot would map the VMM's own memory.
                            assert!(start < end && end <= self.disk.len as u64);
                            let slot = self.disk_ends.len() as u32;
                            map(&self.vm, slot, DISK + start, &self.disk, start..end)?;
                            self.disk_ends.push(end);
                        }
                        (EXIT, EXIT_PANIC) => return Ok(Exit::KernelPanic),
                        (EXIT, code) => return Ok(Exit::Code(code as u8)),
                        (NET_SOCKET..=NET_WAIT, _) => {
                            let request = buf[..len].to_vec(); // the answer goes in buf
                            host.net(&request, buf)?;
                            continue;
                        }
                        _ => unreachable!("request op {op}"),
                    }
                    // Nothing to answer: a result of 0, and no time, or the
                    // kernel would take the request's bytes for the host's.
                    write_head(
                        &mut self.ram.as_mut_slice()[IO_BUF as usize..],
                        Answer { result: 0, time: 0 },
                    );
                }
                exit => return Err(format!("unexpected VM exit: {exit:?}").into()),
            }
        }
    }

    /// Answer the guest's read of at most `len` bytes of stdin; false if
    /// `host` paused the VM instead.
    fn read(&mut self, host: &mut dyn Host, len: usize) -> Result<bool, Box<dyn Error>> {
        let buf = &mut self.ram.as_mut_slice()[IO_BUF as usize..][..IO_BUF_SIZE];
        match host.read(&mut buf[ANSWER_HEAD..][..len]) {
            Ok(n) => write_head(buf, Answer { result: n as i64, time: host.now()? }),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                self.paused = Some(len);
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        }
        Ok(true)
    }
}

/// Give the host back the guest's free `frames`, in RAM or on its disk
/// (from the guest: only page-aligned ones in them count), a run of
/// adjacent ones at a time,
/// lazily: the host takes them when it is short of memory, and until then
/// the guest's next use costs no fault-in. What they read after is the old
/// data or zeros, so the guest zeroes a frame it reuses.
fn release(mut frames: Vec<u64>, ram: &Mmap, disk: &Mmap) {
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

/// A KVM VM with `ram` and the disk to `disk_ends` in its memory.
fn kvm_vm(ram: &Mmap, disk: &Mmap, disk_ends: &[u64]) -> Result<(Kvm, VmFd), Box<dyn Error>> {
    let kvm = Kvm::new()?;
    let vm = kvm.create_vm()?;
    map(&vm, 0, 0, ram, 0..ram.len as u64)?;
    for (slot, ends) in (1..).zip(disk_ends.windows(2)) {
        map(&vm, slot, DISK + ends[0], disk, ends[0]..ends[1])?;
    }
    Ok((kvm, vm))
}

/// Map `bytes` of `memory` into `vm` at `at`, as memory slot `slot`.
fn map(vm: &VmFd, slot: u32, at: u64, memory: &Mmap, bytes: Range<u64>) -> io::Result<()> {
    let region = kvm_userspace_memory_region {
        slot,
        flags: 0,
        guest_phys_addr: at,
        memory_size: bytes.end - bytes.start,
        userspace_addr: memory.ptr as u64 + bytes.start,
    };
    unsafe { vm.set_user_memory_region(region) }.map_err(io::Error::from)
}
