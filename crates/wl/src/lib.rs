//! The host side of images: pulling them into data/ and flattening them
//! into our format. The `wl` command (main.rs) runs them with
//! `worldline_vmm`.

mod import;
pub mod store;

pub use import::import;
