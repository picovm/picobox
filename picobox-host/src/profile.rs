//! Profiling a run (`pbox run --sample`, `pbox replay --sample`): an
//! instruction counter sends SIGPROF to the vCPU's thread, which ends
//! `Vm::run` (`Ran::Signal`), and we sample the guest's rip there (`sample`), then run on. The counter lasts as long
//! as the process: a run's ends with it. `pbox report` names the
//! samples' kernel functions (`flat`) by the symbols pbox embeds.
//!
//! A line per syscall, traced from outside the guest (`pbox run --trace`,
//! `pbox replay --trace`): the VMM stops the guest where the kernel
//! dispatches a syscall (`handle_syscall`, its frame of registers in rdi)
//! and where it returns (the address on the stack at entry), and reads
//! what the line says from guest memory. The kernel runs unmodified and
//! no instruction is added: a traced run is the run, its journal the same.
//! The addresses are the kernel's symbols, found when it is built
//! (build.rs). Or, summed up (`--trace=summary`), a row per syscall at the
//! end. Or another kind, one a run: the heap's allocations, frames allocated
//! and freed, or page faults, each a row summed at the end by what
//! caused it (`Counted`). And where a failed run's guest was (`report`).
//! docs/debugging.md has them all.

use crate::Vm;
use crate::symbols::{self, Symbol};
use kvm_bindings::{KVM_GUESTDBG_ENABLE, KVM_GUESTDBG_USE_HW_BP, kvm_guest_debug, kvm_regs};
use picobox_abi::*;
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
/// The kernel's debug counters (frames allocated, heap allocations): only
/// there in a debug build.
const COUNTERS: Option<(u64, u64)> =
    match (option_env!("PICOBOX_FRAMES_ALLOCATED"), option_env!("PICOBOX_HEAP_ALLOCS")) {
        (Some(frames), Some(allocs)) => Some((address(frames), address(allocs))),
        _ => None,
    };
/// Where a frame is allocated, `frame::try_alloc`, and where one is freed,
/// `Frames::push`: only in a debug build, as release inlines them.
const FRAME_POINTS: Option<[u64; 2]> =
    match (option_env!("PICOBOX_TRY_ALLOC"), option_env!("PICOBOX_FRAMES_PUSH")) {
        (Some(take), Some(free)) => Some([address(take), address(free)]),
        _ => None,
    };
/// Where the CPU enters the kernel at a page fault: its vector's stub in
/// `exception_stubs`, 16 bytes a stub (arch.rs).
const PAGE_FAULT_STUB: u64 = address(env!("PICOBOX_EXCEPTION_STUBS")) + PAGE_FAULT * STUB_SIZE;
const PAGE_FAULT: u64 = 14;
const STUB_SIZE: u64 = 16;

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
/// count and the instructions per syscall (`pbox run --trace=summary`);
/// or, at the end, the rows of a kind that counts (`--trace=allocs`,
/// `frames`, `faults`).
pub enum Tracing {
    Lines,
    Summary,
    Counts(Counted),
}

/// What a counting trace counts, a row per what caused it.
pub enum Counted {
    /// The heap's allocations, by the kernel function each is inlined
    /// in: a watchpoint on the debug kernel's count (`COUNTERS`), whose
    /// trap is just past the count's write, in that function.
    Allocs,
    /// Frames allocated, by caller and pool, and freed, by caller (`FRAME_POINTS`).
    Frames,
    /// Page faults, by where, the CPU's mode, the access, and whether the
    /// page was there (`fault`).
    Faults,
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
/// thread's too, up to `reschedule`); in a debug build the frames allocated
/// so far and the heap allocations since the previous line.
///
/// A line is written where the syscall is over and its thread goes on
/// (`handle_syscall`'s return), or, if the kernel switches threads first,
/// where it does (`reschedule`, given the frame of the thread that leaves):
/// the result is in that frame either way. What the registers point at
/// outside the kernel's memory costs its line, nothing else.
///
/// Or, a counting kind's (`Counted`), no line but its rows at the end.
pub struct Trace<'a> {
    kind: Kind,
    out: &'a mut dyn Write,
}

