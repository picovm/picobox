//! A run's counts, from the host alone (`pbox run --stat`, `pbox replay
//! --stat`, and a command's instructions alone, `pbox exec --stat`'s, its
//! server's; docs/running.md, "A run's counts"): the guest's instructions
//! and branches (`profile::timed_counter` on the vCPU's thread), wall and
//! CPU time and peak memory (the process's), the calls the host saw
//! (`Counting`), and KVM's own counters of the vCPU (its binary stats
//! fd). Nothing is read from guest memory and the guest runs the same:
//! the counters and the stats fd are opened only under `--stat` (the
//! instruction counter's 28 us is 1.6% of a cold start).

use crate::profile;
use picobox_abi::*;
use picobox_vmm::{Host, Then, Vm};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::FileExt;
use std::time::Instant;

/// How `--stat` prints its fields: a line each, the value then the name
/// (as `perf stat`), or the same as one JSON line (`--stat=json`).
#[derive(Clone, Copy)]
pub enum Form {
    Lines,
    Json,
}

/// KVM's counters of the vCPU that `--stat` shows (`kvm_<name>`), by
/// KVM's names: its exits, by reason, and the EPT faults its MMU took.
const KVM: [&str; 7] =
    ["exits", "io_exits", "mmio_exits", "halt_exits", "irq_exits", "signal_exits", "pf_taken"];

/// What a host saw of the guest's calls (`Counting`): each kind's count
/// by its op (DIAL to POLL: the EXIT and a PANIC are the VMM's alone), the responses (a journal's events), and the bytes of
/// stdin, stdout, stderr, and the network's each way.
#[derive(Default)]
pub struct Calls {
    /// When the guest first wrote to stdout.
    first_output: Option<Instant>,
    kinds: [u64; OP_NAMES.len()],
    responses: u64,
    stdin: u64,
    stdout: u64,
    stderr: u64,
    sent: u64,
    received: u64,
}

/// `host`, its calls counted in `calls`.
pub struct Counting<H> {
    pub host: H,
    pub calls: Calls,
}

impl<H> Counting<H> {
    pub fn new(host: H) -> Self {
        Counting { host, calls: Calls::default() }
    }
}

impl<H: crate::preempt::Preempts> crate::preempt::Preempts for Counting<H> {
    fn next_stop(&mut self) -> crate::preempt::Next {
        self.host.next_stop()
    }

    fn preempted(&mut self, stop: &crate::preempt::Stop, clock: u64) -> io::Result<()> {
        self.host.preempted(stop, clock)
    }

    fn settle(&mut self, clock: u64) -> io::Result<()> {
        self.host.settle(clock)
    }

    fn still(&self) -> std::time::Duration {
        self.host.still()
    }

    fn kick_in_handler(&self) -> bool {
        self.host.kick_in_handler()
    }
}

impl<H: Host> Host for Counting<H> {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        self.calls.kinds[SEND as usize] += 1;
        match channel {
            Channel::STDOUT => {
                self.calls.first_output.get_or_insert_with(Instant::now);
                self.calls.stdout += bytes.len() as u64
            }
            Channel::STDERR => self.calls.stderr += bytes.len() as u64,
            _ => {}
        }
        self.host.output(channel, bytes)
    }

    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        give_back: &mut dyn FnMut(),
    ) -> io::Result<(Response, usize, Then)> {
        let (response, n, then) = self.host.respond(call, data, give_back)?;
        self.calls.responses += 1;
        self.calls.kinds[response.op as usize] += 1;
        // A result is a length, or an errno negative.
        let moved = response.result.max(0) as u64;
        let calls = &mut self.calls;
        match call {
            Hypercall::Recv { channel, peek, .. } => {
                if channel == Channel::CONTROL {
                    calls.stdin += moved;
                } else if !peek {
                    // A peek's bytes are read again.
                    calls.received += moved;
                }
            }
            Hypercall::Send { .. } => calls.sent += moved,
            _ => {}
        }
        Ok((response, n, then))
    }
}

