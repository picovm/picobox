//! Minimal KVM VMM (x86-64; arm64 as a second backend). Maps a file system
//! image read-only into the guest, copies our guest kernel and the command
//! into guest RAM, and starts the kernel, which does everything else. The
//! memory map and devices are defined in `worldline-abi`; arch/ sets up the
//! vCPU.

use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::{ptr, slice};
use worldline_abi::{
    BOOT, BOOT_PROFILE, CONSOLE, EXIT, IMAGE, KERNEL_ADDR, LOG, OUT_BUF, OUT_BUF_SIZE, PANIC,
    RAM_SIZE,
};

#[cfg_attr(target_arch = "x86_64", path = "arch/x86_64.rs")]
#[cfg_attr(target_arch = "aarch64", path = "arch/aarch64.rs")]
mod arch;

/// The guest kernel, built by cargo as an artifact dependency for its own
/// target. It is part of the VMM: a VMM version always runs the same kernel.
const KERNEL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WORLDLINE_KERNEL"));
// The boot block follows it in guest RAM.
const _: () = assert!(KERNEL.len() <= (BOOT - KERNEL_ADDR) as usize);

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
}

// An image is mapped read-only, so VMs on several threads can share it.
unsafe impl Send for Mmap {}
unsafe impl Sync for Mmap {}

impl Mmap {
    /// Zeroed memory of at least `len` bytes, for guest RAM: in 2 MiB host
    /// pages where possible, so the guest's TLB misses walk shorter EPT
    /// tables (memory-heavy programs run up to 20% faster; a VM's pages are
    /// then allocated 2 MiB at a time).
    fn anon(len: usize) -> io::Result<Self> {
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let m = Self::new(len, libc::PROT_READ | libc::PROT_WRITE, flags, -1)?;
        unsafe { libc::madvise(m.ptr.cast(), m.len, libc::MADV_HUGEPAGE) };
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
        Ok(Mmap {
            ptr: ptr as *mut u8,
            len,
        })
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
/// devices or interrupts, this and guest RAM are all of its state.
pub struct Vm<'a> {
    // Dropped in this order: the vCPU and the VM before the memory they map.
    vcpu: VcpuFd,
    _vm: VmFd,
    ram: Mmap,
    /// The VM must not outlive the image it maps.
    _image: &'a Mmap,
}

impl<'a> Vm<'a> {
    /// A fresh VM about to start the kernel, which will run `cmd` (argv)
    /// with environment `env` in directory `cwd` (created if missing), on
    /// the file system `image` (worldline-image format).
    pub fn new(
        image: &'a Mmap,
        cmd: &[&str],
        env: &[&str],
        cwd: &str,
        profile: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let mut ram = Mmap::anon(RAM_SIZE as usize)?;
        let mem = ram.as_mut_slice();
        mem[KERNEL_ADDR as usize..][..KERNEL.len()].copy_from_slice(KERNEL);
        let mut boot = (image.len() as u64).to_le_bytes().to_vec();
        boot.extend((cmd.len() as u32).to_le_bytes());
        boot.extend((env.len() as u32).to_le_bytes());
        let flags = if profile { BOOT_PROFILE } else { 0 };
        boot.extend(flags.to_le_bytes());
        for s in cmd.iter().chain(env).chain([&cwd]) {
            boot.extend(s.as_bytes());
            boot.push(0);
        }
        if boot.len() > (OUT_BUF - BOOT) as usize {
            return Err("the command and its environment are too long".into());
        }
        mem[BOOT as usize..][..boot.len()].copy_from_slice(&boot);

        let kvm = Kvm::new()?;
        let vm = kvm.create_vm()?;
        let regions = [
            (0, RAM_SIZE, ram.ptr, 0),
            (
                IMAGE,
                image.len() as u64,
                image.as_ptr() as *mut u8,
                KVM_MEM_READONLY,
            ),
        ];
        for (slot, (guest_phys_addr, memory_size, ptr, flags)) in regions.into_iter().enumerate() {
            unsafe {
                vm.set_user_memory_region(kvm_userspace_memory_region {
                    slot: slot as u32,
                    flags,
                    guest_phys_addr,
                    memory_size,
                    userspace_addr: ptr as u64,
                })?;
            }
        }
        let vcpu = arch::create_vcpu(&kvm, &vm, ram.as_mut_slice(), KERNEL_ADDR)?;
        Ok(Vm {
            vcpu,
            _vm: vm,
            ram,
            _image: image,
        })
    }

    /// Run until the program exits or the kernel panics, sending the
    /// program's output to `console` and kernel messages to `log`.
    pub fn run(
        &mut self,
        console: &mut dyn Write,
        log: &mut dyn Write,
    ) -> Result<Exit, Box<dyn Error>> {
        loop {
            match self.vcpu.run()? {
                VcpuExit::MmioWrite(reg @ (CONSOLE | LOG), data) => {
                    let len = u64::from_le_bytes(data.try_into()?) as usize;
                    let bytes = &self.ram[OUT_BUF as usize..][..len.min(OUT_BUF_SIZE)];
                    match reg {
                        CONSOLE => console.write_all(bytes)?,
                        _ => log.write_all(bytes)?,
                    }
                }
                VcpuExit::MmioWrite(EXIT, data) => return Ok(Exit::Code(data[0])),
                VcpuExit::MmioWrite(PANIC, _) => return Ok(Exit::KernelPanic),
                exit => return Err(format!("unexpected VM exit: {exit:?}").into()),
            }
        }
    }
}
