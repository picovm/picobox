#!/bin/sh
# Install what's missing to build and test (Ubuntu host with KVM).
# the benchmark setup: also what the benchmark needs 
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

[ "$1" = bench ] || exit 0
# perf may count the guest's instructions (until the next reboot).
[ "$(cat /proc/sys/kernel/perf_event_paranoid)" -le 1 ] || sudo sysctl -q kernel.perf_event_paranoid=1
# gVisor, pinned, in ~/.local.
if [ ! -x "$HOME/.local/bin/runsc" ]; then
	url=https://storage.googleapis.com/gvisor/releases/release/20261012/$(uname -m)/gvisor.tar.bz2
	tmp=$(mktemp -d)
	curl -sSfo "$tmp/gvisor.tar.bz2" "$url"
	echo "$(curl -sSf "$url.sha512" | cut -d' ' -f1)  $tmp/gvisor.tar.bz2" | sha512sum -c --quiet
	mkdir -p "$HOME/.local/lib/gvisor" "$HOME/.local/bin"
	tar -xjf "$tmp/gvisor.tar.bz2" -C "$HOME/.local/lib/gvisor"
	ln -sf "$HOME/.local/lib/gvisor/runsc" "$HOME/.local/bin/runsc"
	rm -rf "$tmp"
fi