/// A trace's state: a syscall trace's, or a counting one's.
enum Kind {
    Syscalls(Syscalls),
    Rows(Rows),
}

/// The syscall entered and not yet written, the heap's count at the last
/// line, the counter of guest instructions, and, summing up, each name's
/// lines and instructions in place of the lines.
struct Syscalls {
    pending: Option<Entry>,
    allocs_before: u64,
    instructions: File,
    summary: Option<BTreeMap<String, (u64, u64)>>,
}

/// What a counting trace counts, each row's count, and the kernel's
/// symbols that name the rows' functions.
struct Rows {
    counted: Counted,
    counts: BTreeMap<String, u64>,
    symbols: Vec<Symbol>,
}

impl<'a> Trace<'a> {
    /// Trace `vm` from now on, to `out`: its probes armed for `tracing`;
    /// an error for a kind this build's kernel has no place for.
    pub fn start(vm: &Vm, tracing: Tracing, out: &'a mut dyn Write) -> io::Result<Self> {
        let summary = match tracing {
            Tracing::Lines => None,
            Tracing::Summary => Some(BTreeMap::new()),
            Tracing::Counts(counted) => {
                match counted {
                    Counted::Allocs => watch(vm, debug_only(COUNTERS, "allocs")?.1)?,
                    Counted::Frames => probe(vm, &debug_only(FRAME_POINTS, "frames")?)?,
                    Counted::Faults => probe(vm, &[PAGE_FAULT_STUB])?,
                }
                let rows = Rows { counted, counts: BTreeMap::new(), symbols: kernel_symbols() };
                return Ok(Trace { kind: Kind::Rows(rows), out });
            }
        };
        probe(vm, &[HANDLE_SYSCALL])?;
        let instructions = counter(0)?;
        let syscalls = Syscalls { pending: None, allocs_before: 0, instructions, summary };
        Ok(Trace { kind: Kind::Syscalls(syscalls), out })
    }

