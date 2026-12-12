//! Bytes as all a guest hands the VMM, with no KVM, for fuzzing (the
//! fuzz target, crates/vmm/fuzz) and replaying what it found (calls.rs's
//! `found_by_fuzzing`): whatever the guest does, the VMM answers or ends
//! the VM with an error, never a panic.

use kernook_abi::*;
use kernook_vmm::{Exit, Guest, Host, Mmap, Net, walk};
use std::io::{self, Write};
use std::net::{TcpListener, UdpSocket};
use std::sync::OnceLock;

/// Stdin: a few bytes a read, every third read pausing the VM instead.
struct Stdin(usize);

impl Host for Stdin {
    fn out(&mut self, _: u32, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0 += 1;
        if self.0.is_multiple_of(3) {
            return Err(io::ErrorKind::Interrupted.into());
        }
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

/// Guest RAM: enough for the hypercall buffer, then a page no one may
/// touch, where the image would start: a write past RAM faults.
const RAM: usize = 2 << 20;

/// `bytes` as one VM's steps, each what a guest chooses: a frame walk's
/// registers (0, then rip, rsp, and rbp), or a hypercall (any other
/// byte): its port write (a length byte, below 9, and those bytes), then
/// bytes written at HYPERCALL_BUF (a u16 length, and those bytes; the
/// rest of the buffer as the last step left it). The VM ends at its
/// first exit or error; a pause is resumed, as `Vm::run` does.
pub fn steps(mut bytes: &[u8]) {
    let (tcp, _, peer) = peers();
    // Connections accepted before are bytes to read, then the end.
    while let Ok((mut peer, _)) = tcp.accept() {
        let _ = peer.write_all(&[7; 100]);
    }
    let (rw, private) =
        (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS);
    let memory = Mmap::new(RAM + PAGE_SIZE as usize, rw, private, -1).unwrap();
    let mut guest = Guest { memory, ram: RAM as u64, net: Net::default(), paused: false };
    let guard = unsafe { guest.memory.as_mut_slice().as_mut_ptr().add(RAM) };
    assert_eq!(unsafe { libc::mprotect(guard.cast(), PAGE_SIZE as usize, libc::PROT_NONE) }, 0);
    let mut host = Stdin(0);
    while let [kind] = take(&mut bytes, 1) {
        if *kind == 0 {
            let [rip, rsp, rbp] = [(); 3].map(|_| u64::from_le_bytes(word(&mut bytes)));
            assert!(walk(&guest.memory, rip, rsp, rbp).len() <= 18);
            continue;
        }
        let port_len = take(&mut bytes, 1).first().map_or(0, |n| *n as usize % 9);
        let port = take(&mut bytes, port_len).to_vec();
        let written = u16::from_le_bytes(word(&mut bytes)) as usize;
        let written = take(&mut bytes, written);
        let buf = &mut guest.memory.as_mut_slice()[HYPERCALL_BUF as usize..][..HYPERCALL_BUF_SIZE];
        buf[..written.len()].copy_from_slice(written);
        let Request { op, .. } = read_head(buf);
        let data = &mut buf[REQUEST_HEAD..];
        // A sockaddr (sockaddr_in's, sockaddr_in6's) is the peers' port on
        // loopback; a WAIT waits a millisecond at most.
        if matches!(op, DIAL | SEND) {
            data[2..4].copy_from_slice(&peer.to_be_bytes());
            data[4..8].copy_from_slice(&[127, 0, 0, 1]);
            data[8..24].copy_from_slice(&std::net::Ipv6Addr::LOCALHOST.octets());
        }
        if op == WAIT {
            let timeout = u64::from_le_bytes(data[..8].try_into().unwrap());
            data[..8].copy_from_slice(&(timeout % 1_000_000).to_le_bytes());
        }
        match guest.hypercall(&mut host, &port) {
            Ok(None) => {}
            Ok(Some(Exit::Paused)) => {
                while std::mem::take(&mut guest.paused) {
                    if guest.call(&mut host, REQUEST_HEAD).is_err() {
                        return;
                    }
                }
            }
            Ok(Some(_)) | Err(_) => return,
        }
        let Answer { result, .. } = read_head(&guest.memory[HYPERCALL_BUF as usize..]);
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
