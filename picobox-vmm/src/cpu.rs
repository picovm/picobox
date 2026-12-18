//! The vCPU: its state saved and restored (a VM's lifecycle: save,
//! snapshot, resume), a new one set up in 64-bit mode, and the KVM VM
//! it runs in, its memory slots and MSR filter.

use super::*;

// ## Lifecycle: save, snapshot, resume

/// A stopped VM without a KVM VM: its memory and the vCPU's state, not its
/// host sockets (after `resume`, a call on a channel dialed before is
/// ECONNRESET). A process forks to `resume` one, so that it stays for the
/// next; the host saves one as a checkpoint.
pub struct VmState {
    pub memory: Memory,
    pub cpu: Cpu,
}

impl Vm {
    /// This stopped VM made ready for a fork: the state of its vCPU, read
    /// out of KVM in the process that made the VM. First the guest's free
    /// memory is dropped with MADV_DONTNEED (after the fork, a copy's write
    /// would copy it, and MADV_FREE skips a page another process maps). And
    /// the port write is finished: KVM leaves rip on the `out` until the next
    /// KVM_RUN, so the vCPU runs once with `immediate_exit`; else a copy
    /// would execute the `out` again.
    pub fn prepare_fork(&mut self) -> Result<Cpu, Box<dyn Error>> {
        self.memory.give_back(libc::MADV_DONTNEED);
        let vcpu = &mut self.vcpu;
        vcpu.set_kvm_immediate_exit(1);
        let ran = vcpu.run().map(|_| ()).map_err(|e| e.errno());
        vcpu.set_kvm_immediate_exit(0);
        assert_eq!(ran, Err(libc::EINTR), "the vCPU didn't stop");
        let entries = KERNEL_MSRS.map(|index| kvm_msr_entry { index, ..Default::default() });
        let mut msrs = Msrs::from_entries(&entries)?;
        all_msrs(vcpu.get_msrs(&mut msrs)?, &msrs)?;
        Ok(Cpu {
            regs: vcpu.get_regs()?,
            sregs: vcpu.get_sregs()?,
            xsave: vcpu.get_xsave()?,
            xcrs: vcpu.get_xcrs()?,
            msrs: msrs.as_slice().try_into().unwrap(),
        })
    }

    /// This VM with `cpu` (`prepare_fork`'s), its KVM VM let go, to `resume` in
    /// a forked process (KVM keeps a VM to the process that made it) or
    /// keep as a snapshot.
    pub fn into_state(self, cpu: Cpu) -> VmState {
        VmState { memory: self.memory, cpu }
    }
}

impl VmState {
    /// A VM again, in a KVM VM of its own.
    pub fn resume(self) -> Result<Vm, Box<dyn Error>> {
        let vm = kvm_vm(&self.memory)?;
        let vcpu = restore_cpu(&vm, &self.cpu)?;
        Ok(Vm { vcpu, memory: self.memory })
    }
}

/// A vCPU's state: all a copy needs, as the guest has no devices. msrs are
/// the ones `syscall` uses, which the other parts don't hold. Plain bytes
/// with no padding (the assert below), so a checkpoint holds it as is.
#[repr(C)]
pub struct Cpu {
    regs: kvm_regs,
    sregs: kvm_sregs,
    xsave: kvm_xsave,
    xcrs: kvm_xcrs,
    msrs: [kvm_msr_entry; KERNEL_MSRS.len()],
}
/// The MSRs `syscall` uses, which a copy of the vCPU must keep (EFER and
/// the FS and GS bases are in KVM's special registers): the VMM sets STAR
/// and SFMASK, the kernel LSTAR.
const MSR_STAR: u32 = 0xc000_0081;
const MSR_SFMASK: u32 = 0xc000_0084;
const KERNEL_MSRS: [u32; 3] = [MSR_STAR, MSR_LSTAR, MSR_SFMASK];
// Its fields' sizes add up to its own: no padding between or after them.
const REGISTERS: usize = size_of::<kvm_regs>() + size_of::<kvm_sregs>() + size_of::<kvm_xsave>();
const MSRS: usize = size_of::<kvm_msr_entry>() * KERNEL_MSRS.len();
const _: () = assert!(size_of::<Cpu>() == REGISTERS + size_of::<kvm_xcrs>() + MSRS);

