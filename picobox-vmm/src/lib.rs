//! Minimal KVM VMM (x86-64). Maps guest RAM, the kernel (copy-on-write
//! from its file) and the file system image (private, read-only) into
//! the guest, writes the boot block (what to run) into guest RAM, and
//! starts the kernel, which does everything else. The memory map and the calls are `picobox-abi`'s.
//!
//! This file, in order:
//! - Policy: what the guest may do, checked, and nothing else.
//! - The responder and the run loop: `Responder`, `Vm`, and each call answered.
//!
//! `cpu.rs`: the lifecycle (save, snapshot, resume), and x86 and KVM (the
//! CPUID, a new vCPU in 64-bit mode, the KVM VM and its MSR filter).
//! `memory.rs`: guest RAM and the image, mapped. Both take this file's
//! imports (`use super::*`).

// Each unsafe block with a `// SAFETY:` comment saying why it holds
// (docs/vmm.md, "unsafe").
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

mod cpu;
pub mod live;
mod memory;

pub use {cpu::*, memory::*};

use kvm_bindings::*;
use kvm_ioctls::*;
use picobox_abi::*;
use std::{error::Error, io, mem, ops::Range, os::fd::RawFd, ptr, slice};

// ## Policy
//
// Only abi's `Hypercall::decode` makes a `Hypercall`; this section checks
// what needs the VM's facts and never acts: the port write's length, a
// halt's rax, and the pages the guest says are free. The MSRs the guest may
// touch are abi's `GUEST_MSRS` (`msr_filter`). Guest addresses go to the
// host's sockets unchecked (docs/design.md, "Limits", says why). A security
// review reads abi's `decode` and this section.

/// The request's length from the port write: 4 bytes, a head and at most
/// the request area. Any other write (a taken-over kernel's) is refused.
fn request_len(port: &[u8]) -> Result<usize, String> {
    let written = port.try_into().map(|bytes| u32::from_le_bytes(bytes) as usize);
    let len = written.ok().filter(|len| (REQUEST_HEAD..=REQUEST_HEAD + MAX_SEND).contains(len));
    len.ok_or_else(|| format!("a hypercall write the kernel never makes: {port:?}"))
}

/// How the guest's halt ends the run, by `rax`: a program's exit code (a
/// byte), or abi's `KERNEL_PANIC`; anything else (a taken-over kernel's)
/// is refused.
fn end(rax: u64) -> Exit {
    match u8::try_from(rax) {
        Ok(code) => Exit::Code(code),
        Err(_) if rax == KERNEL_PANIC => Exit::KernelPanic,
        Err(_) => Exit::Violation(format!("a halt the kernel never makes: rax {rax}")),
    }
}

/// The byte ranges, from RAM's start, of adjacent 2 MiB pages whose
/// counts of frames allocated (the guest's words) are 0: whole pages of
/// RAM, whatever the counts. RAM never touched counts 0, so most of a large
/// VM is one run.
fn free_ranges(allocated: &[u16]) -> Vec<std::ops::Range<usize>> {
    let huge = HUGE_PAGE_SIZE as usize;
    let mut ranges = Vec::new();
    let mut page = 0;
    for run in allocated.chunk_by(|a, b| (*a == 0) == (*b == 0)) {
        if run[0] == 0 {
            ranges.push(page * huge..(page + run.len()) * huge);
        }
        page += run.len();
    }
    ranges
}

// ## The responder and the run loop

/// What answers the guest's calls while it runs: all of the boundary
/// after boot. A journal records a run by wrapping one; a replay responds
/// in its place.
pub trait Responder {
    /// What the guest sends out on `channel`, one from boot: the program's
    /// output (STDOUT, fd 1), its errors (STDERR, fd 2), kernel messages
    /// (CONSOLE), or init's messages (CONTROL).
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()>;
    /// A call whose response comes from outside the VM. The response's
    /// data goes in `data`; returns its head, the data's length, and
    /// whether the VM stops after it. The VMM writes it as it is: the host
    /// and its journals are trusted. `give_back` returns the guest's free
    /// memory to the host; a live wait calls it once the guest has been
    /// idle a while.
    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        give_back: &mut dyn FnMut(),
    ) -> io::Result<(Response, usize, Then)>;
}

/// Whether the VM goes on or stops after a response (for a branch or a
/// snapshot). A VM stops only after a response, so no call is ever in
/// flight in a stopped one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    Run,
    Stop,
}