    /// `vm` stopped at the probe `at` (`debugged`'s), at the journal's
    /// `index`: a syscall's entry, its return, or a switch, where its
    /// line is written; its instruction runs on resuming (RF). Or a
    /// counting trace's (`Rows::hit`).
    pub fn hit(&mut self, vm: &Vm, at: u64, index: usize) -> Result<(), Box<dyn Error>> {
        let mut regs = vm.vcpu().get_regs()?;
        let syscalls = match &mut self.kind {
            Kind::Rows(rows) => return rows.hit(vm, at, regs),
            Kind::Syscalls(syscalls) => syscalls,
        };
        regs.rflags |= RFLAGS_RF;
        vm.vcpu().set_regs(&regs)?;
        let instructions = count(&syscalls.instructions)?;
        if at == HANDLE_SYSCALL {
            syscalls.pending = entry(vm, regs.rdi, index, instructions);
            let returns = if syscalls.pending.is_some() { word(vm, regs.rsp) } else { None };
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
        let Some(entry) = syscalls.pending.take() else { return Ok(()) };
        let spent = instructions - entry.instructions;
        if let Some(summary) = &mut syscalls.summary {
            let (lines, sum) = summary.entry(name(entry.nr)).or_default();
            *lines += 1;
            *sum += spent;
        } else if let Some(line) = line(vm, &entry, frame, spent, &mut syscalls.allocs_before) {
            writeln!(self.out, "{line}")?;
        }
        Ok(())
    }

    /// The run is over: the summary, if summing up, a syscall a line (its
    /// name, lines, and instructions), the most instructions first; or a
    /// counting trace's rows, a line each, its count first, the most first.
    pub fn finish(self) -> io::Result<()> {
        let summary = match self.kind {
            Kind::Syscalls(syscalls) => syscalls.summary,
            Kind::Rows(rows) => {
                let header = match rows.counted {
                    Counted::Allocs => "allocs site",
                    Counted::Frames => "frames caller what",
                    Counted::Faults => "faults where mode access page",
                };
                let lines = rows.counts.into_iter().map(|(row, n)| (n, format!("{n} {row}")));
                return write_sorted(self.out, header, lines.collect());
            }
        };
        let Some(summary) = summary else { return Ok(()) };
        let lines = summary.into_iter().map(|(name, (lines, instructions))| {
            (instructions, format!("{name} {lines} {instructions}"))
        });
        write_sorted(self.out, "syscall lines instructions", lines.collect())
    }
}

impl Rows {
    /// `Trace::hit`'s, `regs` the vCPU's at the probe `at`: its row
    /// counted. A watchpoint's trap is past its write; an instruction
    /// probe's instruction runs on resuming (RF).
    fn hit(&mut self, vm: &Vm, at: u64, mut regs: kvm_regs) -> Result<(), Box<dyn Error>> {
        let function = |addr| symbols::function(&self.symbols, addr).unwrap_or("?");
        let row = match self.counted {
            Counted::Allocs => function(regs.rip).to_string(),
            Counted::Frames => {
                let caller = word(vm, regs.rsp).map_or("?", function);
                let [take, _] = FRAME_POINTS.unwrap();
                // try_alloc's first argument, a Pool: Program is 0.
                let what = match (at == take, regs.rdi as u8) {
                    (false, _) => "freed",
                    (true, 0) => "program",
                    (true, _) => "lasting",
                };
                format!("{caller} {what}")
            }
            Counted::Faults => fault(vm, regs.rsp)?,
        };
        if !matches!(self.counted, Counted::Allocs) {
            regs.rflags |= RFLAGS_RF;
            vm.vcpu().set_regs(&regs)?;
        }
        *self.counts.entry(row).or_default() += 1;
        Ok(())
    }
}

/// `header`, then each row's line, the largest key first (ties in the
/// rows' order).
fn write_sorted(out: &mut dyn Write, header: &str, mut rows: Vec<(u64, String)>) -> io::Result<()> {
    rows.sort_by_key(|(key, _)| std::cmp::Reverse(*key));
    writeln!(out, "{header}")?;
    for (_, line) in rows {
        writeln!(out, "{line}")?;
    }
    Ok(())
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
    kernel_word(vm.guest_memory(), at)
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
/// instructions after its entry; `allocs_before` is the heap allocations
/// at the last line.
fn line(vm: &Vm, entry: &Entry, frame: u64, spent: u64, allocs_before: &mut u64) -> Option<String> {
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
    let mut line =
        format!("{index} {time} {thread} {name} {a0:#x} {a1:#x} {a2:#x} = {result} ins {spent}");
    if let Some((frames, allocs)) = COUNTERS {
        let allocs = word(vm, allocs)?;
        let frames = word(vm, frames)?;
        line += &format!(" frames {frames} allocs {}", allocs.wrapping_sub(*allocs_before));
        *allocs_before = allocs;
    }
    Some(line)
}

/// A debug kernel's `points` for the trace `kind`, or why there are none.
fn debug_only<T>(points: Option<T>, kind: &str) -> io::Result<T> {
    let why = format!(
        "--trace={kind} needs a debug pbox: the release kernel inlines the code it probes \
         (a journal recorded on release replays exactly under debug: docs/debugging.md)"
    );
    points.ok_or_else(|| io::Error::other(why))
}

/// A page fault's row, at its stub, `stack` its rsp: where (the kernel's
/// half, or the GiB of a program's), the CPU's mode, the access, and
/// whether the page was there: the error code the CPU pushed on the
/// stack's top, then the rip and cs it left, and CR2 the address.
fn fault(vm: &Vm, stack: u64) -> io::Result<String> {
    const GIB: u64 = 1 << 30;
    const PRESENT: u64 = 1 << 0;
    const WRITE: u64 = 1 << 1;
    const FETCH: u64 = 1 << 4;
    let addr = vm.vcpu().get_sregs()?.cr2;
    let (Some(error), Some(cs)) = (word(vm, stack), word(vm, stack.wrapping_add(16))) else {
        return Ok("?".to_string());
    };
    let place =
        if addr >= DIRECT_MAP { "kernel".to_string() } else { format!("{:#x}", addr / GIB * GIB) };
    let mode = if cs & 3 == 3 { "user" } else { "kernel" };
    let access = match (error & FETCH != 0, error & WRITE != 0) {
        (true, _) => "fetch",
        (false, true) => "write",
        (false, false) => "read",
    };
    let page = if error & PRESENT != 0 { "present" } else { "missing" };
    Ok(format!("{place} {mode} {access} {page}"))
}

/// A run being profiled (`--sample <file>`).
pub struct Profile<'a> {
    /// The counter that signals, one that only counts (which perf never
    /// stops), and the period.
    counters: ([File; 2], u64),
    /// The guest's rip at each SIGPROF.
    samples: Vec<u64>,
    /// Where `write` puts them.
    file: &'a str,
}

impl<'a> Profile<'a> {
    /// Sample `vm` from now on, every PBOX_SAMPLE_EVERY guest
    /// instructions (100,000 unless it says), for `file`: where they go
    /// (guest instructions, the measure of speed here), the same every run but for the counter's
    /// skid. SIGPROF is blocked on this thread but inside KVM_RUN
    /// (`signal_mask`), so it never interrupts a call of the host's
    /// own and is never delivered: `sample` takes it.
    pub fn start(vm: &mut Vm, file: &'a str) -> Result<Self, Box<dyn Error>> {
        let every = std::env::var("PBOX_SAMPLE_EVERY").map(|n| n.parse::<u64>().ok());
        let every = every.unwrap_or(Some(100_000));
        let every = every.filter(|&n| n > 0).ok_or("PBOX_SAMPLE_EVERY: not a count")?;
        // SAFETY: the kernel reads the set; no old one asked for.
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &sigprof(), ptr::null_mut()) };
        signal_mask(vm)?;
        // SAFETY: no memory involved.
        let tid = unsafe { libc::gettid() };
        let sampling = counter(every)?;
        signal(&sampling, tid)?;
        let counters = [sampling, counter(0)?];
        Ok(Profile { counters: (counters, every), samples: Vec::new(), file })
    }

    /// Sample `vm`, which a SIGPROF stopped (`Ran::Signal`; one that came
    /// while the host responded to a call ends the next KVM_RUN at once: the
    /// call's site has the host's time), and take the signal, pending
    /// again under the thread's mask: where the guest is, its rip.
    pub fn sample(&mut self, vm: &Vm) -> io::Result<()> {
        let now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: the kernel reads the set and `now`; no siginfo asked for.
        unsafe { libc::sigtimedwait(&sigprof(), ptr::null_mut(), &now) };
        self.samples.push(vm.vcpu().get_regs()?.rip);
        Ok(())
    }

    /// Write the samples to the file: the line `pbox <commit> kernel
    /// <digest>`, this build's (`picobox_host::KERNEL_DIGEST`: its kernel's names
    /// alone are the samples'), then each sample's rip, a little-endian
    /// u64. By instructions, warn if they are fewer than the instructions
    /// counted give: perf stops a counter that interrupts more often than
    /// kernel.perf_event_max_sample_rate allows, for the rest of the tick,
    /// so what ran then has none.
    pub fn write(&self, commit: &str) -> io::Result<()> {
        let samples = &self.samples;
        let header = format!("pbox {} kernel {}\n", commit, crate::KERNEL_DIGEST);
        let mut bytes = header.into_bytes();
        bytes.extend(samples.iter().flat_map(|rip| rip.to_le_bytes()));
        std::fs::write(self.file, bytes)?;
        let ([_, total], period) = &self.counters;
        let due = count(total)? / period;
        if samples.len() as u64 * 10 < due * 9 {
            eprintln!(
                "pbox: {} samples where {due} were due: perf throttled the counter \
                 (kernel.perf_event_max_sample_rate); a larger PBOX_SAMPLE_EVERY keeps them",
                samples.len()
            );
        }
        Ok(())
    }
}

