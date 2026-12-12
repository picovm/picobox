//! The host side of images (pulling them into data/ and flattening them
//! into our format) and journals. The `wl` command (main.rs) runs them with
//! `worldline_vmm`.

pub mod env;
mod import;
pub mod journal;
pub mod store;
pub mod trace;

use import::import;
