//! Profiling a run (`nook run --profile`): an
//! instruction counter sends SIGPROF to the vCPU's thread, which ends
//! `Vm::run` (`Ran::Signal`), and we sample the guest there (`sample`),
//! then run on. The counter lasts as long as the process: a run's ends
//! with it.
//!
//! A line per syscall, traced from outside the guest (`nook run --trace`,
//! `nook replay --trace`): the VMM stops the guest where the kernel
//! dispatches a syscall (`handle_syscall`, its frame of registers in rdi)
//! and where it returns (the address on the stack at entry), and reads
//! what the line says from guest memory. The kernel runs unmodified and
//! no instruction is added: a traced run is the run, its journal the same.
//! The addresses are the kernel's symbols, found when it is built
//! (build.rs). Or, summed up (`--trace=summary`), a row per syscall at the
//! end. And where a failed run's guest was (`report`). docs/debugging.md
//! has all three.

use crate::Vm;
use kernook_abi::*;
use std::collections::BTreeMap;
use std::error::Error;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr;

/// The word of guest `memory` (`Vm::guest_memory`) at the kernel address
/// `addr` (KERNEL_VIRT maps physical 0: the kernel's image and stack), or
/// None where it isn't all in it: a taken-over kernel's registers can hold
/// any address.
pub fn kernel_word(memory: &[u8], addr: u64) -> Option<u64> {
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
pub const HANDLE_SYSCALL: u64 = address(env!("KERNOOK_HANDLE_SYSCALL"));
/// The kernel's `sched::CLOCK`, whose first word is time since boot.
const MONOTONIC_NS: u64 = address(env!("KERNOOK_MONOTONIC_NS"));
/// The kernel's `TASKS`, whose first word is the running thread's slot.
const TASKS: u64 = address(env!("KERNOOK_TASKS"));
/// Where the kernel switches threads, `reschedule`.
const RESCHEDULE: u64 = address(env!("KERNOOK_RESCHEDULE"));
/// The kernel's debug counters (frames taken, heap allocations): only
/// there in a debug build.
const COUNTERS: Option<(u64, u64)> =
    match (option_env!("KERNOOK_FRAMES_TAKEN"), option_env!("KERNOOK_HEAP_ALLOCS")) {
        (Some(frames), Some(allocs)) => Some((address(frames), address(allocs))),
        _ => None,
    };

/// The words of the kernel's `Regs` (arch.rs), which handle_syscall gets,
/// by their places: those a line shows.
const RAX: u64 = 0;
const RDX: u64 = 3;
const RSI: u64 = 4;
const RDI: u64 = 5;
const RIP: u64 = 17;

/// x86-64's syscall names, a line each at its number (linux-raw-sys's
/// `__NR_*`), empty where a number has none.
const NAMES: &str = include_str!("syscalls.txt");

/// A syscall's name, or its number where it has none.
pub fn name(nr: u64) -> String {
    let named = NAMES.lines().nth(nr as usize).filter(|name| !name.is_empty());
    named.map_or_else(|| nr.to_string(), str::to_string)
}

/// What a trace writes: a line per syscall, or, at the run's end, a
/// count and the instructions per syscall (`nook run --trace=summary`).
#[derive(Clone, Copy)]
pub enum Tracing {
    Lines,
    Summary,
}

/// A trace under way (`cli::run_with`'s): a line to `out` for each syscall:
/// the journal's position at its entry (the responses before it: its
/// first response, if it has one, is the journal's at that index, and
/// `nook branch --at` it stops just before it), virtual time (ns), the
/// thread (its slot in the kernel's table: its tid less one until a slot
/// is reused), the name, the first three arguments, the result (an errno
/// negative; "wait" if it must wait, as each retry is a line of its own),
/// and the guest's instructions from entry to there ("ins", perf's
/// `instructions:G`: the kernel's work for it, and in a switch the next
/// thread's too, up to `reschedule`); in a debug build the frames taken
/// so far and the heap allocations since the previous line.
///
/// A line is written where the syscall is over and its thread goes on
/// (`handle_syscall`'s return), or, if the kernel switches threads first,
/// where it does (`reschedule`, given the frame of the thread that leaves):
/// the result is in that frame either way. What the registers point at
/// outside the kernel's memory costs its line, nothing else.
///
/// It holds the syscall entered and not yet written, the heap's count
/// at the last line, the counter of guest instructions, and, summing up,
/// each name's lines and instructions in place of the lines.
pub struct Trace<'a> {
    pending: Option<Entry>,
    allocs_before: u64,
    instructions: File,
    summary: Option<BTreeMap<String, (u64, u64)>>,
    out: &'a mut dyn Write,
}

