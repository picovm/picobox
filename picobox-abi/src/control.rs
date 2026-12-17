//! The exec protocol between the host and our init (picobox-init's
//! main.rs and serve.rs): messages, each its type (a byte), its payload's
//! length (a u32), and the payload; numbers little-endian. CONTROL
//! (channel 0, init's fd 0) brings the host's (EXEC, STDIN, SIGNAL) and
//! takes init's (STDIN, EXITED).

/// A message's head: its type and its payload's length.
pub const HEAD: usize = 5;

/// A command: its flags (a byte), then its payload (`command`). The first
/// is the entrypoint, whose variables and user every later command's
/// default to; a later one's stdin comes in STDIN.
pub const EXEC: u8 = b'x';
/// The entrypoint's flag: init's child, its stdio /dev/null, while init
/// serves the EXECs after it; without it, exec'd in init's place.
pub const BACKGROUND: u8 = 1;
/// A later command's flag: on a pseudo-terminal, its stdio and controlling
/// terminal.
pub const TERMINAL: u8 = 2;
/// Bytes of stdin for the command running; empty, the end of its input.
/// Init's, always empty: the host's last STDIN taken (written whole to the
/// pipe, or dropped), so its next may come.
pub const STDIN: u8 = b'i';
/// The most bytes a STDIN message carries: init reads each whole before
/// writing it to the pipe, and the host's server ends the command of a
/// client that sends one longer.
pub const MOST_STDIN: usize = 64 << 10;
/// A signal's number (a u32), for the command running: its process group.
pub const SIGNAL: u8 = b'k';
/// Init's: the command ended, its code (an i32: its own, or 128 + the
/// signal that killed it).
pub const EXITED: u8 = b'e';

pub fn head(kind: u8, len: usize) -> [u8; HEAD] {
    let len = (len as u32).to_le_bytes();
    [kind, len[0], len[1], len[2], len[3]]
}

/// The payload's length `head` gives.
pub fn payload_len(head: &[u8; HEAD]) -> usize {
    u32::from_le_bytes(head[1..].try_into().unwrap()) as usize
}

/// An EXEC's payload before its command's: its flags.
pub const FLAGS: usize = 1;
/// A command's payload's counts, before its strings: argv's and the
/// environment's, each a u32.
pub const COUNTS: usize = 8;

/// A command's payload: its argv's and environment's counts, and its
/// strings (the directory, the user spec, the arguments, the variables,
/// each NUL-ended), the rest of the payload.
pub fn command(payload: &[u8]) -> (usize, usize, &[u8]) {
    let count = |i: usize| u32::from_le_bytes(payload[4 * i..][..4].try_into().unwrap()) as usize;
    (count(0), count(1), &payload[COUNTS..])
}

/// The PATH init sets when the entrypoint's variables leave it out,
/// Docker's.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
