//! Bytes as a guest's calls, for fuzzing `Host::call` (the fuzz target,
//! fuzz/fuzz_targets/calls.rs) and replaying what it found (calls.rs's
//! `found_by_fuzzing`): whatever the guest asks, the call is answered or
//! ends the VM with an error, never a panic.

use kernook_abi::*;
use kernook_vmm::{Host, Net};
use std::io::{self, Write};
use std::net::{TcpListener, UdpSocket};
use std::sync::OnceLock;

/// Stdin: a few bytes a read.
struct Stdin;

impl Host for Stdin {
    fn out(&mut self, _: u32, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(3);
        buf[..n].fill(7);
        Ok(n)
    }
}

/// A TCP listener and a UDP socket on one loopback port: where every
/// sockaddr the guest gives goes, so nothing dials out.
fn peers() -> &'static (TcpListener, UdpSocket, u16) {
    static PEERS: OnceLock<(TcpListener, UdpSocket, u16)> = OnceLock::new();
    PEERS.get_or_init(|| {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        let udp = UdpSocket::bind(("127.0.0.1", port)).unwrap();
        tcp.set_nonblocking(true).unwrap();
        (tcp, udp, port)
    })
}

/// `bytes` as calls on one VM's `Net`, each a request's head, its data's
/// length (u16), and its data, as `Guest::hypercall` hands them to `Host::call`:
/// not output, RELEASE, or EXIT, which it answers itself. Each answer is
/// checked; an error ends the VM, and the calls after it go unmade.
pub fn calls(mut bytes: &[u8]) {
    let (tcp, _, port) = peers();
    // Connections accepted before are bytes to read, then the end.
    while let Ok((mut peer, _)) = tcp.accept() {
        let _ = peer.write_all(&[7; 100]);
    }
    let (mut host, mut net) = (Stdin, Net::default());
    let mut answer = vec![0; HYPERCALL_BUF_SIZE];
    while bytes.len() >= REQUEST_HEAD + 2 {
        let len = u16::from_le_bytes([bytes[REQUEST_HEAD], bytes[REQUEST_HEAD + 1]]) as usize;
        let len = len.min(bytes.len() - REQUEST_HEAD - 2);
        let mut request = [&bytes[..REQUEST_HEAD], &bytes[REQUEST_HEAD + 2..][..len]].concat();
        bytes = &bytes[REQUEST_HEAD + 2 + len..];
        let Request { op, channel, arg, .. } = read_head(&request);
        if matches!(op, RELEASE | EXIT) || op == SEND && (STDOUT..=LOG).contains(&channel) {
            continue;
        }
        let data = &mut request[REQUEST_HEAD..];
        // A sockaddr (sockaddr_in's, sockaddr_in6's) is the peers' port on
        // loopback; a WAIT waits a millisecond at most.
        if matches!(op, DIAL | SEND) {
            for (at, to) in [(2, &port.to_be_bytes()[..]), (4, &[127, 0, 0, 1]), (8, &[0; 15])] {
                if let Some(d) = data.get_mut(at..at + to.len()) {
                    d.copy_from_slice(to);
                }
            }
            if let Some(d) = data.get_mut(23) {
                *d = 1; // ::1
            }
        }
        if op == WAIT && data.len() >= 8 {
            let timeout = u64::from_le_bytes(data[..8].try_into().unwrap());
            data[..8].copy_from_slice(&(timeout % 1_000_000).to_le_bytes());
        }
        let Ok(n) = host.call(&mut net, &request, &mut answer) else { return };
        let Answer { result, .. } = read_head(&answer);
        assert!(result >= -4095 && n <= HYPERCALL_BUF_SIZE, "{result}, {n} bytes");
        if op == RECV && result >= 0 {
            assert!(result <= arg as i64 && n >= ANSWER_HEAD + result as usize, "{result}, {n}");
        }
    }
}