impl<'a> Trace<'a> {
    /// Trace `vm` from now on, to `out`: its probe armed at the syscall's entry.
    pub fn start(vm: &mut Vm, tracing: Tracing, out: &'a mut dyn Write) -> io::Result<Self> {
        vm.probe(&[HANDLE_SYSCALL])?;
        let summary = match tracing {
            Tracing::Lines => None,
            Tracing::Summary => Some(BTreeMap::new()),
        };
        let instructions = counter(0)?;
        Ok(Trace { pending: None, allocs_before: 0, instructions, summary, out })
    }

    /// `vm` stopped at the probe `at` (`Ran::Probe`), at the journal's
    /// `position`: a syscall's entry, its return, or a switch, where its
    /// line is written.
    pub fn hit(&mut self, vm: &mut Vm, at: u64, position: usize) -> Result<(), Box<dyn Error>> {
        let regs = vm.regs()?;
        let instructions = count(&self.instructions)?;
        if at == HANDLE_SYSCALL {
            self.pending = entry(vm, regs.rdi, position, instructions);
            match word(vm, regs.rsp).filter(|_| self.pending.is_some()) {
                Some(returns) => vm.probe(&[HANDLE_SYSCALL, returns, RESCHEDULE])?,
                None => vm.probe(&[HANDLE_SYSCALL])?,
            }
            return Ok(());
        }
        // The return, or a switch: the frame is rsp's once handle_syscall has
        // returned, and reschedule's argument at a switch.
        let frame = if at == RESCHEDULE { regs.rdi } else { regs.rsp };
        vm.probe(&[HANDLE_SYSCALL])?;
        let Some(entry) = self.pending.take() else { return Ok(()) };
        let spent = instructions - entry.instructions;
        if let Some(summary) = &mut self.summary {
            let (lines, sum) = summary.entry(name(entry.nr)).or_default();
            *lines += 1;
            *sum += spent;
        } else if let Some(line) = line(vm, &entry, frame, spent, &mut self.allocs_before) {
            writeln!(self.out, "{line}")?;
        }
        Ok(())
    }

    /// The run is over: the summary, if summing up, a syscall a line (its
    /// name, lines, and instructions), the most instructions first.
    pub fn finish(self) -> io::Result<()> {
        let Some(summary) = self.summary else { return Ok(()) };
        let mut rows: Vec<_> = summary.into_iter().collect();
        rows.sort_by_key(|(_, (_, instructions))| std::cmp::Reverse(*instructions));
        writeln!(self.out, "syscall lines instructions")?;
        for (name, (lines, instructions)) in rows {
            writeln!(self.out, "{name} {lines} {instructions}")?;
        }
        Ok(())
    }
}

/// A syscall in flight: the journal's position and the guest's
/// instructions at its entry, its thread, where its instruction was, and
/// what it asked.
struct Entry {
    position: usize,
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
    kernel_word(vm.guest_memory(), at)
}

/// The word `i` of the `Regs` frame at `frame`.
fn reg(vm: &Vm, frame: u64, i: u64) -> Option<u64> {
    word(vm, frame.wrapping_add(8 * i))
}

/// The syscall the frame at `frame`, `handle_syscall`'s, asks for, at the
/// journal's `position` and the guest's `instructions`.
fn entry(vm: &Vm, frame: u64, position: usize, instructions: u64) -> Option<Entry> {
    let reg = |i| reg(vm, frame, i);
    let args = [reg(RDI)?, reg(RSI)?, reg(RDX)?];
    let (thread, rip, nr) = (word(vm, TASKS)?, reg(RIP)?, reg(RAX)?);
    Some(Entry { position, instructions, thread, rip, nr, args })
}

/// `entry`'s line, its result in the frame at `frame`, `spent` guest
/// instructions after its entry; `allocs_before` is the heap allocations
/// at the last line.
fn line(vm: &Vm, entry: &Entry, frame: u64, spent: u64, allocs_before: &mut u64) -> Option<String> {
    let Entry { position, thread, rip, nr, args: [a0, a1, a2], .. } = *entry;
    let result = reg(vm, frame, RAX)? as i64;
    let result = match result {
        // A syscall that waits is retried: its rip is put back to its syscall.
        _ if reg(vm, frame, RIP)? == rip.wrapping_sub(2) => "wait".to_string(),
        -4095..=-1 => result.to_string(),
        _ => format!("{result:#x}"),
    };
    let time = word(vm, MONOTONIC_NS)?;
    let name = name(nr);
    let mut line =
        format!("{position} {time} {thread} {name} {a0:#x} {a1:#x} {a2:#x} = {result} ins {spent}");
    if let Some((frames, allocs)) = COUNTERS {
        let allocs = word(vm, allocs)?;
        let frames = word(vm, frames)?;
        line += &format!(" frames {frames} allocs {}", allocs.wrapping_sub(*allocs_before));
        *allocs_before = allocs;
    }
    Some(line)
}

