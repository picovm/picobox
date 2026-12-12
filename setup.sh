#!/bin/sh
# Install what's missing to build and test (Ubuntu host with KVM). The
# benchmark has its own: eval/setup.sh.
set -e

missing=
command -v cc >/dev/null || missing="$missing gcc" # drives Rust's linker
command -v curl >/dev/null || missing="$missing curl"
command -v skopeo >/dev/null || missing="$missing skopeo" # the tests fetch images
command -v podman >/dev/null || missing="$missing podman" # checks expected outputs
if [ -n "$missing" ]; then
	sudo apt-get update
	sudo apt-get install -y $missing
fi

if ! command -v rustup >/dev/null; then
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
	. "$HOME/.cargo/env"
fi
# The toolchain pinned in rust-toolchain.toml, with its target.
cd "$(dirname "$0")"
rustup toolchain install

# wl on PATH: a link to this tree's build, so what runs is what was built.
cargo build --release -q -p worldline-wl
mkdir -p "$HOME/.local/bin"
ln -sf "$PWD/target/release/wl" "$HOME/.local/bin/wl"
# Images go in ~/.local/share/worldline; a checkout's data/ from before
# stays where it is, linked there.
share="${XDG_DATA_HOME:-$HOME/.local/share}/worldline"
if [ ! -e "$share" ] && [ -d data/oci ]; then
	mkdir -p "$(dirname "$share")"
	ln -s "$PWD/data" "$share"
fi

[ -w /dev/kvm ] || sudo chmod 666 /dev/kvm  # until the next reboot
