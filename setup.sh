#!/bin/sh
# ./setup.sh [--dev | host]: set up an Ubuntu 24.04 host with KVM (sudo).
#   (none)  the host's settings and the Rust toolchain, to build and run pbox
#   --dev   also Kani and cargo-fuzz, for the proofs and the fuzzer (slow:
#           both build from source), and checks Python for the binding's tests
#   host    the host's settings alone (/dev/kvm and two sysctls)
set -e
cd "$(dirname "$0")"

host() {
	kernel=$(uname -r)
	kernel=${kernel%%-*}
	if [ "$(printf '%s\n' 6.8 "$kernel" | sort -V | head -n1)" != 6.8 ]; then
		echo "setup: Linux $kernel is older than 6.8, which pbox needs" >&2
		exit 1
	fi
	if ! [ -e /dev/kvm ]; then
		echo "setup: no /dev/kvm: virtualization is off in the firmware, or kvm_intel/kvm_amd isn't loaded" >&2
		exit 1
	fi
	if ! id -nG | grep -qw kvm; then
		sudo usermod -aG kvm "$(id -un)"
		echo "setup: added $(id -un) to group kvm: log in again to use /dev/kvm"
	fi
	# Counting the guest's instructions needs perf_event_open; a guest's
	# ping socket is the host's, opened by pbox's user, who is in kvm.
	gid=$(getent group kvm | cut -d: -f3)
	printf 'kernel.perf_event_paranoid = 1\nnet.ipv4.ping_group_range = %s %s\n' "$gid" "$gid" |
		sudo tee /etc/sysctl.d/60-picobox.conf >/dev/null
	sudo sysctl -q -p /etc/sysctl.d/60-picobox.conf
}

toolchain() {
	if ! command -v cc >/dev/null; then # Rust's linker
		sudo apt-get update
		sudo apt-get install -y gcc
	fi
	if ! command -v rustup >/dev/null; then
		curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
		. "$HOME/.cargo/env"
	fi
	rustup toolchain install
}

dev() {
	cargo kani --version >/dev/null 2>&1 || { cargo install --locked kani-verifier && cargo kani setup; }
	cargo fuzz --version >/dev/null 2>&1 || cargo install --locked cargo-fuzz
	python3 -c 'import sys; assert sys.version_info >= (3, 12)' ||
		echo "setup: the binding's tests need python3 3.12 or newer" >&2
}

case ${1:-} in
"") host; toolchain ;;
--dev) host; toolchain; dev ;;
host) host ;;
*) echo "usage: ./setup.sh [--dev | host]" >&2; exit 2 ;;
esac
