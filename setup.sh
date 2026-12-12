#!/bin/sh
# Install what's missing to build and test (Ubuntu host with KVM).
set -e

missing=
command -v clang >/dev/null || missing="$missing clang"
# lld as clang finds it: Ubuntu's versioned lld-N is enough.
[ -x "$(clang -print-prog-name=ld.lld 2>/dev/null)" ] || missing="$missing lld"
command -v curl >/dev/null || missing="$missing curl"
command -v skopeo >/dev/null || missing="$missing skopeo" # the tests fetch images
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
