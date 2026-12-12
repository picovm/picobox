//! The VMM, as the kernel sees it: requests through IO_BUF and CALL (see
//! kernook-abi), output, stdin, the end of the run, and the kernel's own
//! log and panics.

use crate::frame;
use crate::{Global, Result, log, phys, time};
use alloc::collections::{BTreeSet, VecDeque};
use alloc::string::String;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::slice;
use kernook_abi::{
    ANSWER_HEAD, Answer, EXIT, IO_BUF_SIZE, LOG, READ, REQUEST_HEAD, Request, WRITE,
};

/// The program's end, `code` its exit status: like Linux, only the low 8
/// bits count.
pub fn exit(code: u64) -> ! {
    end((code & 0xff) as u32)
}

/// The run's end (EXIT, with the exit code or EXIT_PANIC): the VMM stops
/// the VM, so this never returns.
fn end(how: u32) -> ! {
    let _ = call(EXIT, how, &[]);
    loop {
        core::hint::spin_loop();
    }
}

/// A request to the VMM (see kernook-abi): one VM exit. The result, and
/// the answer's data, in IO_BUF until the next request.
pub fn call(op: u32, handle: u32, data: &[&[u8]]) -> (Result<usize>, &'static [u8]) {
    let buf = unsafe { slice::from_raw_parts_mut(phys(kernook_abi::IO_BUF), IO_BUF_SIZE) };
    kernook_abi::write_head(buf, Request { op, handle });
    let mut len = REQUEST_HEAD;
    for d in data {
        buf[len..len + d.len()].copy_from_slice(d);
        len += d.len();
    }
    // Not `nomem`: the VMM reads the request and writes the answer.
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") kernook_abi::CALL, in("eax") len as u32,
            options(nostack, preserves_flags));
    }
    let answer: Answer = kernook_abi::read_head(buf);
    time::catch_up_boot_time(answer.time);
    let result = match answer.result {
        ..0 => Err(-answer.result as u32),
        n => Ok(n as usize),
    };
    (result, &buf[ANSWER_HEAD..])
}

/// Bytes to the host with nothing to answer (WRITE to STDOUT, STDERR, or
/// LOG; RELEASE), a VM exit per IO_BUF full.
pub fn out(op: u32, handle: u32, bytes: &[u8]) {
    for chunk in bytes.chunks(IO_BUF_SIZE - REQUEST_HEAD) {
        let _ = call(op, handle, &[chunk]);
    }
}

/// Stdin read from the host and not yet taken: a shell's `read` takes a
/// byte at a time (it must not take past the line), and a read of the host
/// each cost 17 µs a byte of a live environment's command.
static AHEAD: Global<VecDeque<u8>> = Global::new(VecDeque::new());

/// Read stdin into `buf`, waiting for it: 0 at its end. The whole VM waits,
/// so nothing else runs meanwhile, and the run doesn't depend on timing.
pub fn stdin_read(buf: &mut [u8]) -> usize {
    let ahead = AHEAD.get();
    if ahead.is_empty() {
        // The program waits for input (a live environment, for its next
        // command): a time to give memory back, at no cost to running.
        frame::give_back();
        let max = IO_BUF_SIZE - ANSWER_HEAD;
        let (n, data) = call(READ, 0, &[&(max as u32).to_le_bytes()]);
        ahead.extend(&data[..n.unwrap()]);
    }
    let n = buf.len().min(ahead.len());
    buf.iter_mut().zip(ahead.drain(..n)).for_each(|(to, from)| *to = from);
    n
}

/// Whether the kernel sends its log: only when the host reads it (the
/// boot block's `log`), so a run nobody watches spends nothing on it.
pub static LOGGING: Global<bool> = Global::new(false);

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
        out(WRITE, LOG, s.as_bytes());
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    log!("kernel {info}");
    end(kernook_abi::EXIT_PANIC)
}
