//! Bytes as all a guest hands the VMM, with no KVM, for fuzzing (the
//! fuzz target, kernook-vmm/fuzz) and replaying what it found (calls.rs's
//! `found_by_fuzzing`): whatever the guest does, the VMM and a live host
//! (`crate::respond`, the host's, which the fuzz target includes by path)
//! respond or refuse it (`Exit::Refused`), never a panic or the host's
//! error.

use crate::respond::{Live, Source};
use kernook_abi::*;
use kernook_vmm::{GATEWAY, Mmap, Ran, hypercall};
use std::io::{self, Write};
use std::mem::offset_of;
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, UdpSocket};
use std::sync::OnceLock;

/// Stdin: a few bytes a read, every third read none, stopping the VM.
struct Stdin(usize);

impl Source for Stdin {
    fn output(&mut self, _: Stream, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        self.0 += 1;
        if self.0.is_multiple_of(3) {
            return Ok(None);
        }
        let n = buf.len().min(3);
        buf[..n].fill(7);
        Ok(Some(n))
    }
}

/// A TCP listener and a UDP socket on one loopback port: where every
/// sockaddr the guest gives goes, so nothing dials out. Another port if
/// another process's UDP socket has the listener's (2 of 5,377 runs beside
/// a loop of tests, 2026-11-14).
fn peers() -> &'static (TcpListener, UdpSocket, u16) {
    static PEERS: OnceLock<(TcpListener, UdpSocket, u16)> = OnceLock::new();
    PEERS.get_or_init(|| {
        loop {
            let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = tcp.local_addr().unwrap().port();
            let Ok(udp) = UdpSocket::bind(("127.0.0.1", port)) else { continue };
            tcp.set_nonblocking(true).unwrap();
            return (tcp, udp, port);
        }
    })
}

/// Guest RAM: enough for the call area, then a page no one may touch,
/// where the image would start: a write past RAM faults.
const RAM: usize = 2 << 20;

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
    let (rw, private) =
        (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS);
    let mut memory = Mmap::new(RAM + PAGE_SIZE as usize, rw, private, -1).unwrap();
    let guard = memory.ram_mut(RAM).as_mut_ptr_range().end;
    assert_eq!(unsafe { libc::mprotect(guard.cast(), PAGE_SIZE as usize, libc::PROT_NONE) }, 0);
    let mut host = Live::new(Stdin(0));
    // Giving back within a WAIT's millisecond (below), so it is reached.
    host.give_back = std::time::Duration::from_micros(500);
    while let [_] = take(&mut bytes, 1) {
        let port_len = take(&mut bytes, 1).first().map_or(0, |n| *n as usize % 9);
        let port = take(&mut bytes, port_len).to_vec();
        let written = u16::from_le_bytes(word(&mut bytes)) as usize;
        let written = take(&mut bytes, written);
        let area = HYPERCALL_AREA.0 as usize;
        let buf = &mut memory.ram_mut(RAM)[area..][..size_of::<Shared>()];
        buf[..written.len()].copy_from_slice(written);
        // SAFETY: a Request is integers alone.
        let Request { op, .. } = unsafe { read_head(buf) };
        let data = &mut buf[REQUEST_HEAD..];
        // A sockaddr is the peers' port at the gateway (v4-mapped for
        // IPv6), so the host's loopback, of the guest's family (an internet
        // one's bytes as `sockaddr` writes them: decode takes no other);
        // about one in eight (by its port's first byte) at an address
        // `outside` refuses instead, so the refusal is fuzzed too. A WAIT
        // waits a millisecond at most: one with no deadline (FOREVER) would
        // block the fuzzer for good.
        if matches!(op, CONNECT | CONNECT_STATUS | SEND_TO) {
            let refused = data[2] % 8 == 0;
            let metadata = Ipv4Addr::new(169, 254, 169, 254);
            let v4 = if !refused {
                GATEWAY
            } else if data[3] % 2 == 0 {
                Ipv4Addr::LOCALHOST
            } else {
                metadata
            };
            let v6 = if refused { Ipv6Addr::LOCALHOST } else { GATEWAY.to_ipv6_mapped() };
            let at = match u16::from_le_bytes([data[0], data[1]]) as i32 {
                libc::AF_INET6 => (v6, *peer).into(),
                _ => (v4, *peer).into(),
            };
            let at = sockaddr(at);
            data[..at.len()].copy_from_slice(&at);
        }
        if op == WAIT {
            let timeout = u64::from_le_bytes(data[..8].try_into().unwrap());
            data[..8].copy_from_slice(&(timeout % 1_000_000).to_le_bytes());
        }
        // A stop comes after a response: the VM goes on as from any.
        match hypercall(&mut memory, RAM as u64, &mut host, &port) {
            Ok(None | Some(Ran::Stopped | Ran::Probe(_) | Ran::Signal)) => {}
            Ok(Some(Ran::Exited(_))) => return,
            Err(e) => panic!("the host's error, not the guest's: {e}"),
        }
        let response = area + offset_of!(Shared, response);
        // SAFETY: a Response is integers alone.
        let Response { result, .. } = unsafe { read_head(&memory.ram_mut(RAM)[response..]) };
        assert!(result >= -4095, "{result}");
    }
}

/// The next `n` of `bytes`, or as many as are left.
fn take<'a>(bytes: &mut &'a [u8], n: usize) -> &'a [u8] {
    let (taken, rest) = bytes.split_at(n.min(bytes.len()));
    *bytes = rest;
    taken
}

/// The next `N` of `bytes`, zeros past their end.
fn word<const N: usize>(bytes: &mut &[u8]) -> [u8; N] {
    let mut word = [0; N];
    let taken = take(bytes, N);
    word[..taken.len()].copy_from_slice(taken);
    word
}
