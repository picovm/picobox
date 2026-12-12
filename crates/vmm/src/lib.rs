//! Minimal KVM VMM (x86-64; arm64 as a second backend). Maps a file system
//! image read-only into the guest, copies our guest kernel and the command
//! into guest RAM, and starts the kernel, which does everything else. The
//! memory map and devices are defined in `worldline-abi`; arch/ sets up the
//! vCPU.

use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit};
use std::error::Error;
use std::io::Write;
use std::slice;
use worldline_abi::{BOOT, CONSOLE, EXIT, IMAGE, KERNEL_ADDR, LOG, PANIC, RAM_SIZE};

mod import;
pub use import::import;

#[cfg_attr(target_arch = "x86_64", path = "arch/x86_64.rs")]
#[cfg_attr(target_arch = "aarch64", path = "arch/aarch64.rs")]
mod arch;

/// The guest kernel, built by cargo as an artifact dependency for its own
/// target. It is part of the VMM: a VMM version always runs the same kernel.
pub const KERNEL: &[u8] = include_bytes!(env!("CARGO_BIN_FILE_WORLDLINE_KERNEL"));

/// How the guest ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// The program exited with this code.
    Code(u8),
    KernelPanic,
}

/// KVM needs guest memory page-aligned; 64 KiB covers every page size.
#[derive(Clone)]
#[repr(C, align(65536))]
struct Page([u8; 0x1_0000]);

/// Zeroed, page-aligned host memory of at least `len` bytes.
fn guest_memory(len: usize) -> Vec<Page> {
    vec![Page([0; 0x1_0000]); len.div_ceil(size_of::<Page>())]
}

/// Run `cmd` (argv) with environment `env` in a fresh VM whose file system
/// is `image` (worldline-image format), sending its output to `console`.
/// Kernel messages go to stderr.
pub fn run(
    image: &[u8],
    cmd: &[&str],
    env: &[&str],
    console: &mut dyn Write,
) -> Result<Exit, Box<dyn Error>> {
    // Guest memory: declared first so that it outlives the VM.
    let mut ram = guest_memory(RAM_SIZE as usize);
    let ram_ptr = ram.as_mut_ptr() as *mut u8;
    let ram = unsafe { slice::from_raw_parts_mut(ram_ptr, RAM_SIZE as usize) };
    let mut image_mem = guest_memory(image.len());
    let image_ptr = image_mem.as_mut_ptr() as *mut u8;
    unsafe { slice::from_raw_parts_mut(image_ptr, image.len()) }.copy_from_slice(image);

    ram[KERNEL_ADDR as usize..][..KERNEL.len()].copy_from_slice(KERNEL);
    let mut boot = (image.len() as u64).to_le_bytes().to_vec();
    boot.extend((cmd.len() as u32).to_le_bytes());
    boot.extend((env.len() as u32).to_le_bytes());
    for s in cmd.iter().chain(env) {
        boot.extend(s.as_bytes());
        boot.push(0);
    }
    ram[BOOT as usize..][..boot.len()].copy_from_slice(&boot);

    let kvm = Kvm::new()?;
    let vm = kvm.create_vm()?;
    let regions = [
        (0, RAM_SIZE, ram_ptr, 0),
        (
            IMAGE,
            size_of_val(&image_mem[..]) as u64,
            image_ptr,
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

    let mut vcpu = arch::create_vcpu(&kvm, &vm, ram, KERNEL_ADDR)?;
    loop {
        match vcpu.run()? {
            VcpuExit::MmioWrite(CONSOLE, data) => console.write_all(data)?,
            VcpuExit::MmioWrite(LOG, data) => eprint!("{}", String::from_utf8_lossy(data)),
            VcpuExit::MmioWrite(EXIT, data) => return Ok(Exit::Code(data[0])),
            VcpuExit::MmioWrite(PANIC, _) => return Ok(Exit::KernelPanic),
            exit => return Err(format!("unexpected VM exit: {exit:?}").into()),
        }
    }
}
