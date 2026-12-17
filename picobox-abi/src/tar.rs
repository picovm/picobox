//! The tar our init's `dump` writes and its `load` reads, and the host's
//! copies in and out: GNU's, the format of a pulled image's layers, so the
//! host reads a build step's layer as it reads a pulled one (picobox-oci's
//! import.rs). An entry is a 512-byte header,
//! then its data padded to a block; a name or link past its field's 100
//! bytes comes first as an entry of its own (`LONG_NAME`, `LONG_LINK`),
//! and a number past its field in base 256. Only what a copy or a layer
//! needs: no owner names, no device numbers. Its functions, and init's
//! `Dump::write` and `load`, are optimized for size: at opt-level 3, their
//! inlined copies took init past its room (picobox-oci's `INIT_ROOM`).

use core::ops::Range;

pub const BLOCK: usize = 512;
/// A name's or link's field in a header.
const FIELD: usize = 100;

pub const FILE: u8 = b'0';
pub const LINK: u8 = b'1';
pub const SYMLINK: u8 = b'2';
pub const CHAR: u8 = b'3';
pub const BLOCK_DEVICE: u8 = b'4';
pub const DIR: u8 = b'5';
pub const FIFO: u8 = b'6';
/// The next entry's name, in this one's data (NUL-ended).
pub const LONG_NAME: u8 = b'L';
/// The next entry's link, in this one's data (NUL-ended).
pub const LONG_LINK: u8 = b'K';

const NAME: Range<usize> = 0..FIELD;
const MODE: Range<usize> = 100..108;
const UID: Range<usize> = 108..116;
const GID: Range<usize> = 116..124;
const SIZE: Range<usize> = 124..136;
const MTIME: Range<usize> = 136..148;
const SUM: Range<usize> = 148..156;
const KIND: usize = 156;
const LINKNAME: Range<usize> = 157..157 + FIELD;
const MAGIC: Range<usize> = 257..265;

/// An entry's header, but for its name and link.
#[derive(Clone, Copy, Default)]
pub struct Head {
    pub kind: u8,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    pub size: u64,
}

impl Head {
    /// Its header block, named `name` and linked to `link` (each cut to
    /// its field: a longer one goes in an entry before it).
    #[inline(never)]
    #[optimize(size)]
    fn block(&self, name: &[u8], link: &[u8]) -> [u8; BLOCK] {
        let mut b = [0u8; BLOCK];
        let name = &name[..name.len().min(FIELD)];
        let link = &link[..link.len().min(FIELD)];
        b[NAME][..name.len()].copy_from_slice(name);
        b[LINKNAME][..link.len()].copy_from_slice(link);
        number(&mut b[MODE], self.mode.into());
        number(&mut b[UID], self.uid.into());
        number(&mut b[GID], self.gid.into());
        number(&mut b[SIZE], self.size);
        number(&mut b[MTIME], self.mtime);
        b[KIND] = self.kind;
        b[MAGIC].copy_from_slice(b"ustar  \0");
        // The checksum: the header's bytes summed, its own field as spaces.
        b[SUM].fill(b' ');
        let sum = b.iter().map(|&c| c as u64).sum();
        number(&mut b[SUM][..7], sum);
        b
    }

    /// The header in `b`; its name and link are `name(b)` and `link(b)`.
    #[inline(never)]
    #[optimize(size)]
    pub fn of(b: &[u8; BLOCK]) -> Head {
        Head {
            kind: b[KIND],
            mode: parse(&b[MODE]) as u32,
            uid: parse(&b[UID]) as u32,
            gid: parse(&b[GID]) as u32,
            mtime: parse(&b[MTIME]),
            size: parse(&b[SIZE]),
        }
    }
}

/// An entry's header to `out`, named `name` and linked to `link`, each
/// first in an entry of its own if past its field.
#[optimize(size)]
pub fn put(head: &Head, name: &[u8], link: &[u8], out: &mut impl FnMut(&[u8])) {
    for (kind, long) in [(LONG_NAME, name), (LONG_LINK, link)] {
        if long.len() > FIELD {
            let size = long.len() as u64 + 1; // and a NUL
            let head = Head { kind, size, ..Head::default() };
            out(&head.block(b"././@LongLink", b""));
            out(long);
            zeros(1 + padding(size), out);
        }
    }
    out(&head.block(name, link));
}

/// `n` zeros to `out` (a tar's padding and end), from no constant: init's
/// room is small.
#[optimize(size)]
pub fn zeros(n: usize, out: &mut impl FnMut(&[u8])) {
    for _ in 0..n {
        out(&[0]);
    }
}

/// The name in header `b` (up to its first NUL).
pub fn name(b: &[u8; BLOCK]) -> &[u8] {
    until_nul(&b[NAME])
}

/// The link in header `b` (up to its first NUL).
pub fn link(b: &[u8; BLOCK]) -> &[u8] {
    until_nul(&b[LINKNAME])
}

pub fn until_nul(field: &[u8]) -> &[u8] {
    let len = field.iter().position(|&c| c == 0).unwrap_or(field.len());
    &field[..len]
}

/// The padding after `size` bytes of data, to a block.
pub fn padding(size: u64) -> usize {
    (BLOCK - size as usize % BLOCK) % BLOCK
}

/// `v` in `field`: octal digits and a NUL, or, past them, base 256 (its
/// first byte's top bit set, then big-endian).
#[inline(never)]
#[optimize(size)]
fn number(field: &mut [u8], mut v: u64) {
    let digits = field.len() - 1;
    if v >> (3 * digits) == 0 {
        for c in field[..digits].iter_mut().rev() {
            *c = b'0' + (v & 7) as u8;
            v >>= 3;
        }
        return;
    }
    field.fill(0);
    let n = field.len().min(8);
    let at = field.len() - n;
    field[at..].copy_from_slice(&v.to_be_bytes()[8 - n..]);
    field[0] |= 0x80;
}

/// A number field: octal (spaces and NULs around it), or base 256.
#[inline(never)]
#[optimize(size)]
fn parse(field: &[u8]) -> u64 {
    if field[0] & 0x80 != 0 {
        let first = (field[0] & 0x7f) as u64;
        return field[1..].iter().fold(first, |v, &c| v << 8 | c as u64);
    }
    let digits = field.iter().skip_while(|&&c| c == b' ').take_while(|c| c.is_ascii_digit());
    digits.fold(0, |v, &c| v << 3 | (c - b'0') as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A header reads back as written, a number past its octal field in
    /// base 256.
    #[test]
    fn a_header_reads_back() {
        let head = Head {
            kind: FILE,
            mode: 0o4755,
            uid: 3_000_000,
            gid: 7,
            mtime: 1 << 40,
            size: 1 << 36,
        };
        let block = head.block(b"name", b"link");
        let back = Head::of(&block);
        let fields = |h: &Head| (h.kind, h.mode, h.uid, h.gid, h.mtime, h.size);
        assert_eq!(fields(&back), fields(&head));
        assert_eq!((name(&block), link(&block)), (&b"name"[..], &b"link"[..]));
    }
}
