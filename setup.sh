#!/bin/sh
# ./setup.sh [--dev]: set up an Ubuntu 24.04 host with KVM (sudo) to build
# and run pbox; with --dev, also Kani, cargo-fuzz and python3-venv, for the
# proofs, the fuzzer and the binding (slow: Kani and cargo-fuzz build from
# source). Each step skips what is already in place.
set -e
cd "$(dirname "$0")"

# /dev/kvm this user's, with no group to join and no new login. A rule,
# not a chown: udev sets the node's owner again on each change event, and
# KVM sends one per VM. Its group and mode stay.
kvm() {
	if ! [ -e /dev/kvm ]; then
		echo "setup: no /dev/kvm: virtualization is off in the firmware, or kvm_intel/kvm_amd isn't loaded" >&2
		exit 1
	fi
	[ -w /dev/kvm ] && return # already: the kvm group, or a seat's uaccess
	echo "KERNEL==\"kvm\", OWNER=\"$(id -un)\"" | sudo tee /etc/udev/rules.d/60-picobox-kvm.rules >/dev/null
	sudo udevadm control --reload
	sudo udevadm trigger --settle --name-match=kvm
	[ -w /dev/kvm ] || { echo "setup: /dev/kvm still not writable" >&2 && exit 1; }
}

# Counting the guest's instructions needs perf_event_paranoid 1 or less; a
# guest's ping socket is the host's, so the ping range holds this user's
# group. Each kept across reboots.
sysctls() {
	gid=$(id -g)
	set -- $(sysctl -n kernel.perf_event_paranoid net.ipv4.ping_group_range)
	if [ "$1" -gt 1 ]; then
		echo "kernel.perf_event_paranoid = 1" | sudo tee /etc/sysctl.d/60-picobox-perf.conf >/dev/null
		sudo sysctl -q -w kernel.perf_event_paranoid=1
	fi
	if [ "$gid" -lt "$2" ] || [ "$gid" -gt "$3" ]; then
		echo "net.ipv4.ping_group_range = $gid $gid" | sudo tee /etc/sysctl.d/60-picobox-ping.conf >/dev/null
		sudo sysctl -q -w "net.ipv4.ping_group_range=$gid $gid"
	fi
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
	# README's install of the binding makes a venv, which Ubuntu's python3
	# can't without this package.
	if ! python3 -c 'import ensurepip' 2>/dev/null; then
		sudo apt-get update
		sudo apt-get install -y python3-venv
	fi
}

case ${1:-} in
"" | --dev) ;;
*) echo "usage: ./setup.sh [--dev]" >&2 && exit 2 ;;
esac
kvm
sysctls
toolchain
if [ "${1:-}" = --dev ]; then dev; fi
