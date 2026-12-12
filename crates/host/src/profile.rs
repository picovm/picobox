//! Profiling a run (`nook run --profile`): an
//! instruction counter sends SIGPROF to the vCPU's thread, which ends
//! `Vm::run` (`Ran::Signal`), and we sample the guest there (`sample`),
//! then run on. The counter lasts as long as the process: a run's ends
//! with it.

use crate::Vm;
use kernook_abi::*;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr;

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
        let word = |at| vm.kernel_memory(at, 8).map(read_head::<u64>);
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

/// A sample of the guest at `rip`, its stack at `rsp` and its frame at
/// `rbp`, `word` reading the kernel's memory: rip and, in the kernel, the
/// word at the stack's top (where a function without a frame of its own,
/// compiler_builtins' memcpy, returns to) and the return addresses its
/// frame pointers chain, as far as they stay in its image and stack.
pub fn walk(word: impl Fn(u64) -> Option<u64>, rip: u64, rsp: u64, rbp: u64) -> Vec<u64> {
    const FRAMES: usize = 16;
    let mut sample = vec![rip];
    // The kernel's image and its stack below it, a frame's two words within.
    let kernel = KERNEL_VIRT..KERNEL_VIRT + BOOT_ADDR - 2 * size_of::<u64>() as u64;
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

    /// Over wild registers (a taken-over kernel's: any rip, rsp, and rbp),
    /// a walk ends where a word can't be read (`Vm::kernel_memory`'s None)
    /// or leaves the kernel's image and stack; over a chain it follows
    /// each frame up, 16 at most; a frame that points down or at itself
    /// ends it.
    #[test]
    fn a_walk_ends_at_a_bad_address() {
        let k = |at: u64| KERNEL_VIRT + at;
        let wild = [
            (u64::MAX, u64::MAX, u64::MAX),
            (k(0), k(0), k(0)),
            (k(0x1000), 0, k(BOOT_ADDR - 16)),
            (k(0x1000), k(BOOT_ADDR), u64::MAX - 7),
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
