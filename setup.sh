#!/bin/sh
# Install build dependencies (Ubuntu, arm64 host with KVM).
set -e

sudo apt-get update
sudo apt-get install -y clang lld curl  # clang + lld link host programs

if ! command -v rustup >/dev/null; then
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
	. "$HOME/.cargo/env"
fi
# Installs the toolchain and targets pinned in rust-toolchain.toml.
(cd "$(dirname "$0")" && cargo --version)

[ -w /dev/kvm ] || echo "warning: no access to /dev/kvm; run: sudo usermod -aG kvm $USER (then log in again)"