/// The rips `write` wrote to `file`; an error if another kernel's
/// samples (its digest not this build's: the commit alone can't tell two
/// -dirty builds apart).
pub fn read(file: &str, our_commit: &str) -> Result<Vec<u64>, Box<dyn Error>> {
    let bytes = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
    let nl = bytes.iter().position(|&b| b == b'\n').ok_or("not a samples file")?;
    let header = String::from_utf8_lossy(&bytes[..nl]);
    let header = header.strip_prefix("pbox ").and_then(|rest| rest.split_once(" kernel "));
    let (commit, digest) = header.ok_or("not a samples file")?;
    if digest != crate::KERNEL_DIGEST {
        let ours = crate::KERNEL_DIGEST;
        let why = format!(
            "profiled on kernel {digest} (pbox {commit}); this is {ours} (pbox {our_commit})"
        );
        return Err(why.into());
    }
    let rips = bytes[nl + 1..].as_chunks::<8>().0;
    Ok(rips.iter().map(|rip| u64::from_le_bytes(*rip)).collect())
}

/// `pbox report`: the samples in `file` as shares, the kernel's and the
/// programs', then each kernel function's, by the samples whose rip it
/// holds (self samples), the most first.
pub fn flat(file: &str, commit: &str) -> Result<String, Box<dyn Error>> {
    let rips = read(file, commit)?;
    let symbols = kernel_symbols();
    let in_kernel: Vec<u64> = rips.iter().copied().filter(|&rip| rip >= KERNEL_VIRT).collect();
    let mut counts = BTreeMap::<&str, usize>::new();
    for &rip in &in_kernel {
        let name = symbols::function(&symbols, rip).unwrap_or("?");
        *counts.entry(name).or_default() += 1;
    }
    let share = |n: usize| 100.0 * n as f64 / rips.len().max(1) as f64;
    let kernel = share(in_kernel.len());
    let mut flat =
        format!("{} samples: kernel {kernel:.1}%, programs {:.1}%\n", rips.len(), 100.0 - kernel);
    let mut rows: Vec<_> = counts.into_iter().collect();
    rows.sort_by_key(|&(name, n)| (std::cmp::Reverse(n), name));
    for (name, n) in rows {
        flat += &format!("{:>6.2}% {n:>7}  {name}\n", share(n));
    }
    Ok(flat)
}