/// A run being profiled.
pub struct Profile {
    /// The counter that signals, one that only counts (which perf never
    /// stops), and the period.
    counters: ([File; 2], u64),
    /// Where the guest was at each SIGPROF (`walk`).
    samples: Vec<Vec<u64>>,
}

impl Profile {
    /// Sample `vm` from now on, every `every` guest instructions: where
    /// they go (the instruction count), the same every run but for the
    /// counter's skid. SIGPROF is blocked on this thread but inside
    /// KVM_RUN (`Vm::signal_mask`), so it never interrupts a call of the
    /// host's own and is never delivered: `sample` takes it.
    pub fn start(vm: &mut Vm, every: u64) -> io::Result<Self> {
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &sigprof(), ptr::null_mut()) };
        vm.signal_mask()?;
        let tid = unsafe { libc::gettid() };
        let counters = [signal(counter(every)?, tid)?, counter(0)?];
        Ok(Profile { counters: (counters, every), samples: Vec::new() })
    }

    /// Sample `vm`, which a SIGPROF stopped (`Ran::Signal`; one that came
    /// while the host responded to a call ends the next KVM_RUN at once: the
    /// call's site has the host's time), and take the signal, pending
    /// again under the thread's mask: where the guest is (`walk`).
    pub fn sample(&mut self, vm: &Vm) -> io::Result<()> {
        let now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::sigtimedwait(&sigprof(), ptr::null_mut(), &now) };
        let regs = vm.regs()?;
        let word = |at| kernel_word(vm.guest_memory(), at);
        self.samples.push(walk(word, regs.rip, regs.rsp, regs.rbp));
        Ok(())
    }

    /// Write `vm`'s samples to `file`: little-endian 64-bit words, the
    /// kernel's `hash` (what the profiler checks its ELF by), then each
    /// sample its words' count, then they. By instructions,
    /// warn if they are fewer than the instructions counted give: perf
    /// stops a counter that interrupts more often than
    /// kernel.perf_event_max_sample_rate allows, for the rest of the tick,
    /// so what ran then has none.
    pub fn write(&self, file: &str) -> io::Result<()> {
        let samples = &self.samples;
        let words = samples.iter().flat_map(|s| std::iter::once(s.len() as u64).chain(s.clone()));
        let words = std::iter::once(hash(crate::KERNEL)).chain(words);
        std::fs::write(file, words.flat_map(u64::to_le_bytes).collect::<Vec<_>>())?;
        let ([_, total], period) = &self.counters;
        let due = count(total)? / period;
        if samples.len() as u64 * 10 < due * 9 {
            eprintln!(
                "nook: {} samples where {due} were due: perf throttled the counter \
                 (kernel.perf_event_max_sample_rate); a larger NOOK_PROFILE_EVERY keeps them",
                samples.len()
            );
        }
        Ok(())
    }
}

/// The kernel's hash and the samples `write` wrote to `file`, each its
/// words: the guest's rip first.
pub fn read(file: &str) -> io::Result<(u64, Vec<Vec<u64>>)> {
    let bytes = std::fs::read(file)?;
    let words: Vec<u64> = bytes.as_chunks::<8>().0.iter().map(|w| u64::from_le_bytes(*w)).collect();
    let (kernel, mut rest) = words.split_first().expect("a samples file");
    let mut samples = Vec::new();
    while let [n, tail @ ..] = rest {
        let (sample, tail) = tail.split_at(*n as usize);
        samples.push(sample.to_vec());
        rest = tail;
    }
    Ok((*kernel, samples))
}

