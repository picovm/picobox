//! A line per syscall, traced from outside the guest (`pbox run --trace`,
//! `pbox replay --trace`): the VMM stops the guest where the kernel
//! dispatches a syscall (`handle_syscall`, its frame of registers in rdi)
//! and where it returns (the address on the stack at entry), and reads
//! what the line says from guest memory. The kernel runs unmodified and
//! no instruction is added: a traced run is the run, its journal the same.
//! The addresses are the kernel's symbols, found when it is built
//! (build.rs). And where a failed run's guest was (`report`).
//! docs/debugging.md has them both.

use crate::Vm;
use crate::counts::{Count, Counts};
use crate::symbols::{self, Symbol};
use kvm_bindings::{KVM_GUESTDBG_ENABLE, KVM_GUESTDBG_USE_HW_BP, kvm_guest_debug};
use picobox_abi::*;
use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};

/// The word of guest `memory` (the `Vm`'s `guest_bytes`) at the kernel address
/// `addr` (KERNEL_VIRT maps physical 0: the kernel's image and stack), or
/// None where it isn't all in it: a taken-over kernel's registers can hold
/// any address.
fn kernel_word(memory: &[u8], addr: u64) -> Option<u64> {
    let offset = usize::try_from(addr.checked_sub(KERNEL_VIRT)?).ok()?;
    let word = memory.get(offset..)?.first_chunk()?;
    Some(u64::from_le_bytes(*word))
}

/// An address build.rs put in the environment, a decimal number.
const fn address(text: &str) -> u64 {
    match u64::from_str_radix(text, 10) {
        Ok(address) => address,
        Err(_) => panic!("not an address"),
    }
}

/// Where the kernel dispatches a syscall, `handle_syscall`.
pub const HANDLE_SYSCALL: u64 = address(env!("PICOBOX_HANDLE_SYSCALL"));
/// The kernel's `time::CLOCK`, whose first word is time since boot.
const MONOTONIC_NS: u64 = address(env!("PICOBOX_MONOTONIC_NS"));
/// The kernel's `TASKS`, whose first word is the running thread's slot.
const TASKS: u64 = address(env!("PICOBOX_TASKS"));
/// Where the kernel switches threads, `reschedule`.
const RESCHEDULE: u64 = address(env!("PICOBOX_RESCHEDULE"));
/// The words of the kernel's `Regs` (arch.rs), which handle_syscall gets,
/// by their places: those a line shows.
const RAX: u64 = 0;
const RDX: u64 = 3;
const RSI: u64 = 4;
const RDI: u64 = 5;
const RIP: u64 = 17;

/// x86-64's syscall names, a line each at its number (linux-raw-sys's
/// `__NR_*`), empty where a number has none.
const NAMES: &str = include_str!("syscall-names.txt");

/// A syscall's name, or its number where it has none.
pub fn name(nr: u64) -> String {
    let named = NAMES.lines().nth(nr as usize).filter(|name| !name.is_empty());
    named.map_or_else(|| nr.to_string(), str::to_string)
}

/// A trace under way (`picobox_host::run_with`'s): a line to `out` for each syscall:
/// the journal's index at its entry (the events before it: its
/// first response, if it has one, is the journal's at that index, and
/// `pbox replay --at` it stops just before it), virtual time (ns), the
/// thread (its slot in the kernel's table: its tid less one until a slot
/// is reused), the name, the first three arguments, the result (an errno
/// negative; "wait" if it must wait, as each retry is a line of its own),
/// and the guest's instructions from entry to there ("ins", perf's
/// `instructions:G`: the kernel's work for it, and in a switch the next
/// thread's too, up to `reschedule`).
///
/// A line is written where the syscall is over and its thread goes on
/// (`handle_syscall`'s return), or, if the kernel switches threads first,
/// where it does (`reschedule`, given the frame of the thread that leaves):
/// the result is in that frame either way. What the registers point at
/// outside the kernel's memory costs its line, nothing else.
pub struct Trace<'a> {
    pending: Option<Entry>,
    instructions: File,
    out: &'a mut dyn Write,
}

impl<'a> Trace<'a> {
    /// Trace `vm` from now on, to `out`: its probe armed.
    pub fn start(vm: &Vm, out: &'a mut dyn Write) -> io::Result<Self> {
        probe(vm, &[HANDLE_SYSCALL])?;
        let instructions = counter()?;
        Ok(Trace { pending: None, instructions, out })
    }

