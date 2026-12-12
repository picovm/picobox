//! One 100000-byte write from a .bss buffer: exercises a segment with no
//! file data and console batching. Before it, the same buffer in one
//! blocking write to a pipe a child reads: all of it goes, past the pipe's
//! 64 KiB, none short (Wine's client fails on a short write to its server).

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
        *b = if i % 64 == 63 { b'\n' } else { b'a' + (i % 26) as u8 };
    }
    let (r, w) = guest::pipe(0);
    let child = guest::fork();
    if child == 0 {
        guest::close(w);
        let mut chunk = [0u8; 4096];
        let mut total = 0;
        loop {
            let n = guest::read(r, &mut chunk);
            if n <= 0 {
                break;
            }
            total += n;
        }
        guest::exit((total == buf.len() as i64) as u64);
    }
    guest::close(r);
    let written = guest::write(w, buf);
    guest::close(w);
    let all_read = guest::wait(child);
    guest::println!("one blocking write to a pipe: {written}, the reader got all: {all_read}");
    guest::write(1, buf);
    0
}