/// The kernel's symbols, from those pbox embeds (`picobox_host::KERNEL_SYMTAB`),
/// in its half: not the linker's constants (absolute, at small values).
fn kernel_symbols() -> Vec<Symbol> {
    let symbols = symbols::symbols(crate::KERNEL_SYMTAB, crate::KERNEL_STRTAB);
    symbols.into_iter().filter(|s| s.addr >= KERNEL_VIRT).collect()
}

/// A perf event, as perf_event_attr's type and config.
pub type Event = (u64, u64);
const PERF_TYPE_HARDWARE: u64 = 0;
pub const INSTRUCTIONS: Event = (PERF_TYPE_HARDWARE, 1); // PERF_COUNT_HW_INSTRUCTIONS
pub const BRANCHES: Event = (PERF_TYPE_HARDWARE, 4); // PERF_COUNT_HW_BRANCH_INSTRUCTIONS

/// A counter of this thread's guest instructions (perf's `instructions:G`),
/// overflowing at every `period` of them (0: never; a read gives the count:
/// tests bound a run's cost so).
pub fn counter(period: u64) -> io::Result<File> {
    let count_alone = 0;
    open(INSTRUCTIONS, period, count_alone)
}

/// A counter of this thread's guest `event`s, never overflowing, whose
/// read gives beside the count how long it was enabled and how long it
/// had one of the PMU's counters (`--stat`'s, read by `timed_count`).
pub fn timed_counter(event: Event) -> io::Result<File> {
    const PERF_FORMAT_TOTAL_TIME_ENABLED: u64 = 1 << 0;
    const PERF_FORMAT_TOTAL_TIME_RUNNING: u64 = 1 << 1;
    let times = PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING;
    open(event, 0, times)
}

