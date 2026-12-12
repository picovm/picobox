//! A run's counts, from the host alone (`pbox run --stat`, `pbox replay
//! --stat`, and a command's counts alone, `pbox exec --stat`'s, its
//! server's; docs/running.md, "A run's counts"): the guest's instructions and
//! branches (`trace::timed_counter` on the vCPU's thread), and when the run
//! started, made its VM, first wrote to stdout, and ended. Nothing is read
//! from guest memory and the guest runs the same: the counters are opened
//! only under `--stat` (the group's two opens, about 60 us, are some 3%
//! of a cold start).

use crate::trace::{self, TimedCounter};
use picobox_abi::*;
use picobox_vmm::{Responder, Then};
use std::io::{self, Write};
use std::time::Instant;

/// How `--stat` prints its fields: a line each, the value then the name
/// (as `perf stat`), or the same as one JSON line (`--stat=json`).
#[derive(Clone, Copy)]
pub enum Form {
    Lines,
    Json,
}

/// What a responder saw of the guest's calls (`Counting`): the responses (a
/// journal's events), and when the guest first wrote to stdout.
#[derive(Default)]
pub struct Calls {
    first_output: Option<Instant>,
    pub(crate) responses: u64,
}

/// `host`, its calls counted in `calls` (`run_with`'s).
pub(crate) struct Counting<'a> {
    pub(crate) host: &'a mut dyn Responder,
    pub(crate) calls: Calls,
}

impl Responder for Counting<'_> {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        if channel == Channel::STDOUT {
            self.calls.first_output.get_or_insert_with(Instant::now);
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

/// A counted run's or command's guest counts (`trace::TimedCounter`'s).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Counts {
    pub instructions: Count,
    pub branches: Count,
}

impl Counts {
    /// What `counter` (a `timed_counter`, if this host has one) counted.
    pub fn read(counter: &Option<TimedCounter>) -> Counts {
        let unavailable = Counts { instructions: Count::Unavailable, branches: Count::Unavailable };
        let read = counter.as_ref().and_then(|counter| trace::timed_count(counter).ok());
        read.unwrap_or(unavailable)
    }
}

/// `fields` to stderr in `form`, after a run or a command (`pbox exec
/// --stat`).
pub fn print(form: Form, fields: &[(&'static str, Count)]) -> io::Result<()> {
    let text = match form {
        Form::Lines => {
            let line = |(name, count): &(&'static str, Count)| match count {
                Count::Counted(value) => format!("{value:>16}  {name}\n"),
                Count::Unavailable => format!("{:>16}  {name}\n", "unavailable"),
                Count::Multiplexed => format!("{:>16}  {name}\n", "multiplexed"),
            };
            format!("pbox stat:\n{}", fields.iter().map(line).collect::<String>())
        }
        Form::Json => {
            let pair = |(name, count): &(&'static str, Count)| match count {
                Count::Counted(value) => format!("\"{name}\":{value}"),
                _ => format!("\"{name}\":null"),
            };
            format!("{{{}}}\n", fields.iter().map(pair).collect::<Vec<_>>().join(","))
        }
    };
    io::stderr().write_all(text.as_bytes())
}

/// A run being counted (`--stat`): since `started`, its guest
/// instructions and branches by the counter, if this host has one.
pub struct Stat {
    form: Form,
    started: Instant,
    /// When the VM was made (before its counter is opened).
    made: Instant,
    counter: Option<TimedCounter>,
}

impl Stat {
    /// Count the run from now on (this thread runs it), its wall time
    /// from `started`. A host with no counter (`kernel.perf_event_paranoid`
    /// above 1, no PMU, a container without perf events) runs it the same.
    pub fn start(form: Form, started: Instant) -> Stat {
        let made = Instant::now();
        let counter = trace::timed_counter().ok();
        Stat { form, started, made, counter }
    }

    /// The run is over: its fields to stderr, from `calls` (`Counting`'s).
    /// A count that can't be read is unavailable (as is one that shared
    /// the PMU): the run's exit stays the guest's.
    pub fn print(self, calls: &Calls) -> io::Result<()> {
        print(self.form, &self.fields(calls))
    }

    /// The fields, in their order: why there is no value where there is
    /// none (a guest counter this host lacks, or one that shared the PMU).
    fn fields(&self, calls: &Calls) -> Vec<(&'static str, Count)> {
        let counts = Counts::read(&self.counter);
        let mut fields = vec![
            ("instructions", counts.instructions),
            ("wall_us", Count::Counted(self.started.elapsed().as_micros() as u64)),
            ("started_unix_us", Count::Counted(started_unix_us(self.started))),
            ("vm_us", Count::Counted((self.made - self.started).as_micros() as u64)),
        ];
        // Left out if the guest wrote none.
        if let Some(first) = calls.first_output {
            let us = (first - self.started).as_micros() as u64;
            fields.push(("first_output_us", Count::Counted(us)));
        }
        fields.push(("branches", counts.branches));
        fields
    }
}
