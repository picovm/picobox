//! A blocking write to a pipe over 1 MiB takes what fits, a short count,
//! where Linux's waits for its reader and goes on until all is in (so not
//! compared with the host; bigwrite.rs has one under it, all of it, as
//! Linux's). The pipe's room is its 64 KiB at the write.

#![no_std]
#![no_main]

guest::entry!(main);

const LEN: usize = (1 << 20) + 1;
static mut BUF: [u8; LEN] = [0; LEN];

fn main() -> u64 {
    // Not `&mut BUF` as clippy suggests: references to a `static mut` are
    // denied in Rust 2024.
    #[allow(clippy::deref_addrof)]
    let buf = unsafe { &*(&raw const BUF) };
    let (r, w) = guest::pipe(0);
    let child = guest::fork();
    if child == 0 {
        guest::close(w);
        let mut chunk = [0u8; 4096];
        while guest::read(r, &mut chunk) > 0 {}
        guest::exit(0);
    }
    guest::close(r);
    let written = guest::write(w, buf);
    guest::close(w);
    guest::wait(child);
    guest::println!("one blocking write of 1 MiB and a byte to a pipe: {written}");
    0
}