/// What a `timed_counter` counted, or None if it was without a PMU
/// counter for a while, so its count is short: with more events on a CPU
/// than it has counters (a host `perf stat` beside pbox), the kernel
/// takes turns among them. Not pinned: a pinned one, once it lost its
/// counter, would read nothing for the rest of the run.
pub fn timed_count(mut counter: &File) -> io::Result<Option<u64>> {
    let mut words = [0; 24];
    counter.read_exact(&mut words)?;
    let word = |i: usize| u64::from_le_bytes(words[i * 8..][..8].try_into().unwrap());
    let (count, enabled, running) = (word(0), word(1), word(2));
    Ok(whole(count, enabled, running))
}

/// `count`, if its counter ran all the time it was enabled.
fn whole(count: u64, enabled: u64, running: u64) -> Option<u64> {
    (running == enabled).then_some(count)
}

/// perf_event_open of this thread's guest `event`s, overflowing at every
/// `period`, a read giving `read_format`'s fields.
fn open((kind, config): Event, period: u64, read_format: u64) -> io::Result<File> {
    const ATTR_SIZE: u64 = 64; // the first version of perf_event_attr: its words below
    const EXCLUDE_HOST: u64 = 1 << 19;
    const PERF_FLAG_FD_CLOEXEC: u64 = 1 << 3;
    let wakeup_events = 1; // a signal at each overflow
    let attr: [u64; 8] = [
        kind | ATTR_SIZE << 32,
        config,
        period,
        0, // sample_type: nothing recorded, only the signal
        read_format,
        EXCLUDE_HOST,
        wakeup_events,
        0,
    ];
    let (this_thread, any_cpu, no_group) = (0, -1, -1);
    // SAFETY: the kernel reads `attr`'s 64 bytes, the size it names.
    let fd = unsafe {
        let flags = PERF_FLAG_FD_CLOEXEC;
        libc::syscall(libc::SYS_perf_event_open, &attr, this_thread, any_cpu, no_group, flags)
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
    let regs = vm.vcpu().get_regs()?;
    let symbols = kernel_symbols();
    let name = |at| symbols::function(&symbols, at).unwrap_or("?");
    let mut report = format!("{regs:#x?}\nrip {:#x} is in {}\n", regs.rip, name(regs.rip));
    if let Some(top) = word(vm, regs.rsp) {
        report += &format!("the stack's top word {top:#x} is in {}\n", name(top));
    }
    Ok(report)
}

/// A set of SIGPROF alone.
fn sigprof() -> libc::sigset_t {
    // SAFETY: a sigset_t is integers alone; zeros, the empty set.
    let mut set = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is a sigset_t.
    unsafe { libc::sigaddset(&mut set, libc::SIGPROF) };
    set
}

/// `counter`, sending SIGPROF to thread `tid` at each overflow.
fn signal(counter: &File, tid: i32) -> io::Result<()> {
    const F_SETSIG: i32 = 10;
    const F_SETOWN_EX: i32 = 15;
    const F_OWNER_TID: i32 = 0;
    let (fd, owner) = (counter.as_raw_fd(), [F_OWNER_TID, tid]);
    // SAFETY: on the counter's own fd; the kernel reads `owner`, the
    // f_owner_ex it names.
    let failed = unsafe {
        libc::fcntl(fd, F_SETOWN_EX, &owner) < 0
            || libc::fcntl(fd, F_SETSIG, libc::SIGPROF) < 0
            || libc::fcntl(fd, libc::F_SETFL, libc::O_ASYNC) < 0
    };
    if failed {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// ## The vCPU's probes and signal mask, through `Vm::vcpu`: no guest call reaches them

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
    Ok(vm.vcpu().set_guest_debug(&debug)?)
}

/// Stop `Vm::run` (`Ran::Debug`) just after each guest write to the word
/// at `addr` (8-aligned), at the next instruction: a watchpoint, in the
/// first breakpoint register, with no change to what the guest does.
fn watch(vm: &Vm, addr: u64) -> io::Result<()> {
    const ENABLED: u64 = 1;
    const ON_WRITES: u64 = 0b01 << 16; // DR7's RW0
    const EIGHT_BYTES: u64 = 0b10 << 18; // its LEN0
    let mut debug = kvm_guest_debug {
        control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP,
        ..Default::default()
    };
    debug.arch.debugreg[0] = addr;
    debug.arch.debugreg[7] = ENABLED | ON_WRITES | EIGHT_BYTES;
    Ok(vm.vcpu().set_guest_debug(&debug)?)
}

/// A debug exit (`Ran::Debug`) at `pc`: a probe's, its address returned
/// for the caller to handle (`Trace::hit`, which runs on past it); or else
/// a program's own (its trap flag's: with probes armed KVM sends every #DB
/// to the VMM), the guest's, so back to it, and None.
pub fn debugged(vm: &Vm, pc: u64, dr6: u64) -> io::Result<Option<u64>> {
    if dr6 & DR6_BREAKPOINTS != 0 {
        return Ok(Some(pc));
    }
    let mut events = vm.vcpu().get_vcpu_events()?;
    events.exception.injected = 1;
    events.exception.nr = DEBUG_VECTOR;
    events.exception.has_error_code = 0;
    vm.vcpu().set_vcpu_events(&events)?;
    Ok(None)
}

/// RFLAGS' resume flag: the instruction at rip runs without its breakpoint.
const RFLAGS_RF: u64 = 1 << 16;
/// The debug exception's vector.
const DEBUG_VECTOR: u8 = 1;
/// DR6's B0 to B3: which breakpoint register's address the guest reached.
const DR6_BREAKPOINTS: u64 = 0xf;

/// Let any signal reach KVM_RUN, which then ends `Vm::run` with
/// `Ran::Signal` (KVM_RUN's own mask empty, whatever the thread's): a
/// thread that blocks a signal (the profiler's SIGPROF) sees it only
/// there, never in a call of its own.
fn signal_mask(vm: &Vm) -> io::Result<()> {
    const KVM_SET_SIGNAL_MASK: u64 = 0x4004_ae8b; // _IOW(KVMIO, 0x8b, 4 bytes)
    let none: [u32; 3] = [8, 0, 0]; // the kernel's sigset's length, then the set
    // SAFETY: KVM reads the 12 bytes `none` is, on the VM's own vCPU's fd.
    if unsafe { libc::ioctl(vm.vcpu().as_raw_fd(), KVM_SET_SIGNAL_MASK, &none) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `--stat` counter that shared the PMU (time running short of
    /// time enabled) has no count, rather than a short one.
    #[test]
    fn a_counter_without_the_pmu_for_a_while_has_no_count() {
        assert_eq!(whole(1_000, 50, 50), Some(1_000));
        assert_eq!(whole(0, 0, 0), Some(0));
        assert_eq!(whole(600, 50, 30), None);
        assert_eq!(whole(0, 50, 0), None);
    }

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
