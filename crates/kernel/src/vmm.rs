//! The VMM, as the kernel sees it: its calls through HYPERCALL_BUF and
//! HYPERCALL (see kernook-abi), output, stdin, the end of the run, and the
//! kernel's own log and panics. The network's calls are net.rs's.

use crate::{Global, Result, frame, log, net, phys, time};
use alloc::collections::VecDeque;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::slice;
use kernook_abi::{
    ANSWER_HEAD, Answer, EXIT, HYPERCALL_BUF_SIZE, LOG, MAX_RECV, RECV, RELEASE, REQUEST_HEAD,
    Request, SEND, STDIN, WAIT,
};
use linux_raw_sys::errno::EAGAIN;
use linux_raw_sys::general::POLLIN;

/// Stdin that came and isn't read yet: a shell's `read` takes a byte at a
/// time (it must not take past the line), and a RECV each cost 17 µs a
/// byte of a live environment's command.
static AHEAD: Global<VecDeque<u8>> = Global::new(VecDeque::new());

/// What the kernel logs (the boot block's `log`; main.rs's `trace` for
/// `Log::Trace`'s lines).
pub static LOG_LEVEL: Global<kernook_abi::Log> = Global::new(kernook_abi::Log::Off);
/// The hashes of what `missing` has logged: a table, not a set of strings,
/// so the log takes nothing from the heap and a run is the same at any log
/// level. Two lines with one hash, or a full table, mean a line that is not
/// logged; nothing else depends on it.
static SEEN: Global<[u64; 256]> = Global::new([0; 256]);

/// FNV-1a of what is written.
struct Hash(u64);

impl Write for Hash {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
        Ok(())
    }
}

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
    arg: u32,
    flags: u32,
    data: &[&[u8]],
) -> (Result<usize>, &'static [u8]) {
    call_with(op, channel, arg, flags, |buf| {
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
    arg: u32,
    flags: u32,
    write: impl FnOnce(&mut [u8]) -> usize,
) -> (Result<usize>, &'static [u8]) {
    let buf =
        unsafe { slice::from_raw_parts_mut(phys(kernook_abi::HYPERCALL_BUF), HYPERCALL_BUF_SIZE) };
    kernook_abi::write_head(buf, Request { op, channel, arg, flags });
    let at = REQUEST_HEAD + write(&mut buf[REQUEST_HEAD..]);
    // Not `nomem`: the VMM reads the request and writes the answer.
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") kernook_abi::HYPERCALL, in("eax") at as u32,
            options(nostack, preserves_flags));
    }
    let Answer { op: answered, channel: on, result, time: now } = kernook_abi::read_head(buf);
    debug_assert_eq!((answered, on), (op, channel), "an answer to another call");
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

/// The most channels one WAIT carries (8,189), after its timeout: as many
/// as can be dialed (`net.rs`'s `dial`), so a wait asks for all it awaits.
pub const WAIT_ROOM: usize = (MAX_SEND - size_of::<u64>()) / 8;

/// Ask the VMM to wait, up to `timeout` ns (time passing as long as that
/// took), until one of `channels` (each a channel, listed once, and the
/// events awaited: POLL*, and EDGE) is ready: what each is ready for (an
/// error or a hangup counts as what it awaits, for whoever reads or writes
/// to find), in their order: little-endian u32s, the answer in place (a
/// slice, so the caller may write to what `channels` borrowed).
pub fn wait(timeout: u64, channels: impl Iterator<Item = (u32, u32)>) -> &'static [[u8; 4]] {
    let mut n = 0;
    let (_, answer) = call_with(WAIT, 0, 0, 0, |buf| {
        let (head, entries) = buf.split_at_mut(size_of::<u64>());
        head.copy_from_slice(&timeout.to_le_bytes());
        // Each entry a channel, then its events.
        let entries = entries.as_chunks_mut::<4>().0.as_chunks_mut::<2>().0;
        for (id, events) in channels {
            entries[n] = [id.to_le_bytes(), events.to_le_bytes()];
            n += 1;
        }
        size_of::<u64>() + n * 8
    });
    &answer.as_chunks::<4>().0[..n]
}

/// Bytes out on STDOUT, STDERR, or LOG, all taken (their count returned),
/// a SEND per HYPERCALL_BUF full.
pub fn out(channel: u32, bytes: &[u8]) -> usize {
    for chunk in bytes.chunks(MAX_SEND) {
        let _ = call(SEND, channel, 0, 0, &[chunk]);
    }
    bytes.len()
}

/// Give the host back free frames (their addresses, as u64s).
pub fn give_back(frames: &[u8]) {
    for chunk in frames.chunks(MAX_SEND / 8 * 8) {
        let _ = call(RELEASE, 0, 0, 0, &[chunk]);
    }
}

/// Read stdin into `buf`: 0 at its end. With nothing ahead, the RECV
/// finds none yet (-EAGAIN) and the thread waits as a host socket's reader
/// does, the idle wait's WAIT awaiting STDIN (`net::wait`), other threads
/// running meanwhile. O_NONBLOCK is ignored: a poll says stdin is always
/// readable, so a non-blocking reader would spin.
pub fn stdin_read(buf: &mut [u8]) -> Result<usize> {
    let ahead = AHEAD.get();
    if ahead.is_empty() {
        // The program waits for input (a live environment's server, for
        // its next command): a time to give memory back.
        frame::give_back();
        let (n, data) = call(RECV, STDIN, MAX_RECV as u32, 0, &[]);
        if n == Err(EAGAIN) {
            net::awaits(STDIN, POLLIN);
            return Err(crate::BLOCK);
        }
        ahead.extend(&data[..n.unwrap()]);
    }
    let n = buf.len().min(ahead.len());
    crate::copy_front(ahead, &mut buf[..n]);
    ahead.drain(..n);
    Ok(n)
}

/// Something a program asked for that isn't there (a syscall, a path under
/// /proc or /sys, a flag; see kernel.md), logged the first time only: a
/// run's log says what to add next.
pub fn missing(what: fmt::Arguments) {
    if *LOG_LEVEL.get() == kernook_abi::Log::Off {
        return;
    }
    let mut hash = Hash(0xcbf2_9ce4_8422_2325);
    let _ = hash.write_fmt(what);
    let hash = hash.0 | 1; // an empty slot is 0
    let Some(slot) = SEEN.get().iter_mut().find(|s| **s == 0 || **s == hash) else { return };
    if core::mem::replace(slot, hash) != hash {
        log!("missing {what}");
    }
}

/// A trace line, in a buffer on the stack, cut if longer.
pub struct Line {
    pub buf: [u8; 160],
    pub len: usize,
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..][..n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

pub struct LogWriter;

impl Write for LogWriter {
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