    /// `vm` stopped at the probe `at` (`debugged`'s), at the journal's
    /// `index`: a syscall's entry, its return, or a switch, where its
    /// line is written; its instruction runs on resuming (RF).
    pub fn hit(&mut self, vm: &Vm, at: u64, index: usize) -> Result<(), Box<dyn Error>> {
        let mut regs = vm.vcpu.get_regs()?;
        regs.rflags |= RFLAGS_RF;
        vm.vcpu.set_regs(&regs)?;
        let instructions = count(&self.instructions)?;
        if at == HANDLE_SYSCALL {
            self.pending = entry(vm, regs.rdi, index, instructions);
            let returns = if self.pending.is_some() { word(vm, regs.rsp) } else { None };
            match returns {
                Some(returns) => probe(vm, &[HANDLE_SYSCALL, returns, RESCHEDULE])?,
                None => probe(vm, &[HANDLE_SYSCALL])?,
            }
            return Ok(());
        }
        // The return, or a switch: the frame is rsp's once handle_syscall has
        // returned, and reschedule's argument at a switch.
        let frame = if at == RESCHEDULE { regs.rdi } else { regs.rsp };
        probe(vm, &[HANDLE_SYSCALL])?;
        let Some(entry) = self.pending.take() else { return Ok(()) };
        let spent = instructions - entry.instructions;
        if let Some(line) = line(vm, &entry, frame, spent) {
            writeln!(self.out, "{line}")?;
        }
        Ok(())
    }
}

/// A syscall in flight: the journal's index and the guest's
/// instructions at its entry, its thread, where its instruction was, and
/// what it asked.
struct Entry {
    index: usize,
    instructions: u64,
    thread: u64,
    rip: u64,
    nr: u64,
    args: [u64; 3],
}

/// What `counter` counted so far.
pub fn count(mut counter: &File) -> io::Result<u64> {
    let mut count = [0; 8];
    counter.read_exact(&mut count)?;
    Ok(u64::from_le_bytes(count))
}

/// The kernel's word at `at` in `vm`, if there is one (`kernel_word`): a
/// taken-over kernel could have the registers say anything.
fn word(vm: &Vm, at: u64) -> Option<u64> {
    kernel_word(vm.memory.guest_bytes(), at)
}

/// The word `i` of the `Regs` frame at `frame`.
fn reg(vm: &Vm, frame: u64, i: u64) -> Option<u64> {
    word(vm, frame.wrapping_add(8 * i))
}

/// The syscall the frame at `frame`, `handle_syscall`'s, asks for, at the
/// journal's `index` and the guest's `instructions`.
fn entry(vm: &Vm, frame: u64, index: usize, instructions: u64) -> Option<Entry> {
    let reg = |i| reg(vm, frame, i);
    let args = [reg(RDI)?, reg(RSI)?, reg(RDX)?];
    let (thread, rip, nr) = (word(vm, TASKS)?, reg(RIP)?, reg(RAX)?);
    Some(Entry { index, instructions, thread, rip, nr, args })
}

/// `entry`'s line, its result in the frame at `frame`, `spent` guest
/// instructions after its entry.
fn line(vm: &Vm, entry: &Entry, frame: u64, spent: u64) -> Option<String> {
    let Entry { index, thread, rip, nr, args: [a0, a1, a2], .. } = *entry;
    let result = reg(vm, frame, RAX)? as i64;
    let result = match result {
        // A syscall that waits is retried: its rip is put back to its syscall.
        _ if reg(vm, frame, RIP)? == rip.wrapping_sub(2) => "wait".to_string(),
        -4095..=-1 => result.to_string(),
        _ => format!("{result:#x}"),
    };
    let time = word(vm, MONOTONIC_NS)?;
    let name = name(nr);
    Some(format!("{index} {time} {thread} {name} {a0:#x} {a1:#x} {a2:#x} = {result} ins {spent}"))
}

/// The kernel's symbols, from those pbox embeds (`picobox_host::KERNEL_SYMTAB`),
/// in its half: not the linker's constants (absolute, at small values).
fn kernel_symbols() -> Vec<Symbol> {
    let symbols = symbols::symbols(crate::KERNEL_SYMTAB, crate::KERNEL_STRTAB);
    symbols.into_iter().filter(|s| s.addr >= KERNEL_VIRT).collect()
}

/// A counter of this thread's guest instructions (perf's `instructions:G`),
/// a read giving the count (tests bound a run's cost so).
pub fn counter() -> io::Result<File> {
    let count_alone = 0;
    open(PERF_COUNT_HW_INSTRUCTIONS, count_alone, None)
}

