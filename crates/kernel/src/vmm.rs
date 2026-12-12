//! The VMM, as the kernel sees it: its five calls through HYPERCALL_BUF
//! and HYPERCALL (see kernook-abi), output, stdin, the end of the run, and
//! the kernel's own log and panics. What the network brings is
//! net/host.rs's.

use crate::{Global, frame, log, phys, time};
use alloc::collections::{BTreeSet, VecDeque};
use alloc::string::String;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::slice;
use kernook_abi::{
    Addr, Credit, DIAL, EXIT, FOREVER, HANGUP, HYPERCALL_BUF_SIZE, LOG, MESSAGE_HEAD,
    RECEIVED_HEAD, RECV, REQUEST_HEAD, Received, Request, SEND, STDIN, read_head,
};

/// The program's end, `code` its exit status: like Linux, only the low 8
/// bits count.
pub fn exit(code: u64) -> ! {
    end((code & 0xff) as u32)
}

/// The run's end (EXIT, with the exit code or EXIT_PANIC): the VMM stops
/// the VM, so this never returns.
fn end(how: u32) -> ! {
    call(EXIT, how, 0, &[]);
    loop {
        core::hint::spin_loop();
    }
}

/// A call (see kernook-abi): one VM exit. Its answer, if any, is in HYPERCALL_BUF
/// until the next call.
fn call(op: u32, channel: u32, flags: u32, data: &[&[u8]]) -> &'static [u8] {
    let buf =
        unsafe { slice::from_raw_parts_mut(phys(kernook_abi::HYPERCALL_BUF), HYPERCALL_BUF_SIZE) };
    kernook_abi::write_head(buf, Request { op, channel, flags });
    let mut len = REQUEST_HEAD;
    for d in data {
        buf[len..len + d.len()].copy_from_slice(d);
        len += d.len();
    }
    // Not `nomem`: the VMM reads the request and writes the answer.
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") kernook_abi::HYPERCALL, in("eax") len as u32,
            options(nostack, preserves_flags));
    }
    buf
}

/// The most one SEND carries.
pub const MAX_SEND: usize = HYPERCALL_BUF_SIZE - REQUEST_HEAD;

/// Bytes out on `channel`, `parts` together in one SEND (at most MAX_SEND).
pub fn send(channel: u32, parts: &[&[u8]]) {
    call(SEND, channel, 0, parts);
}

/// Bytes out on STDOUT, STDERR, or LOG, a SEND per HYPERCALL_BUF full.
pub fn out(channel: u32, bytes: &[u8]) {
    for chunk in bytes.chunks(MAX_SEND) {
        send(channel, &[chunk]);
    }
}

/// Dial `to` on `channel` (STREAM or DATAGRAM, `kind`): it goes on in the
/// background, and RECV says how it went.
pub fn dial(channel: u32, kind: u32, to: Addr) {
    call(DIAL, channel, kind, &[to.bytes()]);
}

/// Shut `how`'s directions of `channel` (SHUT_*; SHUT_RDWR: gone).
pub fn hangup(channel: u32, how: u32) {
    call(HANGUP, channel, how, &[]);
}

/// The most a RECV's message can bring.
pub const MAX_RECV: usize = HYPERCALL_BUF_SIZE - RECEIVED_HEAD - MESSAGE_HEAD;

/// What came in, up to `timeout` ns (0: only look) for `credits`, each a
/// channel and the bytes it can take; time passes by as long as the host
/// waited, and the wall clock catches up to the host's. The messages
/// (channel, kind, bytes) are in HYPERCALL_BUF: read them before the next call.
pub fn recv(
    timeout: u64,
    credits: &[Credit],
    frames: &[u8],
) -> impl Iterator<Item = (u32, u16, &'static [u8])> {
    let credits =
        unsafe { slice::from_raw_parts(credits.as_ptr().cast::<u8>(), size_of_val(credits)) };
    let count = (credits.len() / size_of::<Credit>()) as u32;
    let answer = call(RECV, 0, 0, &[&timeout.to_le_bytes(), &count.to_le_bytes(), credits, frames]);
    let Received { waited, now, .. } = read_head(answer);
    time::jump_to(time::monotonic() + waited);
    time::catch_up_boot_time(now);
    kernook_abi::messages(answer)
}

/// Give the host back free frames (their addresses, as u64s), in RECVs
/// that list no channel, which return at once.
pub fn give_back(frames: &[u8]) {
    let most = (MAX_SEND - 12) / 8 * 8; // after RECV's timeout and count
    for chunk in frames.chunks(most) {
        recv(0, &[], chunk).for_each(drop);
    }
}

/// Stdin that came and isn't read yet: a shell's `read` takes a byte at a
/// time (it must not take past the line), and a RECV each cost 17 µs a
/// byte of a live environment's command.
static AHEAD: Global<VecDeque<u8>> = Global::new(VecDeque::new());

/// Read stdin into `buf`, waiting for it: 0 at its end. The whole VM waits
/// (a RECV listing stdin alone), so nothing else runs meanwhile, a
/// background job or a timer neither, and the run doesn't depend on
/// timing.
pub fn stdin_read(buf: &mut [u8]) -> usize {
    let ahead = AHEAD.get();
    if ahead.is_empty() {
        // The program waits for input (a live environment, for its next
        // command): a time to give memory back, at no cost to running.
        frame::give_back();
        let stdin = Credit { channel: STDIN, bytes: MAX_RECV as u32 };
        recv(FOREVER, &[stdin], &[]).for_each(|(_, _, bytes)| ahead.extend(bytes));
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
