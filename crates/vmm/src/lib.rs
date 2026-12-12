//! Minimal KVM VMM (x86-64; arm64 as a second backend). Copies our guest
//! kernel and one program file into guest RAM and starts the kernel, which
//! does everything else. The memory map and devices are defined in
//! `worldline-abi`; arch/ sets up the vCPU.

use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit};
use std::error::Error;
use std::io::Write;
use std::slice;
use worldline_abi::{CONSOLE, EXIT, KERNEL_ADDR, PANIC, PROGRAM_ADDR, RAM_SIZE};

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

#[cfg_attr(target_arch = "x86_64", path = "arch/x86_64.rs")]
#[cfg_attr(target_arch = "aarch64", path = "arch/aarch64.rs")]
mod arch;

/// KVM needs guest RAM page-aligned; 64 KiB covers every page size.
#[derive(Clone)]
#[repr(C, align(65536))]
struct Page([u8; 0x1_0000]);

/// Run `program` in a fresh VM, sending its output to `console`.
pub fn run(program: &[u8], console: &mut dyn Write) -> Result<Exit, Box<dyn Error>> {
    // Guest RAM: zeroed host memory. Declared first so that it outlives the VM.
    let ram_size = RAM_SIZE as usize;
    let mut pages = vec![Page([0; 0x1_0000]); ram_size / size_of::<Page>()];
    let ram_ptr = pages.as_mut_ptr() as *mut u8;
    let ram = unsafe { slice::from_raw_parts_mut(ram_ptr, ram_size) };
    ram[KERNEL_ADDR as usize..][..KERNEL.len()].copy_from_slice(KERNEL);
    ram[PROGRAM_ADDR as usize..][..program.len()].copy_from_slice(program);

    // A VM whose guest physical address 0 is the start of our RAM.
    let kvm = Kvm::new()?;
    let vm = kvm.create_vm()?;
    unsafe {
        vm.set_user_memory_region(kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0,
            memory_size: RAM_SIZE,
            userspace_addr: ram_ptr as u64,
        })?;
    }

    // Start the kernel, telling it where the program file is.
    let args = [PROGRAM_ADDR, program.len() as u64];
    let mut vcpu = arch::create_vcpu(&kvm, &vm, ram, KERNEL_ADDR, args)?;

    loop {
        match vcpu.run()? {
            VcpuExit::MmioWrite(CONSOLE, data) => console.write_all(data)?,
            VcpuExit::MmioWrite(EXIT, data) => return Ok(Exit::Code(data[0])),
            VcpuExit::MmioWrite(PANIC, _) => return Ok(Exit::KernelPanic),
            exit => return Err(format!("unexpected VM exit: {exit:?}").into()),
        }
    }
}
