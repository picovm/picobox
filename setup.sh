#!/bin/sh
# Install build dependencies (Ubuntu, arm64 host with KVM).
set -e

sudo apt-get update
sudo apt-get install -y gcc make curl  # gcc: Rust links the (host) VMM with it

if ! command -v rustup >/dev/null; then
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
	. "$HOME/.cargo/env"
fi
rustup default stable
rustup target add aarch64-unknown-none-softfloat aarch64-unknown-none

[ -w /dev/kvm ] || echo "warning: no access to /dev/kvm; run: sudo usermod -aG kvm $USER (then log in again)"