impl Cpu {
    /// Its bytes as they are in memory.
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: self's bytes, borrowed as long as it is; no padding (the
        // assert above), so all are set.
        unsafe { slice::from_raw_parts((self as *const Cpu).cast(), size_of::<Cpu>()) }
    }

    /// The state `bytes` (`as_bytes`'s) hold.
    pub fn from_bytes(bytes: &[u8; size_of::<Cpu>()]) -> Cpu {
        // SAFETY: a Cpu's size, read unaligned; KVM's structs are integers
        // alone, so any bytes are one.
        unsafe { bytes.as_ptr().cast::<Cpu>().read_unaligned() }
    }
}

/// A new vCPU in `vm`, in `state`.
fn restore_cpu(vm: &VmFd, state: &Cpu) -> Result<VcpuFd, Box<dyn Error>> {
    let vcpu = new_vcpu(vm)?;
    vcpu.set_sregs(&state.sregs)?;
    vcpu.set_xcrs(&state.xcrs)?;
    // SAFETY: no state component is enabled dynamically (XCR0 is x87,
    // SSE, and AVX; AMX would be), so the classic 4 KiB area holds it all.
    unsafe { vcpu.set_xsave(&state.xsave)? };
    let msrs = Msrs::from_entries(&state.msrs)?;
    all_msrs(vcpu.set_msrs(&msrs)?, &msrs)?;
    vcpu.set_regs(&state.regs)?;
    Ok(vcpu)
}

// ## x86 and KVM
//
// The VMM sets the registers directly, so the vCPU starts in long mode at
// the kernel's first instruction, with no boot loader. Long mode needs
// paging: the boot page tables are in the kernel's file
// (`BOOT_PAGE_TABLES`), and the VMM points cr3 at them. The rest of the
// CPU's setup, its GDT, IDT, and TSS, is the kernel's (its `arch.rs`).

/// The guest's CPU: a fixed CPUID, the same on every host, so that a run
/// and its replay take the same code paths anywhere (glibc, OpenSSL,
/// numpy, and OpenBLAS choose by CPUID). A Haswell's user features, which
/// Intel since Haswell and AMD since Zen 3 have: x86-64-v3, AES, PCLMULQDQ,
/// ERMS, XSAVEOPT; on an older host a program would fault on an instruction
/// it was told exists. Not AVX-512 or ADX, which hosts vary in having; not
/// RDRAND, RDSEED, the hypervisor bit, or KVM's paravirtual leaves: inputs
/// the journal couldn't record.
const PINNED: &[kvm_cpuid_entry2] = &[
    // Leaf 0: the highest basic leaf, and the vendor string "GenuineIntel"
    // in ebx, edx, ecx. Past the highest, KVM answers with the highest's
    // bytes, so it is 0x13, absent from the table, which makes every leaf
    // past ours zero (the TSC's frequency, which programs then calibrate;
    // the hypervisor leaves). Not 0x14: glibc would ask for it every exec.
    leaf(0, 0, [0x13, 0x756e_6547, 0x6c65_746e, 0x4965_6e69]),
    // Leaf 1: eax the version (family 6, model 0x3f, stepping 2), ebx
    // bits 8-15 clflush's line in 8-byte units. ecx: SSE3,
    // PCLMULQDQ, SSSE3, FMA, CMPXCHG16B, SSE4.1, SSE4.2, MOVBE, POPCNT, AES,
    // XSAVE, AVX, F16C (KVM adds OSXSAVE once CR4 has it: `create_vcpu`). edx: FPU,
    // DE, PSE, TSC, MSR, PAE, CX8, SEP, PGE, CMOV, PAT, PSE36, CLFSH, MMX,
    // FXSR, SSE, SSE2.
    leaf(1, 0, [0x0003_06f2, 0x0800, 0x36d8_3203, 0x078b_a97d]),
    // Leaf 2, the old cache descriptors: L1 data 0x2c, L1 instruction
    // 0x30, L2 0x21, and in ebx L3 0xec (24 MiB, 24 ways: no descriptor has
    // a Haswell's 25 MiB, 20 ways), the same caches as leaf 4's. glibc finds
    // them all here; 0xff ("read leaf 4") would make it walk leaf 4 for
    // each, many CPUID exits an exec.
    leaf(2, 0, [0x2130_2c01, 0xec, 0, 0]),
    // Leaf 4, one subleaf per cache: eax its type and level, ebx (ways - 1)
    // << 22 | (line size - 1), ecx sets - 1; size = ways x sets x line.
    // Unshared: one core sees all of each. L1 data and instruction 32 KiB,
    // 8 ways; L2 256 KiB, 8 ways; L3 24 MiB, 24 ways; 64-byte lines. oneDNN's
    // xbyak and the like read them, so they must be fixed too.
    leaf(4, 0, [0x121, 0x01c0_003f, 0x3f, 0]),
    leaf(4, 1, [0x122, 0x01c0_003f, 0x3f, 0]),
    leaf(4, 2, [0x143, 0x01c0_003f, 0x1ff, 0]),
    leaf(4, 3, [0x163, 0x05c0_003f, 0x3fff, 0]),
    // Leaf 7: the newer feature bits. ebx: BMI1, AVX2, BMI2, ERMS (fast
    // `rep movsb`, which glibc's memcpy then uses).
    leaf(7, 0, [0, 0x328, 0, 0]),
    // Leaf 0xd: the register sets `xsave` can save (XCR0) and the area's
    // size; subleaf 1 its variants; subleaf 2 where AVX's upper halves go
    // (256 bytes at offset 576).
    leaf(XSAVE, 0, [XCR0 as u32, XSAVE_SIZE as u32, XSAVE_SIZE as u32, 0]),
    leaf(XSAVE, 1, [XSAVEOPT, 0, 0, 0]),
    leaf(XSAVE, 2, [0x100, 0x240, 0, 0]),
    // Leaves from 0x8000_0000 are the extended ones; the first gives the
    // highest of them.
    leaf(EXT, 0, [EXT_ADDRESS_SIZES, 0, 0, 0]),
    // ecx: LAHF in 64-bit mode, LZCNT. edx: syscall, NX (no-execute pages),
    // 1 GiB pages (the boot page tables'), rdtscp, long mode.
    leaf(EXT_FEATURES, 0, [0, 0, 0x21, 0x2c10_0800]),
    // L2 again, in the extended leaf: OpenBLAS reads it there, and warns
    // without.
    leaf(EXT + 6, 0, [0, 0, 0x0100_6040, 0]),
    // 48 bits virtual; physical, enough for RAM and the image, and as many
    // as the x86-64-v3 CPU with the fewest has.
    leaf(EXT_ADDRESS_SIZES, 0, [48 << 8 | PHYSICAL_BITS, 0, 0, 0]),
];
const XSAVE: u32 = 0xd;
/// xsaveopt, in leaf 0xd's subleaf 1.
const XSAVEOPT: u32 = 1 << 0;
const EXT: u32 = 0x8000_0000;
const EXT_FEATURES: u32 = EXT + 1;
const EXT_ADDRESS_SIZES: u32 = EXT + 8;
const PHYSICAL_BITS: u32 = 39;
const _: () = assert!(MEMORY_MAX <= 1 << PHYSICAL_BITS);

