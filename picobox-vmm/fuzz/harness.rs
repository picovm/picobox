//! Bytes as all a guest hands the VMM, with no KVM, for fuzzing (the
//! fuzz target `calls` beside it) and replaying what it found
//! (picobox-runtime/tests/calls.rs's `found_by_fuzzing`): whatever the guest
//! does, the VMM and a live host (`picobox_runtime::live`) respond or refuse it
//! (`Exit::Violation`), never a panic or the host's error. Its `take` and `word`
//! read the fuzz target `vmm`'s bytes too.

use picobox_abi::*;
// Fuzz the live responder without building the runtime's bare-metal artifacts.
#[cfg(not(test))]
#[allow(dead_code)] // The fake stdin never blocks, so it does not use Input::NoneYet.
#[path = "../../picobox-runtime/src/live.rs"]
mod live;
use live::{HostIo, Input, Live};
#[cfg(test)]
use picobox_runtime::live;
use picobox_vmm::{Memory, Mmap, RunOutcome, hypercall};
use std::io::{self, Write};
use std::mem::offset_of;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::sync::OnceLock;

/// Stdin: a few bytes a read, every third read none, stopping the VM.
struct Stdin(usize);

impl HostIo for Stdin {
    fn output(&mut self, _: Channel, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Input> {
        self.0 += 1;
        if self.0.is_multiple_of(3) {
            return Ok(Input::Pause);
        }
        let n = buf.len().min(3);
        buf[..n].fill(7);
        Ok(Input::Read(n))
    }
}

/// A TCP listener and a UDP socket on one loopback port: where every
/// sockaddr the guest gives goes, so nothing dials out. Another port if
/// another process's UDP socket has the listener's. The first call raises
/// the process's fd limit, so a test that lowers the limit calls this first.
pub fn peers() -> &'static (TcpListener, UdpSocket, u16) {
    static PEERS: OnceLock<(TcpListener, UdpSocket, u16)> = OnceLock::new();
    PEERS.get_or_init(|| {
        // The soft fd limit at the hard one, as `pbox` raises it: a POLL's
        // pollfds past it are the host's error (live.rs's `poll`).
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        limit.rlim_cur = limit.rlim_max;
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
        loop {
            let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = tcp.local_addr().unwrap().port();
            let Ok(udp) = UdpSocket::bind(("127.0.0.1", port)) else { continue };
            tcp.set_nonblocking(true).unwrap();
            return (tcp, udp, port);
        }
    })
}

/// Guest RAM's size, past the kernel's part (with the call area), then a
/// page no one may touch: a write past RAM faults.
const RAM_LEN: usize = 2 << 20;

/// `bytes` as one VM's steps, each a hypercall a guest chooses, after a
/// byte that starts it (any: the found inputs begin each step with one):
/// its port write (a length byte, below 9, and those bytes), then bytes
/// written at the request area (a u16 length, and those bytes; the rest of
/// the area as the last step left it). The VM ends at its first exit; a
/// stop is gone on from, as `Vm::run` does; an error is the host's, a bug.
pub fn steps(mut bytes: &[u8]) {
    let (tcp, _, peer) = peers();
    // Connections accepted before are bytes to read, then the end.
    while let Ok((mut peer, _)) = tcp.accept() {
        let _ = peer.write_all(&[7; 100]);
    }
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    let private = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
    let map =
        Mmap::new(RAM_START as usize + RAM_LEN + PAGE_SIZE as usize, rw, private, -1).unwrap();
    // No image: a page reserved where it would be.
    let no_image = Mmap::new(PAGE_SIZE as usize, libc::PROT_NONE, private, -1).unwrap();
    let mut memory = Memory::from_map(map, RAM_LEN as u64, no_image);
    let guard = memory.guest_bytes_mut().as_mut_ptr_range().end;
    assert_eq!(unsafe { libc::mprotect(guard.cast(), PAGE_SIZE as usize, libc::PROT_NONE) }, 0);
    let mut host = Live::new(Stdin(0));
    while let [_] = take(&mut bytes, 1) {
        let port_len = take(&mut bytes, 1).first().map_or(0, |n| *n as usize % 9);
        let port = take(&mut bytes, port_len).to_vec();
        let written = u16::from_le_bytes(word(&mut bytes)) as usize;
        let written = take(&mut bytes, written);
        let area = HYPERCALL_AREA.0 as usize;
        let buf = &mut memory.guest_bytes_mut()[area..][..size_of::<CallArea>()];
        buf[..written.len()].copy_from_slice(written);
        let Request { op, flags, .. } = Request::read(buf);
        let data = &mut buf[REQUEST_HEAD..];
        // A sockaddr is the peers' (v4-mapped for IPv6), of the guest's
        // family (an internet one's bytes as `sockaddr` writes them: decode
        // takes no other). A POLL waits a millisecond at most: one with no
        // deadline (FOREVER) would block the fuzzer for good.
        if op == DIAL || (op == SEND && flags != 0) {
            let v4 = Ipv4Addr::LOCALHOST;
            let at = match u16::from_le_bytes([data[0], data[1]]) as i32 {
                libc::AF_INET6 => (v4.to_ipv6_mapped(), *peer).into(),
                _ => (v4, *peer).into(),
            };
            let (at, len) = sockaddr(at);
            data[..len].copy_from_slice(&at[..len]);
        }
        if op == POLL {
            let timeout = u64::from_le_bytes(data[..8].try_into().unwrap());
            data[..8].copy_from_slice(&(timeout % 1_000_000).to_le_bytes());
        }
        // A stop comes after a response: the VM goes on as from any.
        match hypercall(&mut memory, &mut host, &port) {
            Ok(
                None
                | Some(RunOutcome::Paused | RunOutcome::Debug { .. } | RunOutcome::Interrupted),
            ) => {}
            Ok(Some(RunOutcome::Exited(_))) => return,
            Err(e) => panic!("the host's error, not the guest's: {e}"),
        }
        let response = area + offset_of!(CallArea, response);
        let Response { result, .. } = Response::read(&memory.guest_bytes_mut()[response..]);
        assert!(result >= -4095, "{result}");
    }
}

/// The next `n` of `bytes`, or as many as are left.
pub fn take<'a>(bytes: &mut &'a [u8], n: usize) -> &'a [u8] {
    let (taken, rest) = bytes.split_at(n.min(bytes.len()));
    *bytes = rest;
    taken
}

/// The next `N` of `bytes`, zeros past their end.
pub fn word<const N: usize>(bytes: &mut &[u8]) -> [u8; N] {
    let mut word = [0; N];
    let taken = take(bytes, N);
    word[..taken.len()].copy_from_slice(taken);
    word
}
