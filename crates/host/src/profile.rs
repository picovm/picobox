//! Profiling a run (`nook run --profile`): something
//! sends SIGPROF to the vCPU's thread, and the VMM samples the guest at
//! each (`Vm::profile`): an instruction counter, which lasts
//! as long as the process: a run's ends with it.

use crate::Vm;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};

/// A run being profiled.
pub struct Profile {
    /// The counter that signals, one that only counts (which perf never
    /// stops), and the period.
    counters: ([File; 2], u64),
}

impl Profile {
    /// Sample `vm` from now on, every `every` guest instructions: where
    /// they go (the instruction count), the same every run but for the
    /// counter's skid.
    pub fn start(vm: &mut Vm, every: u64) -> io::Result<Self> {
        vm.profile()?;
        let tid = unsafe { libc::gettid() };
        let counters = [signal(counter(every)?, tid)?, counter(0)?];
        Ok(Profile { counters: (counters, every) })
    }

    /// Write `vm`'s samples to `file`: little-endian 64-bit words, the
    /// kernel's `hash` (what the profiler checks its ELF by), then each
    /// sample its words' count, then they (`Vm::samples`). By instructions,
    /// warn if they are fewer than the instructions counted give: perf
    /// stops a counter that interrupts more often than
    /// kernel.perf_event_max_sample_rate allows, for the rest of the tick,
    /// so what ran then has none.
    pub fn write(&self, vm: &Vm, file: &str) -> io::Result<()> {
        let samples = vm.samples.as_deref().unwrap_or_default();
        let words = samples.iter().flat_map(|s| std::iter::once(s.len() as u64).chain(s.clone()));
        let words = std::iter::once(hash(crate::KERNEL)).chain(words);
        std::fs::write(file, words.flat_map(u64::to_le_bytes).collect::<Vec<_>>())?;
        let ([_, total], period) = &self.counters;
        let mut instructions = [0; 8];
        (&*total).read_exact(&mut instructions)?;
        let due = u64::from_le_bytes(instructions) / period;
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