/// When `started` was, in µs since the epoch: where a run's times are on
/// the clock other processes' logs use (the benchmark harness).
fn started_unix_us(started: Instant) -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    (now - started.elapsed()).as_micros() as u64
}

/// A field's value, or why a guest counter's has none (text's word for
/// JSON's null): this host lacks the counter, or it shared the PMU.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Count {
    Counted(u64),
    Unavailable,
    Multiplexed,
}

impl Count {
    /// What `counter` (a `timed_counter`, if this host has one) counted.
    pub fn read(counter: &Option<File>) -> Count {
        match counter.as_ref().map(profile::timed_count) {
            Some(Ok(Some(count))) => Count::Counted(count),
            Some(Ok(None)) => Count::Multiplexed,
            _ => Count::Unavailable,
        }
    }
}

/// `fields` to stderr in `form`, after a run or a command (`pbox exec
/// --stat`).
pub fn print(form: Form, fields: &[(String, Count)]) -> io::Result<()> {
    let text = match form {
        Form::Lines => {
            let line = |(name, count): &(String, Count)| match count {
                Count::Counted(value) => format!("{value:>16}  {name}\n"),
                Count::Unavailable => format!("{:>16}  {name}\n", "unavailable"),
                Count::Multiplexed => format!("{:>16}  {name}\n", "multiplexed"),
            };
            format!("pbox stat:\n{}", fields.iter().map(line).collect::<String>())
        }
        Form::Json => {
            let pair = |(name, count): &(String, Count)| match count {
                Count::Counted(value) => format!("\"{name}\":{value}"),
                _ => format!("\"{name}\":null"),
            };
            format!("{{{}}}\n", fields.iter().map(pair).collect::<Vec<_>>().join(","))
        }
    };
    io::stderr().write_all(text.as_bytes())
}

/// A run being counted (`--stat`): since `started`, its guest
/// instructions, branches, and conditional branches by the counters, if
/// this host has them, and KVM's counters, if its stats fd is there.
pub struct Stat {
    form: Form,
    started: Instant,
    /// When the VM was made (before its counters are opened).
    made: Instant,
    instructions: Option<File>,
    branches: Option<File>,
    conditional_branches: Option<File>,
    kvm: Option<File>,
}

impl Stat {
    /// Count `vm`'s run from now on (this thread runs it), its wall time
    /// from `started`. A host with no counter (`kernel.perf_event_paranoid`
    /// above 1, no PMU, a container without perf events) runs it the same.
    pub fn start(vm: &Vm, form: Form, started: Instant) -> Stat {
        let made = Instant::now();
        let instructions = profile::timed_counter(profile::INSTRUCTIONS).ok();
        let branches = profile::timed_counter(profile::BRANCHES).ok();
        let conditional = profile::conditional_branches();
        let conditional_branches = conditional.and_then(|e| profile::timed_counter(e).ok());
        let kvm = kvm_stats(vm);
        Stat { form, started, made, instructions, branches, conditional_branches, kvm }
    }

    /// The run is over: its fields to stderr, from `calls` (`Counting`'s)
    /// and, if one was written, the journal's length. A count that can't
    /// be read is left out (KVM's) or unavailable (the guest counters',
    /// as is one that shared the PMU): the run's exit stays the guest's.
    pub fn print(self, calls: &Calls, journal: Option<u64>) -> io::Result<()> {
        print(self.form, &self.fields(calls, journal))
    }