/// One answer: leaf `function`, subleaf `index`. KVM ignores the subleaf
/// unless told the leaf has them (`SIGNIFCANT_INDEX`, KVM's spelling).
const fn leaf(function: u32, index: u32, [eax, ebx, ecx, edx]: [u32; 4]) -> kvm_cpuid_entry2 {
    let flags = match function {
        4 | 7 | XSAVE => KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
        _ => 0,
    };
    kvm_cpuid_entry2 { function, index, flags, eax, ebx, ecx, edx, padding: [0; 3] }
}

/// One vCPU, in 64-bit mode at the kernel's start, on the boot page tables.
pub(crate) fn create_vcpu(vm: &VmFd) -> Result<VcpuFd, Box<dyn Error>> {
    let vcpu = new_vcpu(vm)?;
    let mut sregs = vcpu.get_sregs()?;
    const CR0_PE: u64 = 1 << 0;
    const CR0_NE: u64 = 1 << 5;
    const CR0_WP: u64 = 1 << 16;
    const CR0_PG: u64 = 1 << 31;
    const CR4_TSD: u64 = 1 << 2;
    const CR4_PAE: u64 = 1 << 5;
    const CR4_PGE: u64 = 1 << 7;
    const CR4_OSFXSR: u64 = 1 << 9;
    const CR4_OSXMMEXCPT: u64 = 1 << 10;
    const CR4_OSXSAVE: u64 = 1 << 18;
    const EFER_SCE: u64 = 1 << 0;
    const EFER_LME: u64 = 1 << 8;
    const EFER_LMA: u64 = 1 << 10;
    const RFLAGS_TF: u64 = 1 << 8;
    const RFLAGS_IOPL: u64 = 3 << 12;
    const RFLAGS_NT: u64 = 1 << 14;
    const RFLAGS_AC: u64 = 1 << 18;
    // KVM sets a segment register's hidden descriptor directly, so these
    // needn't be in a GDT until the kernel loads its own at the same
    // selectors. A program still starts with null data segments, as `iret`
    // into it nulls those more privileged than it.
    let code = kvm_segment {
        limit: 0xffff_ffff,
        selector: KERNEL_CS as u16,
        // Code, readable, accessed (so the CPU needn't write the descriptor).
        type_: 0xb,
        present: 1,
        s: 1,
        l: 1,
        g: 1,
        ..Default::default()
    };
    // Data, writable, accessed.
    let data = kvm_segment { selector: KERNEL_DS as u16, type_: 0x3, db: 1, l: 0, ..code };
    sregs.cs = code;
    // ss too: long mode still needs a valid data segment there.
    (sregs.ds, sregs.es, sregs.fs, sregs.gs, sregs.ss) = (data, data, data, data, data);
    // NE because VMX requires it; WP so that a syscall writing a program's
    // memory in place faults on a page shared (after fork, or a file's)
    // and copies it, as the program's own write does (fork.rs tests it).
    sregs.cr0 = CR0_PE | CR0_NE | CR0_WP | CR0_PG;
    sregs.cr3 = BOOT_PAGE_TABLES.0;
    // PGE keeps the kernel's GLOBAL mappings in the TLB across process
    // switches. OSFXSR and OSXMMEXCPT enable SSE and its float exceptions;
    // OSXSAVE enables `xsave` and `xgetbv`, and with XCR0, AVX. TSD makes
    // rdtsc in user mode fault, so the kernel answers it from virtual time.
    sregs.cr4 = CR4_PAE | CR4_PGE | CR4_OSFXSR | CR4_OSXMMEXCPT | CR4_OSXSAVE | CR4_TSD;
    // The vCPU starts with paging on, so LMA, which the CPU would set as
    // paging goes on, is set here. SCE turns `syscall` on.
    sregs.efer = EFER_SCE | EFER_LME | EFER_LMA;
    vcpu.set_sregs(&sregs)?;
    // XCR0: which register sets `xsave` saves and programs may use.
    let mut xcrs = kvm_xcrs { nr_xcrs: 1, ..Default::default() };
    xcrs.xcrs[0].value = XCR0;
    vcpu.set_xcrs(&xcrs)?;
    // `syscall`: STAR's bits 32-47 the kernel's cs (ss is it + 8), bits
    // 48-63 the base of the user selectors sysret sets; SFMASK the rflags
    // bits it clears on entry, as in Linux (TF so the kernel doesn't trap
    // after each instruction, DF as compiled code assumes it clear). The
    // kernel sets LSTAR, where it enters.
    let star = USER32_CS << 48 | KERNEL_CS << 32;
    let mask = RFLAGS_TF | RFLAGS_IF | RFLAGS_DF | RFLAGS_IOPL | RFLAGS_NT | RFLAGS_AC;
    let entry = |index, data| kvm_msr_entry { index, data, ..Default::default() };
    let msrs = Msrs::from_entries(&[entry(MSR_STAR, star), entry(MSR_SFMASK, mask)])?;
    all_msrs(vcpu.set_msrs(&msrs)?, &msrs)?;

    // The kernel's _start (its arch.rs), which the build puts first.
    let rip = KERNEL_VIRT + KERNEL_SLOT.0;
    vcpu.set_regs(&kvm_regs { rip, rflags: RFLAGS_RESERVED, ..Default::default() })?;
    Ok(vcpu)
}

