//! The VMM, as the kernel sees it: requests through IO_BUF and CALL (see
//! worldline-abi), output, stdin, the end of the run, and the kernel's own
//! log and panics.

use crate::mm::frame;
use crate::{Global, Result, log, phys, time};
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::slice;
use worldline_abi::{ANSWER_HEAD, EXIT, IO_BUF_SIZE, LOG, READ, REQUEST_HEAD, WRITE};

/// The program's end, `code` its exit status: like Linux, only the low 8
/// bits count.
pub fn exit(code: u64) -> ! {
    let _ = call(EXIT, (code & 0xff) as u32, &[]);
    unreachable_vm_stopped()
}

/// A request to the VMM (see worldline-abi): one VM exit. The result, and
/// the answer's data, in IO_BUF until the next request.
pub fn call(op: u32, handle: u32, data: &[&[u8]]) -> (Result<usize>, &'static [u8]) {
    let buf = unsafe { slice::from_raw_parts_mut(phys(worldline_abi::IO_BUF), IO_BUF_SIZE) };
    buf[..4].copy_from_slice(&op.to_le_bytes());
    buf[4..8].copy_from_slice(&handle.to_le_bytes());
    let mut len = REQUEST_HEAD;
    for d in data {
        buf[len..len + d.len()].copy_from_slice(d);
        len += d.len();
    }
    unsafe { phys(worldline_abi::CALL).cast::<u64>().write_volatile(len as u64) };
    let result = i64::from_le_bytes(buf[..8].try_into().unwrap());
    time::sync(u64::from_le_bytes(buf[8..16].try_into().unwrap()));
    let result = match result {
        ..0 => Err(-result as u32),
        n => Ok(n as usize),
    };
    (result, &buf[ANSWER_HEAD..])
}

/// Output to `stream` (STDOUT, STDERR, or LOG), a VM exit per IO_BUF full.
pub fn out(stream: u32, bytes: &[u8]) {
    for chunk in bytes.chunks(IO_BUF_SIZE - REQUEST_HEAD) {
        let _ = call(WRITE, stream, &[chunk]); // nothing to answer
    }
}

/// Read stdin into `buf`, waiting for it: 0 at its end. The whole VM waits,
/// so nothing else runs meanwhile, and the run doesn't depend on timing.
pub fn stdin_read(buf: &mut [u8]) -> usize {
    // The program waits for input (a live environment, for its next
    // command): a time to give memory back, at no cost to running.
    frame::give_back();
    let max = buf.len().min(IO_BUF_SIZE - ANSWER_HEAD);
    let (n, data) = call(READ, 0, &[&(max as u32).to_le_bytes()]);
    let n = n.unwrap_or(0).min(max);
    buf[..n].copy_from_slice(&data[..n]);
    n
}

/// After EXIT the VMM stops the VM; this never runs.
fn unreachable_vm_stopped() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Something a program asked for that isn't there (a syscall, a path under
/// /proc or /sys, control messages), logged the first time only: a run's
/// log says what to add next.
pub fn missing(what: alloc::string::String) {
    static SEEN: Global<alloc::collections::BTreeSet<alloc::string::String>> =
        Global::new(alloc::collections::BTreeSet::new());
    if !SEEN.get().contains(&what) {
        log!("missing {what}");
        SEEN.get().insert(what);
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
    let _ = call(EXIT, worldline_abi::EXIT_PANIC, &[]);
    unreachable_vm_stopped()
}
