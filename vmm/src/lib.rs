//! Minimal arm64 KVM VMM. Copies our tiny guest kernel and one program file
//! into guest RAM and starts the kernel, which does everything else.
//!
//! Guest physical memory map (our own; the guest MMU stays off):
//!   0x0000_0000  RAM, 16 MiB
//!     0x0010_0000  kernel, a flat binary (must match .cargo/config.toml)
//!     0x0080_0000  program file, as-is; the kernel loads it from here
//!   0x1000_0000  CONSOLE: bytes written here (1-8 per write) are output
//!   0x1000_0008  EXIT: the program exited; the byte written is its exit code
//!   0x1000_0010  PANIC: the kernel panicked (after printing why)

use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit};
use std::error::Error;
use std::io::Write;
use std::mem::offset_of;
use std::slice;

const RAM_SIZE: usize = 16 << 20;
const KERNEL_ADDR: usize = 0x10_0000;
const PROGRAM_ADDR: usize = 0x80_0000;
const CONSOLE: u64 = 0x1000_0000;
const EXIT: u64 = 0x1000_0008;
const PANIC: u64 = 0x1000_0010;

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

/// Run `program` under `kernel` in a fresh VM, sending its output to `console`.
pub fn run(kernel: &[u8], program: &[u8], console: &mut dyn Write) -> Result<Exit, Box<dyn Error>> {
    // Guest RAM: zeroed host memory. Declared first so that it outlives the VM.
    let mut pages = vec![Page([0; 0x1_0000]); RAM_SIZE / size_of::<Page>()];
    let ram_ptr = pages.as_mut_ptr() as *mut u8;
    let ram = unsafe { slice::from_raw_parts_mut(ram_ptr, RAM_SIZE) };
    ram[KERNEL_ADDR..][..kernel.len()].copy_from_slice(kernel);
    ram[PROGRAM_ADDR..][..program.len()].copy_from_slice(program);

    // A VM whose guest physical address 0 is the start of our RAM.
    let kvm = Kvm::new()?;
    let vm = kvm.create_vm()?;
    unsafe {
        vm.set_user_memory_region(kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0,
            memory_size: RAM_SIZE as u64,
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
    vcpu.set_one_reg(pc, &(KERNEL_ADDR as u64).to_le_bytes())?;
    vcpu.set_one_reg(x_reg(0), &(PROGRAM_ADDR as u64).to_le_bytes())?;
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
