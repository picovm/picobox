//! The host side of images (pulling them into data/ and flattening them
//! into our format) and journals. The `wl` command (main.rs) runs them with
//! `worldline_vmm`.

pub mod env;
mod import;
pub mod journal;
pub mod store;
pub mod trace;

use import::import;

/// The host's time, in ns since 1970: what a live environment's or a run's
/// clock catches up to when input comes (see the kernel's time.rs).
pub fn host_time() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |d| d.as_nanos() as u64)
}
