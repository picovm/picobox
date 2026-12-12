#!/bin/sh
# Install what's missing to build and test (Ubuntu host with KVM).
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
# The toolchain pinned in rust-toolchain.toml, plus bare-metal targets.
cd "$(dirname "$0")"
rustup toolchain install
case "$(uname -m)" in
x86_64) rustup target add x86_64-unknown-none ;;
aarch64) rustup target add aarch64-unknown-none-softfloat aarch64-unknown-none ;;
esac

[ -w /dev/kvm ] || sudo chmod 666 /dev/kvm  # until the next reboot
# Let us count the guest's instructions with perf (the benchmark does).
[ "$(cat /proc/sys/kernel/perf_event_paranoid)" -le 1 ] || sudo sysctl -q kernel.perf_event_paranoid=1
