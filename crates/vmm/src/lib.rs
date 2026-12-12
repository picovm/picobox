//! Minimal arm64 KVM VMM. Copies our guest kernel and one program file into
//! guest RAM and starts the kernel, which does everything else. The memory
//! map and devices are defined in `worldline-abi`.

use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit};
use std::error::Error;
use std::io::Write;
use std::mem::offset_of;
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

/// KVM needs guest RAM page-aligned; 64 KiB covers every arm64 page size.
#[derive(Clone)]
#[repr(C, align(65536))]
struct Page([u8; 0x1_0000]);

/// KVM_SET_ONE_REG id of a core register, given its offset in `kvm_regs`.
fn core_reg(offset: usize) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE as u64 | (offset / 4) as u64
}

fn x_reg(n: usize) -> u64 {
    core_reg(offset_of!(kvm_regs, regs.regs) + n * 8)
}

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

    // One vCPU, initialized as the host's CPU type.
    let mut vcpu = vm.create_vcpu(0)?;
    let mut init = kvm_vcpu_init::default();
    vm.get_preferred_target(&mut init)?;
    vcpu.vcpu_init(&init)?;

    // Start in the kernel at EL1, telling it where the program file is.
    let pc = core_reg(offset_of!(kvm_regs, regs.pc));
    vcpu.set_one_reg(pc, &KERNEL_ADDR.to_le_bytes())?;
    vcpu.set_one_reg(x_reg(0), &PROGRAM_ADDR.to_le_bytes())?;
    vcpu.set_one_reg(x_reg(1), &(program.len() as u64).to_le_bytes())?;

    loop {
        match vcpu.run()? {
            VcpuExit::MmioWrite(CONSOLE, data) => console.write_all(data)?,
            VcpuExit::MmioWrite(EXIT, data) => return Ok(Exit::Code(data[0])),
            VcpuExit::MmioWrite(PANIC, _) => return Ok(Exit::KernelPanic),
            exit => return Err(format!("unexpected VM exit: {exit:?}").into()),
        }
    }
}
