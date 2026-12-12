//! The VMM, as the kernel sees it: its calls through the call area (`Shared`)
//! and HYPERCALL_PORT (see kernook-abi), output, stdin, the end of the run, and the
//! kernel's own log and panics. The network's calls are net.rs's.

use crate::{Global, Result, frame, net, phys, sched};
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use kernook_abi::{HYPERCALL_AREA, Hypercall, MAX_READ, MAX_WRITE, RESPONSE_HEAD, Response};
use kernook_abi::{STDIN, Shared, Stream};
use linux_raw_sys::errno::EAGAIN;
use linux_raw_sys::general::POLLIN;

// ## The calls

/// The kernel's side of the port: what it keeps between calls.
pub struct Port {
    /// A POLL's pairs, built here and copied into the request: kept, so a
    /// POLL takes nothing from the heap once it has room for its pairs.
    interests: Vec<[u8; 8]> = Vec::new(),
    /// Stdin that came and isn't read yet: a shell's `read` takes a byte
    /// at a time (it must not take past the line), and a READ on STDIN each
    /// cost 17 µs a byte of a live environment's command.
    stdin_ahead: VecDeque<u8> = VecDeque::new(),
    /// Whether the kernel logs (the boot block's `log`).
    pub logging: bool = false,
    /// The hashes of what `missing` has logged: a table, not a set of
    /// strings, so the log takes nothing from the heap and a run is the
    /// same at any log level. Two lines with one hash mean a line that is
    /// not logged; one not in the table once it is full is logged each
    /// time it comes (repeats, not silence); nothing else depends on it.
    logged: [u64; 256] = [0; 256],
}

pub static PORT: Global<Port> = Global::new(Port { .. });

/// Whether the kernel logs (`Port.logging`).
pub fn logging() -> bool {
    PORT.get().logging
}

/// A call (docs/vmm.md's table): one VM exit. The result, and the response's
/// data, in `Shared::response` until the next call; the wall clock catches
/// up to the host's time the response brings.
pub fn call(call: &Hypercall) -> (Result<usize>, &'static [u8]) {
    // SAFETY: the call area holds a `Shared` (kernook-abi asserts it fits),
    // in the direct map, used only here; the response returned is read
    // before the next call (`absorbing` logs its fault late for that).
    let shared = unsafe { &mut *phys(HYPERCALL_AREA.0).cast::<Shared>() };
    let len = call.encode(&mut shared.request);
    // SAFETY: the VMM handles the port's exit before the guest goes on,
    // touching only the call area. Not `nomem`: it reads the request and
    // writes the response.
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") kernook_abi::HYPERCALL_PORT, in("eax") len as u32,
            options(nostack, preserves_flags));
    }
    let Response { result, time: now, .. } = Response::read(&shared.response);
    if let Hypercall::Poll { .. } = call {
        // Its result is how long the host waited: that time passes first,
        // so the wall clock catches up to the host's time at the end.
        sched::jump_to(sched::monotonic() + result as u64);
    }
    sched::catch_up_boot_time(now);
    let result = if result < 0 { Err(-result as u32) } else { Ok(result as usize) };
    (result, &shared.response[RESPONSE_HEAD..])
}

/// The boot block, as the VMM wrote it in the call area: read before
/// the first call, which writes over it (none before the heap, nor
/// before the log is on: no line logged meanwhile can reach it).
pub fn boot_block() -> &'static [u8] {
    let (start, end) = HYPERCALL_AREA;
    // SAFETY: the call area is RAM in the direct map, which the VMM wrote
    // and nothing else writes before the first call.
    unsafe { core::slice::from_raw_parts(phys(start), (end - start) as usize) }
}

/// Ask the VMM to wait, up to `timeout` ns (time passing as long as that
/// took), until one of `channels` (each a channel, listed once, and the
/// events awaited: POLL*, and EDGE) is ready: what each is ready for (an
/// error or a hangup counts as what it awaits, for whoever reads or writes
/// to find), in their order: little-endian u32s, the response in place (a
/// slice, so the caller may write to what `channels` borrowed); and the ns
/// that passed, short of `timeout` with none ready if the host wants memory
/// back (its policy weighs `free_frames`, `frame::freed`).
pub fn wait(timeout: u64, channels: impl Iterator<Item = (u32, u32)>) -> (u64, &'static [[u8; 4]]) {
    let interests = &mut PORT.get().interests;
    interests.clear();
    interests.extend(channels.map(kernook_abi::pair));
    let free_frames = frame::freed() as u32;
    let (waited, response) = call(&Hypercall::Poll { timeout, free_frames, interests });
    (waited.unwrap() as u64, &response.as_chunks::<4>().0[..interests.len()])
}

/// Bytes out on STDOUT, STDERR, or LOG, all taken, a WRITE per
/// request area full.
pub fn output(stream: Stream, bytes: &[u8]) {
    for bytes in bytes.chunks(MAX_WRITE) {
        let _ = call(&Hypercall::WriteOutput { stream, bytes });
    }
}

/// Give the host back free 2 MiB pages (their addresses).
pub fn give_back(pages: &[[u8; 8]]) {
    for pages in pages.chunks(MAX_WRITE / 8) {
        let _ = call(&Hypercall::Release { pages });
    }
}

// ## Stdin

/// Read stdin into `buf`: 0 at its end. With nothing ahead, the READ on STDIN
/// finds none yet (-EAGAIN) and the thread waits as a host socket's reader
/// does, the idle wait's POLL awaiting STDIN (`net::wait`), other threads
/// running meanwhile. O_NONBLOCK is ignored: a poll says stdin is always
/// readable, so a non-blocking reader would spin.
pub fn stdin_read(buf: &mut [u8]) -> Result<usize> {
    let ahead = &mut PORT.get().stdin_ahead;
    if ahead.is_empty() {
        let (n, data) = call(&Hypercall::ReadStdin { most: MAX_READ });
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

/// Drop the stdin read ahead: a served command's that it never read.
pub fn drop_stdin_ahead() {
    PORT.get().stdin_ahead.clear();
}

// ## The end of the run

/// The program's end, `code` its exit status: like Linux, only the low 8
/// bits count.
pub fn exit(code: u64) -> ! {
    end(Hypercall::Exit { code: code as u8 })
}

/// The run's end (EXIT, a program's or a panic's): the VMM stops the VM, so this never
/// returns.
fn end(how: Hypercall) -> ! {
    let _ = call(&how);
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    log!("kernel {info}");
    end(Hypercall::Panic)
}

// ## The log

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

/// Something a program asked for that isn't there (a syscall, a path under
/// /proc or /sys, a flag; see kernel.md), logged the first time only: a
/// run's log says what to add next.
pub fn missing(what: fmt::Arguments) {
    let Port { logging, logged, .. } = PORT.get();
    if !*logging {
        return;
    }
    let mut hash = Hash(0xcbf2_9ce4_8422_2325);
    let _ = hash.write_fmt(what);
    let hash = hash.0 | 1; // an empty slot is 0
    let slot = logged.iter_mut().find(|s| **s == 0 || **s == hash);
    if slot.is_none_or(|slot| core::mem::replace(slot, hash) != hash) {
        log!("missing {what}");
    }
}

pub struct LogWriter;

impl Write for LogWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        output(Stream::Log, s.as_bytes());
        Ok(())
    }
}