/// This thread's guest instructions and branches, one perf group whose
/// read gives both counts, how long the group was enabled and how long it
/// had the PMU's counters (`--stat`'s, read by `timed_count`).
pub struct TimedCounter {
    instructions: File,
    /// The group's member, open so that it counts; none where the host
    /// has no branch counter.
    branches: Option<File>,
}

/// A `TimedCounter`, counting from now.
pub fn timed_counter() -> io::Result<TimedCounter> {
    const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
    const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
    const PERF_FORMAT_GROUP: u64 = 1 << 3;
    let times = PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING;
    let format = PERF_FORMAT_GROUP | times;
    let instructions = open(PERF_COUNT_HW_INSTRUCTIONS, format, None)?;
    let branches = open(PERF_COUNT_HW_BRANCH_INSTRUCTIONS, format, Some(&instructions)).ok();
    Ok(TimedCounter { instructions, branches })
}

/// What a `timed_counter` counted. Each count is multiplexed if the group
/// was without the PMU's counters for a while, so its counts are short:
/// with more events on a CPU than it has counters (a host `perf stat`
/// beside pbox), the kernel takes turns among them. Not pinned: a pinned
/// one, once it lost its counters, would read nothing for the rest of the
/// run. Branches are unavailable where the host has no branch counter.
pub fn timed_count(counter: &TimedCounter) -> io::Result<Counts> {
    // The group's read, a word each: its members' number, the time it was
    // enabled, the time it ran, then each member's count.
    const WORD: usize = 8;
    let has_branches = counter.branches.is_some();
    let words = if has_branches { 5 } else { 4 };
    let mut read = [0; 5 * WORD];
    (&counter.instructions).read_exact(&mut read[..words * WORD])?;
    let word = |i: usize| u64::from_le_bytes(read[i * WORD..][..WORD].try_into().unwrap());
    let ran_throughout = word(1) == word(2);
    let count = |i| if ran_throughout { Count::Counted(word(i)) } else { Count::Multiplexed };
    let branches = if has_branches { count(4) } else { Count::Unavailable };
    Ok(Counts { instructions: count(3), branches })
}

const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
const PERF_COUNT_HW_BRANCH_INSTRUCTIONS: u64 = 4;