/// How a run stopped: the guest ended, or the host stopped it after a
/// response (`run` goes on from there).
#[derive(Debug, PartialEq, Eq)]
pub enum Ran {
    Exited(Exit),
    Stopped,
    /// A debug exception once the host armed a probe: a breakpoint at `pc`
    /// (its bit in `dr6`) or the program's own trap flag. `run` goes on
    /// from there, past a breakpoint only once the host set RF.
    Debug {
        pc: u64,
        dr6: u64,
    },
    /// A signal interrupted the guest (a terminal's Ctrl-Z and `fg`, SIGSTOP
    /// and SIGCONT); `run` goes on from there.
    Signal,
}

/// How the guest ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// The program exited with this code.
    Code(u8),
    KernelPanic,
    /// The guest broke the contract (a request the kernel never makes, a
    /// write to the image, an MSR not its own, a triple fault): why.
    Violation(String),
}

/// A VM: its memory and one vCPU. With no devices or interrupts, these are
/// all of its state.
pub struct Vm {
    // Dropped in this order: the vCPU before the memory it maps. The vCPU's
    // fd holds the KVM VM (its slots and MSR filter), whose fd is closed.
    /// The vCPU, whose registers the host's trace reads and arms.
    pub vcpu: VcpuFd,
    /// The memory the guest writes: the kernel's part and RAM.
    pub memory: Memory,
}

impl Vm {
    /// A fresh VM about to start `image`'s kernel on its file system (which
    /// the VMM doesn't read), handing it `boot`, the boot block as abi
    /// encodes it. The host checks both fit.
    pub fn new(image: &Image, boot: &[u8]) -> Result<Self, Box<dyn Error>> {
        let ram = read_boot(boot).0.ram;
        let mut memory = Memory::new(ram, image)?;
        let mem = memory.guest_bytes_mut();
        mem[HYPERCALL_AREA.0 as usize..][..boot.len()].copy_from_slice(boot);

        let vm = kvm_vm(&memory)?;
        let vcpu = create_vcpu(&vm)?;
        Ok(Vm { vcpu, memory })
    }

    /// Where the image's mapping is in this process, for the tests.
    pub fn image_place(&self) -> std::ops::Range<*const u8> {
        let image = &self.memory.image;
        image.ptr.cast_const()..image.ptr.wrapping_add(image.len).cast_const()
    }

    /// Run until the guest ends, `responder` stops the VM, a probe is hit,
    /// or a signal comes.
    pub fn run(&mut self, responder: &mut dyn Responder) -> Result<Ran, Box<dyn Error>> {
        loop {
            let exit = match self.vcpu.run() {
                Err(e) if e.errno() == libc::EINTR => return Ok(Ran::Signal),
                // The guest touched the image's unmapped room (`map_image`),
                // or the host can't back guest memory: either ends the VM.
                Err(e) if e.errno() == libc::EFAULT => {
                    let why = "KVM_RUN's EFAULT: a guest access to the image's unmapped room, or the host unable to back guest memory";
                    return Ok(Ran::Exited(Exit::Violation(why.into())));
                }
                exit => exit?,
            };
            match exit {
                VcpuExit::IoOut(HYPERCALL_PORT, port) => {
                    if let Some(exit) = hypercall(&mut self.memory, responder, port)? {
                        return Ok(exit);
                    }
                }
                VcpuExit::Hlt => return Ok(Ran::Exited(end(self.vcpu.get_regs()?.rax))),
                VcpuExit::Debug(debug) => return Ok(Ran::Debug { pc: debug.pc, dr6: debug.dr6 }),
                exit => {
                    let why = format!("an exit no guest of ours makes: {exit:?}");
                    return Ok(Ran::Exited(Exit::Violation(why)));
                }
            }
        }
    }
}

