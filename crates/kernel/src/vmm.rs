//! The VMM, as the kernel sees it: its calls through HYPERCALL_BUF and
//! HYPERCALL (see kernook-abi), output, stdin, the end of the run, and the
//! kernel's own log and panics. The network's calls are net/host.rs's.

use crate::{Global, Result, frame, log, phys, time};
use alloc::collections::{BTreeSet, VecDeque};
use alloc::string::String;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::slice;
use kernook_abi::{
    ANSWER_HEAD, Answer, EXIT, FOREVER, HYPERCALL_BUF_SIZE, LOG, MAX_RECV, RECV, RELEASE,
    REQUEST_HEAD, Request, SEND, STDIN, WAIT,
};
use linux_raw_sys::general::POLLIN;

/// The program's end, `code` its exit status: like Linux, only the low 8
/// bits count.
pub fn exit(code: u64) -> ! {
    end((code & 0xff) as u32)
}

/// The run's end (EXIT, with the exit code or EXIT_PANIC): the VMM stops
/// the VM, so this never returns.
fn end(how: u32) -> ! {
    let _ = call(EXIT, 0, 0, how, &[]);
    loop {
        core::hint::spin_loop();
    }
}

/// A call (see kernook-abi): one VM exit. The result, and the answer's
/// data, in HYPERCALL_BUF until the next call; the wall clock catches up
/// to the host's time the answer brings.
pub fn call(
    op: u32,
    channel: u32,
    len: u32,
    flags: u32,
    data: &[&[u8]],
) -> (Result<usize>, &'static [u8]) {
    call_with(op, channel, len, flags, |buf| {
        let mut at = 0;
        for d in data {
            buf[at..at + d.len()].copy_from_slice(d);
            at += d.len();
        }
        at
    })
}

/// A call whose data `write` puts in place, after the head: how long.
fn call_with(
    op: u32,
    channel: u32,
    len: u32,
    flags: u32,
    write: impl FnOnce(&mut [u8]) -> usize,
) -> (Result<usize>, &'static [u8]) {
    let buf =
        unsafe { slice::from_raw_parts_mut(phys(kernook_abi::HYPERCALL_BUF), HYPERCALL_BUF_SIZE) };
    kernook_abi::write_head(buf, Request { op, channel, len, flags });
    let at = REQUEST_HEAD + write(&mut buf[REQUEST_HEAD..]);
    // Not `nomem`: the VMM reads the request and writes the answer.
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") kernook_abi::HYPERCALL, in("eax") at as u32,
            options(nostack, preserves_flags));
    }
    let Answer { result, time: now } = kernook_abi::read_head(buf);
    if op == WAIT {
        // Its result is how long the host waited: that time passes first,
        // so the wall clock catches up to the host's time at the end.
        time::jump_to(time::monotonic() + result as u64);
    }
    time::catch_up_boot_time(now);
    let result = if result < 0 { Err(-result as u32) } else { Ok(result as usize) };
    (result, &buf[ANSWER_HEAD..])
}

/// The most one SEND carries.
pub const MAX_SEND: usize = HYPERCALL_BUF_SIZE - REQUEST_HEAD;

/// Ask the VMM to wait, up to `timeout` ns (time passing as long as that
/// took), until one of `channels` (each a channel and the POLL* events
/// awaited) is ready: what each is ready for (an error or a hangup counts
/// as what it awaits, for whoever reads or writes to find), read from the
/// answer in place. A channel listed twice (two threads' waits) goes in
/// once, awaiting both's events, in the order first listed: so many
/// threads waiting on the same channels don't outgrow HYPERCALL_BUF.
pub fn wait(timeout: u64, channels: impl Iterator<Item = (u32, u32)>) -> impl Iterator<Item = u32> {
    let mut n = 0;
    let (_, answer) = call_with(WAIT, 0, 0, 0, |buf| {
        let (head, entries) = buf.split_at_mut(size_of::<u64>());
        head.copy_from_slice(&timeout.to_le_bytes());
        // Each entry a channel, then its events.
        let entries = entries.as_chunks_mut::<4>().0.as_chunks_mut::<2>().0;
        for (id, events) in channels {
            let id = id.to_le_bytes();
            match entries[..n].iter_mut().find(|[listed, _]| *listed == id) {
                Some([_, awaited]) => {
                    *awaited = (u32::from_le_bytes(*awaited) | events).to_le_bytes();
                }
                None => {
                    entries[n] = [id, events.to_le_bytes()];
                    n += 1;
                }
            }
        }
        size_of::<u64>() + n * 8
    });
    answer.as_chunks::<4>().0[..n].iter().map(|e| u32::from_le_bytes(*e))
}

/// Bytes out on STDOUT, STDERR, or LOG, all taken, a SEND per
/// HYPERCALL_BUF full.
pub fn out(channel: u32, bytes: &[u8]) {
    for chunk in bytes.chunks(MAX_SEND) {
        let _ = call(SEND, channel, 0, 0, &[chunk]);
    }
}

/// Give the host back free frames (their addresses, as u64s).
pub fn give_back(frames: &[u8]) {
    for chunk in frames.chunks(MAX_SEND / 8 * 8) {
        let _ = call(RELEASE, 0, 0, 0, &[chunk]);
    }
}

/// Stdin that came and isn't read yet: a shell's `read` takes a byte at a
/// time (it must not take past the line), and a RECV each cost 17 µs a
/// byte of a live environment's command.
static AHEAD: Global<VecDeque<u8>> = Global::new(VecDeque::new());

/// Read stdin into `buf`, waiting for it: 0 at its end. The whole VM waits
/// (a WAIT on STDIN alone, then its RECV), so nothing else runs meanwhile,
/// a background job or a timer neither, and the run doesn't depend on
/// timing.
pub fn stdin_read(buf: &mut [u8]) -> usize {
    let ahead = AHEAD.get();
    if ahead.is_empty() {
        // The program waits for input (a live environment, for its next
        // command): a time to give memory back, at no cost to running.
        frame::give_back();
        let _ = wait(FOREVER, [(STDIN, POLLIN)].into_iter());
        let (n, data) = call(RECV, STDIN, MAX_RECV as u32, 0, &[]);
        ahead.extend(&data[..n.unwrap()]);
    }
    let n = buf.len().min(ahead.len());
    crate::pipe::copy_front(ahead, &mut buf[..n]);
    ahead.drain(..n);
    n
}

/// Whether the kernel sends its log: only when the host reads it (the
/// boot block's `log`), so a run nobody watches spends nothing on it.
pub static LOGGING: Global<bool> = Global::new(false);
/// Whether the log has a line per syscall too (`--log=trace`; main.rs's
/// `trace`).
pub static TRACING: Global<bool> = Global::new(false);

/// Something a program asked for that isn't there (a syscall, a path under
/// /proc or /sys, a flag; see kernel.md), logged the first time only: a
/// run's log says what to add next.
pub fn missing(what: fmt::Arguments) {
    static SEEN: Global<BTreeSet<String>> = Global::new(BTreeSet::new());
    if *LOGGING.get() && SEEN.get().insert(alloc::format!("{what}")) {
        log!("missing {what}");
    }
}

pub struct Log;

impl Write for Log {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        out(LOG, s.as_bytes());
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    log!("kernel {info}");
    end(kernook_abi::EXIT_PANIC)
}