    /// The fields, in their order: why there is no value where there is
    /// none (a guest counter this host lacks, or one that shared the PMU).
    fn fields(&self, calls: &Calls, journal: Option<u64>) -> Vec<(String, Count)> {
        let usage = rusage();
        let us = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
        let mut fields = vec![
            ("instructions".to_string(), Count::read(&self.instructions)),
            ("branches".into(), Count::read(&self.branches)),
            ("conditional_branches".into(), Count::read(&self.conditional_branches)),
            ("wall_us".into(), Count::Counted(self.started.elapsed().as_micros() as u64)),
            ("started_unix_us".into(), Count::Counted(started_unix_us(self.started))),
            ("vm_us".into(), Count::Counted((self.made - self.started).as_micros() as u64)),
            ("user_us".into(), Count::Counted(us(usage.ru_utime))),
            ("system_us".into(), Count::Counted(us(usage.ru_stime))),
            ("max_rss_kib".into(), Count::Counted(usage.ru_maxrss as u64)),
            ("hypercalls".into(), Count::Counted(calls.kinds.iter().sum())),
        ];
        for op in DIAL..=POLL {
            let name = format!("hypercalls_{}", OP_NAMES[op as usize].to_lowercase());
            fields.push((name, Count::Counted(calls.kinds[op as usize])));
        }
        let bytes = [
            ("stdin_bytes", calls.stdin),
            ("stdout_bytes", calls.stdout),
            ("stderr_bytes", calls.stderr),
            ("net_sent_bytes", calls.sent),
            ("net_received_bytes", calls.received),
        ];
        fields.extend(bytes.map(|(name, n)| (name.to_string(), Count::Counted(n))));
        // Left out if the guest wrote none.
        if let Some(first) = calls.first_output {
            let us = (first - self.started).as_micros() as u64;
            fields.push(("first_output_us".into(), Count::Counted(us)));
        }
        let kvm = self.kvm.as_ref().and_then(|stats| kvm_counters(stats).ok());
        for (name, n) in kvm.unwrap_or_default() {
            fields.push((format!("kvm_{name}"), Count::Counted(n)));
        }
        if let Some(bytes) = journal {
            fields.push(("journal_events".into(), Count::Counted(calls.responses)));
            fields.push(("journal_bytes".into(), Count::Counted(bytes)));
        }
        fields
    }
}

/// This process's resource usage so far (`getrusage`): the vCPU is its
/// main thread.
fn rusage() -> libc::rusage {
    // SAFETY: a rusage is integers alone; zeros are one.
    let mut usage = unsafe { std::mem::zeroed() };
    // SAFETY: the kernel writes the rusage `usage` is.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    usage
}

/// `vm`'s vCPU's binary stats fd (KVM_GET_STATS_FD), if its KVM has one.
fn kvm_stats(vm: &Vm) -> Option<File> {
    const KVM_GET_STATS_FD: u64 = 0xae_ce; // _IO(KVMIO, 0xce)
    // SAFETY: an ioctl that takes no argument, on the VM's own vCPU's fd.
    let fd = unsafe { libc::ioctl(vm.vcpu().as_raw_fd(), KVM_GET_STATS_FD) };
    // SAFETY: a new fd, owned by nothing else.
    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) })
}

/// `KVM`'s counters in the stats fd `stats`, as they are now, in `KVM`'s
/// order (one this KVM lacks left out). The fd holds a header (u32s:
/// flags, the names' size, the counters' number, then the offsets of the
/// id, the descriptors, and the data), a descriptor a counter (`DESC`
/// bytes, its data's offset at `OFFSET`, then its name), and the data.
fn kvm_counters(stats: &File) -> io::Result<Vec<(&'static str, u64)>> {
    const DESC: usize = 16;
    const OFFSET: usize = 8;
    let word = |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..][..4].try_into().unwrap());
    let mut header = [0; 24];
    stats.read_exact_at(&mut header, 0)?;
    let name_size = word(&header, 4) as usize;
    let count = word(&header, 8) as usize;
    let (descriptors, data) = (word(&header, 16), word(&header, 20));
    let mut table = vec![0; (DESC + name_size) * count];
    stats.read_exact_at(&mut table, descriptors.into())?;
    let mut counters = Vec::new();
    for name in KVM {
        let found = table.chunks(DESC + name_size).find(|desc| {
            let named = desc[DESC..].split(|&b| b == 0).next().unwrap();
            named == name.as_bytes()
        });
        let Some(desc) = found else { continue };
        let mut value = [0; 8];
        stats.read_exact_at(&mut value, u64::from(data) + u64::from(word(desc, OFFSET)))?;
        counters.push((name, u64::from_le_bytes(value)));
    }
    Ok(counters)
}
