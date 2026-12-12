//! A blocking pipe write over 1 MiB takes what fits, a short count, where
//! Linux's waits until all is in (so not compared with the host).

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
