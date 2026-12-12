//! One 100000-byte write from a .bss buffer: exercises a segment with no
//! file data and console batching.

#![no_std]
#![no_main]

guest::entry!(main);

static mut BUF: [u8; 100000] = [0; 100000];

fn main() -> u64 {
    // Not `&mut BUF` as clippy suggests: references to a `static mut` are
    // denied in Rust 2024.
    #[allow(clippy::deref_addrof)]
    let buf = unsafe { &mut *(&raw mut BUF) };
    for (i, b) in buf.iter_mut().enumerate() {
        *b = if i % 64 == 63 {
            b'\n'
        } else {
            b'a' + (i % 26) as u8
        };
    }
    guest::write(1, buf);
    0
}