/// The guest's MSRs, `GUEST_MSRS` and no other: an access to another ends
/// the VM, so a copy's saved state (`Cpu`) is all the guest could have set.
fn msr_filter(vm: &VmFd) -> Result<(), Box<dyn Error>> {
    const BASE: u32 = MSR_LSTAR; // the lowest; the bases the highest
    const COUNT: u32 = MSR_GS_BASE - BASE + 1;
    let mut bitmap = [0u8; COUNT.div_ceil(8) as usize];
    for msr in GUEST_MSRS {
        bitmap[(msr - BASE) as usize / 8] |= 1 << ((msr - BASE) % 8);
    }
    let flags = MsrFilterRangeFlags::READ | MsrFilterRangeFlags::WRITE;
    let guest = MsrFilterRange { flags, base: BASE, msr_count: COUNT, bitmap: &bitmap };
    let exit = kvm_enable_cap {
        cap: KVM_CAP_X86_USER_SPACE_MSR,
        args: [KVM_MSR_EXIT_REASON_FILTER as u64, 0, 0, 0],
        ..Default::default()
    };
    vm.enable_cap(&exit)?;
    Ok(vm.set_msr_filter(MsrFilterDefaultAction::DENY, &[guest])?)
}

/// KVM_GET/SET_MSRS's count of MSRs done, which stops at the first one KVM
/// refuses: an error short of all those `asked`.
fn all_msrs(done: usize, asked: &Msrs) -> Result<(), Box<dyn Error>> {
    let asked = asked.as_slice().len();
    if done != asked {
        return Err(format!("KVM did {done} of {asked} MSRs").into());
    }
    Ok(())
}

