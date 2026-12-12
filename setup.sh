#!/bin/sh
# Install build dependencies (Ubuntu host with KVM).
set -e

sudo apt-get update
sudo apt-get install -y clang lld curl  # clang + lld link host programs

if ! command -v rustup >/dev/null; then
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
	. "$HOME/.cargo/env"
fi
# Install the toolchain pinned in rust-toolchain.toml, plus the targets the
# kernel and guest test programs build for on this architecture.
cd "$(dirname "$0")"
rustup toolchain install
case "$(uname -m)" in
x86_64) rustup target add x86_64-unknown-none ;;
aarch64) rustup target add aarch64-unknown-none-softfloat aarch64-unknown-none ;;
esac

sudo chmod 666 /dev/kvm  # until the next reboot
