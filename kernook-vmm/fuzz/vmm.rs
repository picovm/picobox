//! The VMM alone, with no host code: any bytes as a guest's steps on fake
//! guest memory (each a port write, then a request written in the call
//! area), each responded to by a fake `Host` with a response of the
//! bytes' choosing, of any size and content, and now and then a stop.
//! Whatever comes, the VMM never panics and writes nothing of guest memory
//! but the response area; a request `decode` refuses (the guest breaking
//! the contract) ends the VM `Exit::Refused`; and a response that doesn't
//! fit its call (`check_response`: a corrupted journal, a bug of ours) is the
//! host's error, never handed to the guest.
#![no_main]

use kernook_abi::*;
use kernook_vmm::{Exit, Host, Memory, Mmap, Ran, Then, check_response, hypercall};
use std::io;
use std::mem::offset_of;

/// RAM: the call area, below 2 MiB, in RAM's first 2 MiB page.
const RAM: usize = 2 << 20;

/// The response a fake host gives: its result, time, data (length and
/// bytes), and whether it stops.
struct Fake<'a> {
    bytes: &'a [u8],
    given: Option<(Response, usize)>,
}

impl Host for Fake<'_> {
    fn output(&mut self, _: Channel, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn respond(&mut self, call: Hypercall, data: &mut [u8]) -> io::Result<(Response, usize, Then)> {
        let result = i64::from_le_bytes(word(&mut self.bytes));
        let time = u64::from_le_bytes(word(&mut self.bytes));
        let len = u16::from_le_bytes(word(&mut self.bytes)) as usize % (data.len() + 1);
        let stop = take(&mut self.bytes, 1).first().is_some_and(|b| b % 4 == 0);
        let given = take(&mut self.bytes, len);
        data[..given.len()].copy_from_slice(given);
        data[given.len()..len].fill(0);
        let response = Response { time, ..Response::to(&call, result, 0) };
        self.given = Some((response, len));
        Ok((response, len, if stop { Then::Stop } else { Then::Run }))
    }
    fn drop_released(&self) -> bool {
        false
    }
}

libfuzzer_sys::fuzz_target!(|bytes: &[u8]| {
    let mut bytes = bytes;
    let rw = libc::PROT_READ | libc::PROT_WRITE;
    let private = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
    let map = Mmap::new(RAM, rw, private, -1).unwrap();
    let mut memory = Memory::over(map, RAM as u64);
    let area = HYPERCALL_AREA.0 as usize;
    let response_start = area + offset_of!(Shared, response);
    let response = response_start..area + size_of::<Shared>();
    while let [_] = take(&mut bytes, 1) {
        // A port write of 0 to 8 bytes (the VMM takes only 4).
        let port_len = take(&mut bytes, 1).first().map_or(0, |&n| n as usize);
        let port = take(&mut bytes, port_len % 9).to_vec();
        let written_len = u16::from_le_bytes(word(&mut bytes));
        let written = take(&mut bytes, written_len as usize);
        memory.ram_mut()[area..][..written.len()].copy_from_slice(written);
        let len = <[u8; 4]>::try_from(&port[..]).map(u32::from_le_bytes);
        let request = len.ok().map(|len| len as usize).filter(|len| {
            (REQUEST_HEAD..=REQUEST_HEAD + MAX_WRITE).contains(len)
        });
        let request = request.map(|len| memory.ram()[area..][..len].to_vec());
        let call = request.as_deref().map(Hypercall::decode);
        let before = memory.ram().to_vec();
        let mut host = Fake { bytes, given: None };
        let ran = hypercall(&mut memory, &mut host, &port);
        bytes = host.bytes;
        // Nothing past the response area changed (but what RELEASE gave
        // back, which may read as zeros).
        let released = matches!(call, Some(Ok(Hypercall::Release { .. })));
        let outside = |m: &[u8]| [m[..response.start].to_vec(), m[response.end..].to_vec()];
        let unchanged = outside(memory.ram()) == outside(&before);
        assert!(released || unchanged, "a write outside the response");
        let Some(Ok(call)) = call else {
            assert!(matches!(ran, Ok(Some(Ran::Exited(Exit::Refused(_))))), "not refused");
            return;
        };
        match (call, ran) {
            (Hypercall::Exit { code }, Ok(Some(Ran::Exited(Exit::Code(c))))) => assert_eq!(c, code),
            (Hypercall::Panic, Ok(Some(Ran::Exited(Exit::KernelPanic)))) => {}
            (Hypercall::Write { channel, .. }, Ok(None)) if !channel.dialed() => {}
            (Hypercall::Release { .. }, Ok(None)) => {}
            (call, ran) => {
                let (head, len) = host.given.expect("the host was asked");
                let fits = check_response(&call, &head, len).is_ok();
                assert_eq!(ran.is_ok(), fits, "a response the guest got, or one refused, wrongly");
                let Ok(ran) = ran else { return };
                assert!(matches!(ran, None | Some(Ran::Stopped)), "{ran:?}");
                let written = Response::read(&memory.ram()[response.clone()]);
                assert_eq!(written, head, "the response's head as the host gave it");
                // What the guest was handed, judged apart from `check_response`: a
                // read's count within what it asked, an accept's the channel
                // it named, a POLL's words one a pair, time only on input.
                let handed = match call {
                    Hypercall::Read { most, .. } => {
                        written.result <= most as i64
                    }
                    Hypercall::Accept { into, .. } => {
                        written.result < 0 || written.result == i64::from(into.number())
                    }
                    Hypercall::Poll { interests, .. } => {
                        written.result >= 0 && len == size_of::<u32>() * interests.len()
                    }
                    _ => true,
                };
                assert!(handed && (written.time == 0 || call.brings_input()), "{written:?}");
            }
        }
    }
});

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