/// A flat kernel's hash (FNV-1a), the same in nook and the profiler.
pub fn hash(kernel: &[u8]) -> u64 {
    kernel
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

/// A counter of this thread's guest instructions (perf's `instructions:G`),
/// overflowing at every `period` of them (0: never; a read gives the count:
/// tests bound a run's cost so).
pub fn counter(period: u64) -> io::Result<File> {
    const PERF_TYPE_HARDWARE: u64 = 0;
    const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
    const ATTR_SIZE: u64 = 64; // the first version of perf_event_attr: its words below
    const EXCLUDE_HOST: u64 = 1 << 19;
    const PERF_FLAG_FD_CLOEXEC: u64 = 1 << 3;
    let wakeup_events = 1; // a signal at each overflow
    let attr: [u64; 8] = [
        PERF_TYPE_HARDWARE | ATTR_SIZE << 32,
        PERF_COUNT_HW_INSTRUCTIONS,
        period,
        0, // sample_type: nothing recorded, only the signal
        0, // read_format: a read gives the count
        EXCLUDE_HOST,
        wakeup_events,
        0,
    ];
    let (this_thread, any_cpu, no_group) = (0, -1, -1);
    let fd = unsafe {
        let flags = PERF_FLAG_FD_CLOEXEC;
        libc::syscall(libc::SYS_perf_event_open, &attr, this_thread, any_cpu, no_group, flags)
    } as i32;
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// A sample of the guest at `rip`, its stack at `rsp` and its frame at
/// `rbp`, `word` reading the kernel's memory: rip and, in the kernel, the
/// word at the stack's top (where a function without a frame of its own,
/// compiler_builtins' memcpy, returns to) and the return addresses its
/// frame pointers chain, as far as they stay in its image and stack.
pub fn walk(word: impl Fn(u64) -> Option<u64>, rip: u64, rsp: u64, rbp: u64) -> Vec<u64> {
    const FRAMES: usize = 16;
    let mut sample = vec![rip];
    // The kernel's image and its stack below it, a frame's two words within.
    let kernel = KERNEL_VIRT..KERNEL_VIRT + KERNEL_SLOT.1 - 2 * size_of::<u64>() as u64;
    if rip >= KERNEL_VIRT {
        sample.push(if kernel.contains(&rsp) { word(rsp).unwrap_or(0) } else { 0 });
        let mut frame = rbp;
        while sample.len() < FRAMES + 2 && kernel.contains(&frame) {
            let (Some(caller), Some(ret)) = (word(frame), word(frame + 8)) else { break };
            if !kernel.contains(&ret) || caller <= frame {
                break;
            }
            sample.push(ret);
            frame = caller;
        }
    }
    sample
}

/// Where the guest is, for a kernel's panic or a run's error: `vm`'s
/// registers, and the kernel function its rip is in (llvm-addr2line, on
/// the ELF this build's kernel was copied from, `KERNEL_ELF`; "?" without
/// it). The rip alone: the release kernel has no frame pointers to walk
/// (they cost the instruction count's rows up to 1.48%: docs/debugging.md).
pub fn report(vm: &Vm) -> io::Result<String> {
    let regs = vm.regs()?;
    let mut addr2line = std::process::Command::new("llvm-addr2line");
    let rip = format!("{:#x}", regs.rip);
    let symbolized = addr2line.args(["-f", "-C", "-e", crate::KERNEL_ELF, &rip]).output();
    let text = symbolized.map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
    let text = text.unwrap_or_default();
    let function = text.lines().next().unwrap_or("?"); // then its file and line
    Ok(format!("{regs:#x?}\nrip {rip} is in {function}\n"))
}

/// A set of SIGPROF alone.
fn sigprof() -> libc::sigset_t {
    let mut set = unsafe { std::mem::zeroed() };
    unsafe { libc::sigaddset(&mut set, libc::SIGPROF) };
    set
}

/// `counter`, sending SIGPROF to thread `tid` at each overflow.
fn signal(counter: File, tid: i32) -> io::Result<File> {
    const F_SETSIG: i32 = 10;
    const F_SETOWN_EX: i32 = 15;
    const F_OWNER_TID: i32 = 0;
    let (fd, owner) = (counter.as_raw_fd(), [F_OWNER_TID, tid]);
    if unsafe { libc::fcntl(fd, F_SETOWN_EX, &owner) } < 0
        || unsafe { libc::fcntl(fd, F_SETSIG, libc::SIGPROF) } < 0
        || unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_ASYNC) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(counter)
}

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

    /// Over wild registers (a taken-over kernel's: any rip, rsp, and rbp),
    /// a walk ends where a word can't be read (`kernel_word`'s None)
    /// or leaves the kernel's image and stack; over a chain it follows
    /// each frame up, 16 at most; a frame that points down or at itself
    /// ends it.
    #[test]
    fn a_walk_ends_at_a_bad_address() {
        let k = |at: u64| KERNEL_VIRT + at;
        let wild = [
            (u64::MAX, u64::MAX, u64::MAX),
            (k(0), k(0), k(0)),
            (k(0x1000), 0, k(KERNEL_SLOT.1 - 16)),
            (k(0x1000), k(KERNEL_SLOT.1), u64::MAX - 7),
            (0, u64::MAX, k(0x1000)),
        ];
        for (rip, rsp, rbp) in wild {
            assert!(walk(|_| None, rip, rsp, rbp).len() <= 2);
        }
        // Each frame's caller the next frame up, each return in the kernel.
        let up = |at: u64| Some(if at % 16 == 0 { at + 16 } else { k(0x2000) });
        assert_eq!(walk(up, k(0x1000), k(0x3000), k(0x4000)).len(), 18);
        let stuck = |at: u64| Some(if at % 16 == 0 { at } else { k(0x2000) });
        assert_eq!(walk(stuck, k(0x1000), k(0x3000), k(0x4000)).len(), 2);
        let out = |at: u64| Some(if at % 16 == 0 { at + 16 } else { 0x40_0000 });
        assert_eq!(walk(out, k(0x1000), k(0x3000), k(0x4000)).len(), 2);
    }
}