/// The guest's hypercall, `port` its port write: responded to (None), or
/// the VM's end. A function of the memory alone, so fuzz/ drives it with
/// no KVM.
pub fn hypercall(
    memory: &mut Memory,
    responder: &mut dyn Responder,
    port: &[u8],
) -> Result<Option<Ran>, Box<dyn Error>> {
    // SAFETY: the call area is within `memory`'s kernel part (`Memory::from_map`),
    // mapped read-write, and CallArea is bytes alone; the guest is stopped,
    // and no reference of ours to RAM lives across this call.
    let shared = unsafe { &mut *memory.map.ptr.add(HYPERCALL_AREA.0 as usize).cast::<CallArea>() };
    let request = request_len(port).map(|len| &shared.request[..len]);
    let call = match request.and_then(Hypercall::decode) {
        Ok(call) => call,
        Err(why) => return Ok(Some(Ran::Exited(Exit::Violation(why)))),
    };
    // Output on a channel from boot: all taken, nothing from outside.
    let (response, then) = match call {
        Hypercall::Send { channel, bytes, .. } if !channel.is_dialed() => {
            responder.output(channel, bytes)?;
            (Response::to(&call, bytes.len() as i64, 0), Then::Run)
        }
        _ => {
            let data = &mut shared.response[RESPONSE_HEAD..];
            let (response, _, then) = responder.respond(call, data, &mut || {
                memory.give_back(libc::MADV_FREE);
                memory.give_back_top();
            })?;
            (response, then)
        }
    };
    response.write(&mut shared.response);
    Ok((then == Then::Stop).then_some(Ran::Stopped))
}
#[cfg(test)]
mod tests {
    use super::*;

    /// The port write is 4 bytes, a length from REQUEST_HEAD to REQUEST_HEAD
    /// plus MAX_SEND; anything else is refused.
    #[test]
    fn a_request_len_within_its_bounds() {
        let len = |len: usize| request_len(&(len as u32).to_le_bytes());
        let most = REQUEST_HEAD + MAX_SEND;
        assert_eq!((len(REQUEST_HEAD), len(most)), (Ok(REQUEST_HEAD), Ok(most)));
        assert!(len(REQUEST_HEAD - 1).is_err() && len(most + 1).is_err());
        let head = (REQUEST_HEAD as u32).to_le_bytes();
        let (short, long) = (&head[..3], [head, [0; 4]].concat());
        assert!(request_len(short).is_err() && request_len(&long).is_err());
    }

    /// For every way 13 pages can be free or not (taken counts 1, 511, 512
    /// and u16::MAX in turn), the ranges are exactly the free pages, as
    /// whole 2 MiB pages within RAM, no two adjacent.
    #[test]
    fn free_ranges_are_whole_pages_of_ram() {
        const PAGES: usize = 13;
        let huge = HUGE_PAGE_SIZE as usize;
        let others = [1, 511, 512, u16::MAX];
        for free in 0..1u32 << PAGES {
            let is_free = |page: usize| free & (1 << page) != 0;
            let count = |page: usize| if is_free(page) { 0 } else { others[page % 4] };
            let counts: Vec<u16> = (0..PAGES).map(count).collect();
            let ranges = free_ranges(&counts);
            for range in &ranges {
                let whole = range.start.is_multiple_of(huge) && range.end.is_multiple_of(huge);
                assert!(whole && range.start < range.end && range.end <= PAGES * huge);
            }
            let given: Vec<usize> =
                ranges.iter().flat_map(|range| range.start / huge..range.end / huge).collect();
            let expected: Vec<usize> = (0..PAGES).filter(|&page| is_free(page)).collect();
            assert_eq!(given, expected, "{free:#b}");
            assert!(ranges.windows(2).all(|pair| pair[0].end < pair[1].start), "{free:#b}");
        }
    }

    /// The ranges of the counts a VM has: all free; all taken; a page
    /// taken alone, at either end, and two side by side; and the most
    /// RAM's, its middle never touched, as one range.
    #[test]
    fn free_ranges_of_runs() {
        let huge = HUGE_PAGE_SIZE as usize;
        let of = |pages: usize, taken: &[usize]| {
            let mut counts = vec![0; pages];
            for &page in taken {
                counts[page] = 1;
            }
            let ranges = free_ranges(&counts);
            ranges.iter().map(|range| (range.start / huge, range.end / huge)).collect::<Vec<_>>()
        };
        assert_eq!(of(7, &[]), [(0, 7)]);
        assert_eq!(of(9, &[4]), [(0, 4), (5, 9)]);
        assert_eq!(of(9, &[0, 8]), [(1, 8)]);
        let most = (RAM_MAX / HUGE_PAGE_SIZE) as usize;
        assert_eq!(of(most, &[0, 3, 4, most - 1]), [(1, 3), (5, most - 1)]);
        assert_eq!(of(3, &[0, 1, 2]), []);
    }
}
