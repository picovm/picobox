//! The host side of images (pulling them into data/ and flattening them
//! into our format) and journals. The `wl` command (main.rs) runs them with
//! `worldline_vmm`.

pub mod env;
mod import;
pub mod journal;
pub mod store;

pub use import::import;

/// The /etc/resolv.conf a program with the network gets, as Docker makes
/// it: the host's, without loopback nameservers (on systemd hosts the
/// upstream ones are in /run/systemd/resolve/resolv.conf), or else Docker's
/// fallback, Google's public ones.
pub fn resolv_conf() -> String {
    let host = std::fs::read_to_string("/run/systemd/resolve/resolv.conf")
        .or_else(|_| std::fs::read_to_string("/etc/resolv.conf"))
        .unwrap_or_default();
    fn nameserver(line: &str) -> Option<&str> {
        line.strip_prefix("nameserver").map(str::trim)
    }
    let loopback = |a: &str| a.starts_with("127.") || a == "::1";
    let lines: Vec<&str> = (host.lines())
        .filter(|l| !nameserver(l).is_some_and(loopback))
        .collect();
    let mut conf = lines.join("\n") + "\n";
    if !lines.iter().any(|l| nameserver(l).is_some()) {
        conf += "nameserver 8.8.8.8\nnameserver 8.8.4.4\n";
    }
    conf
}
