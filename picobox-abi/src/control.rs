//! CONTROL (channel 0, init's fd 0). The host sends EXEC, STDIN and
//! CANCEL as a type byte, a little-endian u32 length and a payload.
//! After a PUT request, CONTROL carries raw input until EXITED.
//! Each reply (STDIN, STDOUT, STDERR or EXITED) fits one SEND, so
//! init writes only its type byte and payload.

use alloc::vec::Vec;

/// A message's head: its type and its payload's length.
pub const HEAD: usize = 5;

/// A command (`Command`). The first
/// is the entrypoint, whose variables and user every later command's
/// default to. With no arguments, the first starts a command server.
/// A later command receives stdin in STDIN.
pub const EXEC: u8 = b'x';
/// File requests share EXEC's envelope. A GET runs to its end, its
/// output dropped if the client left; PUT reads raw bytes.
pub const GET: u8 = 1;
pub const PUT: u8 = 4;
/// In copy format, a FileHeader precedes the bytes or directory records.
/// Content format carries only the length and raw bytes.
#[derive(Clone, Copy, PartialEq)]
pub enum Format {
    Content = 0,
    Copy = 8,
}
pub const STDOUT: u8 = b'o';
pub const STDERR: u8 = b'r';
/// A later command's flag: on a pseudo-terminal, its stdio and controlling
/// terminal. The top bit is taken too, by the API socket's EXECs
/// (picobox-client's `COUNTED`), and never reaches init.
pub const TERMINAL: u8 = 2;
/// No STDIN messages follow this EXEC. Init closes the writer at startup.
pub const EMPTY_STDIN: u8 = 16;

#[derive(Clone, Copy)]
pub enum Operation {
    Exec { terminal: bool, stdin: bool },
    File(Transfer),
}

#[derive(Clone, Copy)]
pub enum Transfer {
    Get(Format),
    Put(Format),
}

impl Operation {
    pub fn from_flags(flags: u8) -> Self {
        let format = if flags & Format::Copy as u8 != 0 { Format::Copy } else { Format::Content };
        if flags & GET != 0 {
            Self::File(Transfer::Get(format))
        } else if flags & PUT != 0 {
            Self::File(Transfer::Put(format))
        } else {
            Self::Exec { terminal: flags & TERMINAL != 0, stdin: flags & EMPTY_STDIN == 0 }
        }
    }
}

/// Bytes of stdin for the command running; empty, the end of its input.
/// Init's, always empty: the last nonempty STDIN taken (written whole to the
/// pipe, or dropped), so its next may come.
pub const STDIN: u8 = b'i';
/// One STDIN payload or one raw PUT read.
pub const MOST_STDIN: usize = 64 << 10;
/// Client disconnected. Kill the running command and its process group.
pub const CANCEL: u8 = b'k';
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
/// Bytes before the strings, including the flags and both counts.
pub const EXEC_PREFIX: usize = FLAGS + 2 * size_of::<u32>();

/// An EXEC payload. Its strings are the directory, user, arguments and
/// variables in order, each NUL-ended.
pub struct Command<'a> {
    pub operation: Operation,
    pub argc: usize,
    pub envc: usize,
    pub strings: &'a [u8],
}

impl<'a> Command<'a> {
    /// None if the flags or counts are cut short. Init checks the strings
    /// as it fills the argument and environment arrays.
    pub fn read(payload: &'a [u8]) -> Option<Self> {
        let (&flags, counts) = payload.split_first()?;
        let (argc, rest) = counts.split_first_chunk()?;
        let (envc, strings) = rest.split_first_chunk()?;
        let argc = u32::from_le_bytes(*argc) as usize;
        let envc = u32::from_le_bytes(*envc) as usize;
        Some(Self { operation: Operation::from_flags(flags), argc, envc, strings })
    }

    /// A complete EXEC, optionally preceded by the machine header.
    /// Reject embedded NULs before they can shift the following fields.
    pub fn message<S: AsRef<str>>(
        prefix: &[u8],
        flags: u8,
        cwd: &str,
        user: &str,
        argv: &[S],
        env: &[S],
    ) -> Option<Vec<u8>> {
        let vectors = argv.iter().chain(env).map(AsRef::as_ref);
        let strings = [cwd, user].into_iter().chain(vectors);
        let mut bytes = 0;
        for s in strings.clone() {
            if s.contains('\0') {
                return None;
            }
            bytes += s.len() + 1;
        }
        let len = EXEC_PREFIX + bytes;
        let mut message = Vec::with_capacity(prefix.len() + HEAD + len);
        message.extend_from_slice(prefix);
        message.extend(head(EXEC, len));
        message.push(flags);
        message.extend((argv.len() as u32).to_le_bytes());
        message.extend((env.len() as u32).to_le_bytes());
        for s in strings {
            message.extend_from_slice(s.as_bytes());
            message.push(0);
        }
        Some(message)
    }
}

/// The PATH variable a program gets when neither its own nor the
/// entrypoint's variables set one, Docker's.
pub const DEFAULT_PATH: &core::ffi::CStr =
    c"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The get and put stream. A regular file carries exactly `size` bytes,
/// a directory carries records for its contents. The destination is an argument.
#[derive(Default, Clone, Copy)]
pub struct FileHeader {
    pub size: u64,
    pub mtime: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

impl FileHeader {
    pub const LEN: usize = 28;

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut bytes = [0; Self::LEN];
        bytes[..8].copy_from_slice(&self.size.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.mtime.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.mode.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.uid.to_le_bytes());
        bytes[24..].copy_from_slice(&self.gid.to_le_bytes());
        bytes
    }

    pub fn decode(bytes: [u8; Self::LEN]) -> Self {
        Self {
            size: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            mtime: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            mode: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            uid: u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
            gid: u32::from_le_bytes(bytes[24..].try_into().unwrap()),
        }
    }
}

pub mod record {
    pub const END: u8 = 0;
    pub const FILE: u8 = 1;
    pub const DIR: u8 = 2;
    pub const SYMLINK: u8 = 3;
    pub const LINK: u8 = 4;
    pub const REMOVE: u8 = 5;
    pub const CHAR: u8 = 6;
    pub const BLOCK_DEVICE: u8 = 7;
    pub const FIFO: u8 = 8;
}

/// Followed by the path and any file contents or link target.
#[derive(Clone, Copy, Default)]
pub struct Record {
    pub kind: u8,
    pub path_len: usize,
    pub file: FileHeader,
}

impl Record {
    pub const LEN: usize = HEAD + FileHeader::LEN;

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut bytes = [0; Self::LEN];
        bytes[..HEAD].copy_from_slice(&head(self.kind, self.path_len));
        bytes[HEAD..].copy_from_slice(&self.file.encode());
        bytes
    }

    pub fn decode(bytes: [u8; Self::LEN]) -> Self {
        let (header, file) = bytes.split_first_chunk().unwrap();
        Self {
            kind: header[0],
            path_len: payload_len(header),
            file: FileHeader::decode(file.try_into().unwrap()),
        }
    }
}
