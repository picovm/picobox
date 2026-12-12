//! The calls as the host answers them (`Host::call`): only a WAIT waits,
//! and only answers that bring something from outside carry its time.

use kernook_abi::*;
use kernook_vmm::{Host, Net};
use std::io::{self, Read, Write};
use std::net::TcpListener;

/// Stdin a chunk at a time, its reads counted, at time 7.
struct Input(Vec<&'static [u8]>, usize);

impl Host for Input {
    fn stdout(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn log(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let chunk = self.0.remove(0);
        buf[..chunk.len()].copy_from_slice(chunk);
        self.1 += 1;
        Ok(chunk.len())
    }
    fn now(&mut self) -> io::Result<u64> {
        Ok(7)
    }
}

type Answered = (i64, u64, Vec<u8>);

/// A call: its answer's result, time, and data.
fn call(host: &mut Input, net: &mut Net, op: u32, ch: u32, flags: u32, data: &[u8]) -> Answered {
    let mut request = [&[0; REQUEST_HEAD][..], data].concat();
    let len = if op == RECV { MAX_RECV as u32 } else { 0 };
    write_head(&mut request, Request { op, channel: ch, len, flags });
    let mut answer = vec![0u8; HYPERCALL_BUF_SIZE];
    let n = host.call(net, &request, &mut answer).unwrap();
    let Answer { result, time } = read_head(&answer);
    (result, time, answer[ANSWER_HEAD..n].to_vec())
}

/// A WAIT's data: for `events` on `channel`, for good.
fn wait(channel: u32, events: i16) -> Vec<u8> {
    let entry = [channel, events as u32].map(u32::to_le_bytes).concat();
    [&FOREVER.to_le_bytes()[..], &entry].concat()
}

/// A RECV of stdin never waits (-EAGAIN with nothing read, the host not
/// asked); a WAIT on it reads, with the host's time, and the RECV after
/// brings all it read; the end, 0, once, and then the next WAIT reads
/// again.
#[test]
fn only_a_wait_reads_stdin() {
    let (mut host, mut net) = (Input(vec![b"abc", b"", b"d"], 0), Net::default());
    let mut stdin = |op, data: &[u8]| call(&mut host, &mut net, op, STDIN, 0, data);
    let ready = (0, 7, (libc::POLLIN as u32).to_le_bytes().to_vec());
    assert_eq!(stdin(RECV, &[]), (-libc::EAGAIN as i64, 0, vec![]));
    assert_eq!(stdin(WAIT, &wait(STDIN, libc::POLLIN)), ready);
    assert_eq!(stdin(RECV, &[]), (3, 0, b"abc".to_vec()));
    assert_eq!(stdin(RECV, &[]), (-libc::EAGAIN as i64, 0, vec![]));
    assert_eq!(stdin(WAIT, &wait(STDIN, libc::POLLIN)), ready);
    assert_eq!(stdin(RECV, &[]), (0, 0, vec![]));
    assert_eq!(stdin(WAIT, &wait(STDIN, libc::POLLIN)), ready);
    assert_eq!(stdin(RECV, &[]), (1, 0, b"d".to_vec()));
    assert_eq!(host.1, 3);
}

/// The host's time comes on a WAIT's answer and a RECV's of bytes; a
/// DIAL's, a SEND's, a HANGUP's, and a RECV's of none yet carry 0.
#[test]
fn the_time_only_from_outside() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (sa, len) = sockaddr(listener.local_addr().unwrap());
    let (mut host, mut net) = (Input(vec![], 0), Net::default());
    let mut time = |op, flags, data: &[u8]| call(&mut host, &mut net, op, 4, flags, data).1;
    assert_eq!(time(DIAL, STREAM, &sa[..len]), 0);
    let (mut peer, _) = listener.accept().unwrap();
    assert_ne!(time(WAIT, 0, &wait(4, libc::POLLOUT)), 0);
    assert_eq!(time(SEND, 0, b"hi"), 0);
    assert_eq!(time(RECV, 0, &[]), 0);
    peer.write_all(b"yo").unwrap();
    time(WAIT, 0, &wait(4, libc::POLLIN)); // for the bytes
    assert_ne!(time(RECV, 0, &[]), 0);
    peer.read_exact(&mut [0; 2]).unwrap(); // or the close would reset it
    drop(peer);
    time(WAIT, 0, &wait(4, libc::POLLIN)); // for the end
    assert_ne!(time(RECV, 0, &[]), 0);
    assert_eq!(time(HANGUP, libc::SHUT_WR as u32, &[]), 0);
}