fn new_vcpu(vm: &VmFd) -> Result<VcpuFd, Box<dyn Error>> {
    let vcpu = vm.create_vcpu(0)?;
    vcpu.set_cpuid2(&CpuId::from_entries(PINNED)?)?;
    Ok(vcpu)
}

/// A KVM VM with `memory`: the kernel's part and RAM one slot, and the
/// image another, read-only, so that a guest write to it is an exit where
/// the host would make a private copy (`docs/vmm.md` on a slot's cost).
pub(crate) fn kvm_vm(memory: &Memory) -> Result<VmFd, Box<dyn Error>> {
    let kvm = Kvm::new().map_err(|e| format!("/dev/kvm: {e}"))?;
    // Interrupted by any signal to this thread.
    let vm = loop {
        match kvm.create_vm() {
            Err(e) if e.errno() == libc::EINTR => {}
            made => break made?,
        }
    };
    // Before the slots: setting the filter waits out an SRCU grace period,
    // which is expedited only on a VM with no slots yet.
    msr_filter(&vm)?;
    let image = &memory.image;
    for (slot, base, map, flags) in [(0, 0, &memory.map, 0), (1, META, image, KVM_MEM_READONLY)] {
        let region = kvm_userspace_memory_region {
            slot,
            flags,
            guest_phys_addr: base,
            memory_size: map.len as u64,
            userspace_addr: map.ptr as u64,
        };
        // SAFETY: `memory` outlives the VM: both are `Vm`'s, and its vCPU's
        // fd (the VM's last) is dropped first; a teardown child forgets both.
        unsafe { vm.set_user_memory_region(region) }?;
    }
    Ok(vm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::thread::JoinHandleExt;

    /// A VM over 2 MiB of RAM and no kernel or image: its vCPU `create_vcpu`'s,
    /// at the kernel's start, never run.
    fn bare_vm() -> Vm {
        let memory = Memory::without_image(HUGE_PAGE_SIZE).unwrap();
        let vcpu = create_vcpu(&kvm_vm(&memory).unwrap()).unwrap();
        Vm { vcpu, memory }
    }

    /// An MSR KVM doesn't take fails the restore: KVM_SET_MSRS sets those
    /// before it and says how many.
    #[test]
    fn a_restore_of_an_msr_kvm_refuses_is_an_error() {
        let mut vm = bare_vm();
        let mut cpu = vm.prepare_fork().unwrap();
        cpu.msrs[KERNEL_MSRS.len() - 1].index = 0x1234_5678; // no MSR
        let error = vm.into_state(cpu).resume().err().unwrap().to_string();
        assert!(error.contains(&format!("of {} MSRs", KERNEL_MSRS.len())), "{error}");
    }

    /// A signal to the host as it makes a VM (SIGWINCH, its handler a
    /// no-op: a terminal resized) doesn't fail it.
    #[test]
    fn a_signal_as_a_vm_is_made_fails_nothing() {
        extern "C" fn nothing(_: i32) {}
        // SAFETY: a sigaction is integers alone, and its handler does nothing.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = nothing as extern "C" fn(i32) as usize;
            assert_eq!(libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut()), 0);
        }
        let maker = std::thread::spawn(|| {
            let memory = Memory::without_image(HUGE_PAGE_SIZE).unwrap();
            for _ in 0..80 {
                create_vcpu(&kvm_vm(&memory).unwrap()).unwrap();
            }
        });
        // Each pause longer, so a slow host's calls get through at last.
        for pause in (20..).step_by(2) {
            if maker.is_finished() {
                break;
            }
            // SAFETY: a thread not yet joined.
            unsafe { libc::pthread_kill(maker.as_pthread_t(), libc::SIGWINCH) };
            std::thread::sleep(std::time::Duration::from_micros(pause));
        }
        maker.join().unwrap();
    }
}