/// perf_event_open of this thread's guest `event` (a hardware one), a read
/// giving `read_format`'s fields; a member of `leader`'s group if given.
fn open(event: u64, read_format: u64, leader: Option<&File>) -> io::Result<File> {
    const ATTR_SIZE: u64 = 64; // the first version of perf_event_attr: its words below
    const EXCLUDE_HOST: u64 = 1 << 19;
    const PERF_FLAG_FD_CLOEXEC: u64 = 1 << 3;
    const PERF_TYPE_HARDWARE: u64 = 0;
    let attr: [u64; 8] = [
        PERF_TYPE_HARDWARE | ATTR_SIZE << 32,
        event,
        0, // sample_period: never overflowing
        0, // sample_type: nothing recorded
        read_format,
        EXCLUDE_HOST,
        0, // wakeup_events and bp_type: no signal
        0, // bp_addr: no breakpoint
    ];
    let (this_thread, any_cpu) = (0, -1);
    let group = leader.map_or(-1, AsRawFd::as_raw_fd);
    // SAFETY: the kernel reads `attr`'s 64 bytes, the size it names.
    let fd = unsafe {
        let flags = PERF_FLAG_FD_CLOEXEC;
        libc::syscall(libc::SYS_perf_event_open, &attr, this_thread, any_cpu, group, flags)
    } as i32;
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd, owned by nothing else.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Where the guest is, for a kernel's panic or a run's error: `vm`'s
/// registers, the kernel function its rip is in, and the word at its
/// stack's top and where that is (a return address, in a function that
/// has no frame of its own: compiler_builtins' memcpy), named by the
/// symbols pbox embeds ("?" outside them). No walk up the stack: the
/// release kernel has no frame pointers (they cost guest instructions up
/// to 1.48%: docs/debugging.md).
pub fn report(vm: &Vm) -> io::Result<String> {
    let regs = vm.vcpu.get_regs()?;
    let symbols = kernel_symbols();
    let name = |at| symbols::function(&symbols, at).unwrap_or("?");
    let mut report = format!("{regs:#x?}\nrip {:#x} is in {}\n", regs.rip, name(regs.rip));
    if let Some(top) = word(vm, regs.rsp) {
        report += &format!("the stack's top word {top:#x} is in {}\n", name(top));
    }
    Ok(report)
}

// ## The vCPU's probes, through the `Vm`'s `vcpu`: no guest call reaches them

/// Stop `Vm::run` (`Ran::Debug`) before the guest runs any instruction at
/// `addrs` (up to four: the CPU's breakpoint registers), with no change
/// to what the guest does: a probe's exit runs no guest instruction.
pub fn probe(vm: &Vm, addrs: &[u64]) -> io::Result<()> {
    let mut debug = kvm_guest_debug {
        control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP,
        ..Default::default()
    };
    for (i, addr) in addrs.iter().enumerate() {
        debug.arch.debugreg[i] = *addr;
        debug.arch.debugreg[7] |= 1 << (2 * i); // enabled, to run (RW and LEN 0)
    }
    Ok(vm.vcpu.set_guest_debug(&debug)?)
}

/// A debug exit (`Ran::Debug`) at `pc`: a probe's, its address returned
/// for the caller to handle (`Trace::hit`, which runs on past it); or else
/// a program's own (its trap flag's: with probes armed KVM sends every #DB
/// to the VMM), the guest's, so back to it, and None.
pub fn debugged(vm: &Vm, pc: u64, dr6: u64) -> io::Result<Option<u64>> {
    if dr6 & DR6_BREAKPOINTS != 0 {
        return Ok(Some(pc));
    }
    let mut events = vm.vcpu.get_vcpu_events()?;
    events.exception.injected = 1;
    events.exception.nr = DEBUG_VECTOR;
    events.exception.has_error_code = 0;
    vm.vcpu.set_vcpu_events(&events)?;
    Ok(None)
}

/// RFLAGS' resume flag: the instruction at rip runs without its breakpoint.
const RFLAGS_RF: u64 = 1 << 16;
/// The debug exception's vector.
const DEBUG_VECTOR: u8 = 1;
/// DR6's B0 to B3: which breakpoint register's address the guest reached.
const DR6_BREAKPOINTS: u64 = 0xf;

#[cfg(test)]
mod tests {
    use super::*;

    /// A kernel address's word is in memory or None, whatever the
    /// address, however it wraps.
    #[test]
    fn a_kernel_word_stays_in_memory() {
        let memory: Vec<u8> = (0..64).collect();
        let at = |offset: u64| KERNEL_VIRT.wrapping_add(offset);
        let word = |from: usize| u64::from_le_bytes(memory[from..][..8].try_into().unwrap());
        assert_eq!(kernel_word(&memory, at(0)), Some(word(0)));
        assert_eq!(kernel_word(&memory, at(56)), Some(word(56)));
        let outside = [at(57), at(64), at(1 << 40), 0, KERNEL_VIRT - 1, u64::MAX];
        let wrapping = [at(u64::MAX - 3), at(u64::MAX)];
        for addr in outside.into_iter().chain(wrapping) {
            assert_eq!(kernel_word(&memory, addr), None, "{addr:#x}");
        }
    }

    /// A syscall's name is linux-raw-sys's at its number, and a number with
    /// none (a gap, or past the last) is itself.
    #[test]
    fn a_syscall_is_named_by_its_number() {
        use linux_raw_sys::general::*;
        let named = [(__NR_read, "read"), (__NR_getppid, "getppid"), (__NR_clone3, "clone3")];
        for (nr, expected) in named.into_iter().chain([(__NR_file_setattr, "file_setattr")]) {
            assert_eq!(name(nr.into()), expected);
        }
        assert_eq!((name(400), name(470)), ("400".to_string(), "470".to_string()));
    }

    /// The embedded symbols name the kernel's functions: a probe's
    /// address its own, an address inside a function that function (by
    /// its size), the naked asm of `syscall_entry` too; none below the
    /// kernel.
    #[test]
    fn the_embedded_symbols_name_functions() {
        let symbols = kernel_symbols();
        let name = |at| symbols::function(&symbols, at);
        assert_eq!(name(HANDLE_SYSCALL), Some("picobox_kernel::handle_syscall"));
        assert_eq!(name(HANDLE_SYSCALL + 1), Some("picobox_kernel::handle_syscall"));
        let entry = "picobox_kernel::arch::syscall_entry";
        let at = symbols.iter().find(|s| s.name == entry).unwrap().addr;
        assert_eq!(name(at + 4), Some(entry));
        assert_eq!(name(KERNEL_VIRT - 1), None);
    }
}
