//! The VMM, as the kernel sees it: its calls through the call area (`CallArea`)
//! and HYPERCALL_PORT (see picobox-abi), output, the end of the run, and the
//! kernel's own log and panics. The network's calls are inet.rs's.

use crate::{OneCpu, Result, Unchecked, arch, time};
use alloc::vec::Vec;
use core::fmt::{self, Write};
use core::{cell::Cell, panic::PanicInfo};
use picobox_abi::{
    CallArea, Channel, HYPERCALL_AREA, Hypercall, MAX_SEND, RESPONSE_HEAD, Response,
};

// ## The log macros (main.rs declares this module first, so every file has them)

/// Kernel messages, which are not program output.
macro_rules! log {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        if $crate::hypercall::CALLS.logging.get() {
            let _ = writeln!($crate::hypercall::LogWriter, $($arg)*);
        }
    }};
}

/// `hypercall::missing`, formatting its line; given an errno first, what a
/// call that isn't supported fails with, once the line is logged.
macro_rules! missing {
    ($what:literal $($rest:tt)*) => {
        $crate::hypercall::missing(format_args!($what $($rest)*))
    };
    ($errno:expr, $($what:tt)*) => {{
        $crate::hypercall::missing(format_args!($($what)*));
        $errno
    }};
}

// ## The calls

/// The kernel's side of the hypercall: what it keeps between calls.
pub struct Calls {
    /// A POLL's pairs, built here and then copied into the request. The
    /// vector is kept between calls, so a POLL takes nothing from the heap
    /// once it has room for its pairs.
    pairs: Unchecked<Vec<[u8; 8]>> = Unchecked::new(Vec::new()),
    /// Whether the kernel logs (the boot block's `console`).
    pub logging: Cell<bool> = Cell::new(false),
    /// The hashes of what `missing` has logged. It is a table rather than a
    /// set of strings, so the log takes nothing from the heap and a run is
    /// the same at any log level. Two lines with one hash mean that one of
    /// them is not logged; a line not in the table once it is full is logged
    /// each time it comes (repeats rather than silence). Nothing else
    /// depends on it.
    logged: [Cell<u64>; 256] = [const { Cell::new(0) }; 256],
}

pub static CALLS: OneCpu<Calls> = OneCpu(Calls { .. });

/// Make a call (docs/vmm.md's table), which is one VM exit. Returns the
/// result and the response's data, which stays in `CallArea::response`
/// until the next call. The wall clock catches up to the host's time that
/// the response brings.
pub fn call(call: &Hypercall) -> (Result<usize>, &'static [u8]) {
    // SAFETY: the call area holds a `CallArea` (picobox-abi asserts it fits),
    // in the direct map, used only here; the response returned is read
    // before the next call (`absorbing` logs its fault late for that).
    let shared = unsafe { &mut *arch::phys(HYPERCALL_AREA.0).cast::<CallArea>() };
    let len = call.encode(&mut shared.request);
    // SAFETY: the VMM handles the port's exit before the guest goes on,
    // touching only the call area. Not `nomem`: it reads the request and
    // writes the response.
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") picobox_abi::HYPERCALL_PORT, in("eax") len as u32,
            options(nostack, preserves_flags));
    }
    let Response { result, time: now, .. } = Response::read(&shared.response);
    if let Hypercall::Poll { .. } = call {
        // Its result is how long the host waited: that time passes first,
        // so the wall clock catches up to the host's time at the end.
        time::jump_to(time::now() + result as u64);
    }
    time::catch_up_boot_time(now);
    let result = if result < 0 { Err(-result as u32) } else { Ok(result as usize) };
    (result, &shared.response[RESPONSE_HEAD..])
}

/// The boot block, as the VMM wrote it in the call area. It is read before
/// the first call, which writes over it. No call comes before the heap is
/// set up, nor before logging is on, so no line logged meanwhile can reach
/// it.
pub fn boot_block() -> &'static [u8] {
    let (start, end) = HYPERCALL_AREA;
    // SAFETY: the call area is the kernel's part of guest memory, in the
    // direct map; the VMM wrote it, and nothing else writes it before the
    // first call.
    unsafe { core::slice::from_raw_parts(arch::phys(start), (end - start) as usize) }
}

/// Ask the VMM to wait until one of `channels` is ready, or `timeout` ns
/// pass (guest time advances by however long the wait took). Each item is
/// a channel, listed once, and the events it awaits (POLL* and EDGE).
///
/// Returns what each channel is ready for, in the same order, as
/// little-endian u32s. An error or a hangup counts as ready for whatever
/// was awaited, so whoever reads or writes finds it. The words are read in
/// place in the call area, returned as a slice so the caller may still
/// write to what `channels` borrowed.
pub fn poll(timeout: u64, channels: impl Iterator<Item = (u32, u32)>) -> &'static [[u8; 4]] {
    let pairs = CALLS.pairs.get();
    pairs.clear();
    pairs.extend(channels.map(picobox_abi::pair));
    let (_, response) = call(&Hypercall::Poll { channels: pairs, timeout });
    let (words, _) = response.as_chunks::<4>();
    &words[..pairs.len()]
}

/// Send all of `bytes` on CONTROL, STDOUT, STDERR, or CONSOLE, one SEND
/// per request area's worth.
pub fn output(channel: Channel, bytes: &[u8]) {
    for bytes in bytes.chunks(MAX_SEND) {
        let _ = call(&Hypercall::Send { channel, to: None, bytes });
    }
}

// ## The end of the run

/// The program's end, `code` its exit status: like Linux, only the low 8
/// bits count.
pub fn exit(code: u64) -> ! {
    end(code & 0xff)
}

/// The run's end, a program's or a panic's (`KERNEL_PANIC`): a halt with
/// `code` in rax, which the VMM ends the VM at, so this never returns.
fn end(code: u64) -> ! {
    loop {
        // SAFETY: with no interrupts, a halt is a VM exit to the VMM,
        // which reads rax and touches nothing of ours.
        unsafe { core::arch::asm!("hlt", in("rax") code, options(nomem, nostack)) };
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    log!("kernel {info}");
    end(picobox_abi::KERNEL_PANIC)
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
/// /proc or /sys, a flag; see kernel.md). It is logged only the first time,
/// so a run's log says what to add next.
pub fn missing(what: fmt::Arguments) {
    if !CALLS.logging.get() {
        return;
    }
    let mut hash = Hash(0xcbf2_9ce4_8422_2325);
    let _ = hash.write_fmt(what);
    let hash = hash.0 | 1; // an empty slot is 0
    let slot = CALLS.logged.iter().find(|s| s.get() == 0 || s.get() == hash);
    if slot.is_none_or(|slot| slot.replace(hash) != hash) {
        log!("missing {what}");
    }
}

pub struct LogWriter;

impl Write for LogWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        output(Channel::CONSOLE, s.as_bytes());
        Ok(())
    }
}
