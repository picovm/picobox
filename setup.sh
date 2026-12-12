#!/bin/sh
# ./setup.sh [--dev]: set up an Ubuntu 24.04 host with KVM (sudo): its
# settings and the Rust toolchain, to build and run pbox; with --dev, also
# Kani and cargo-fuzz, for the proofs and the fuzzer (slow: both build
# from source), and python3-venv, for installing the binding. Each step
# skips what is already in place.
set -e
cd "$(dirname "$0")"

need_kvm() {
	[ -e /dev/kvm ] && return
	echo "setup: no /dev/kvm: virtualization is off in the firmware, or kvm_intel/kvm_amd isn't loaded" >&2
	exit 1
}

# /dev/kvm this user's, with no group to join and no new login. A rule,
# not a chown: udev sets the node's owner again on each change event, and
# KVM sends one per VM. Its group and mode stay.
own_kvm() {
	[ -w /dev/kvm ] && return # already: the kvm group, or a seat's uaccess
	echo "KERNEL==\"kvm\", OWNER=\"$(id -un)\"" | sudo tee /etc/udev/rules.d/60-picobox-kvm.rules >/dev/null
	sudo udevadm control --reload
	sudo udevadm trigger --settle --name-match=kvm
	[ -w /dev/kvm ] || { echo "setup: /dev/kvm still not writable" >&2 && exit 1; }
}

# set_sysctl NAME VALUE, now and after a reboot.
set_sysctl() {
	echo "$1 = $2" | sudo tee "/etc/sysctl.d/60-picobox-$1.conf" >/dev/null
	sudo sysctl -q -w "$1=$2"
}

# Whether ping_group_range, "low high", holds this user's group.
admits_group() {
	set -- $(sysctl -n net.ipv4.ping_group_range)
	[ "$1" -le "$(id -g)" ] && [ "$(id -g)" -le "$2" ]
}

apt() {
	sudo apt-get update
	sudo apt-get install -y "$@"
}

toolchain() {
	command -v cc >/dev/null || apt gcc # Rust's linker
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
	python3 -c 'import ensurepip' 2>/dev/null || apt python3-venv
}

case ${1:-} in
"" | --dev) ;;
*) echo "usage: ./setup.sh [--dev]" >&2 && exit 2 ;;
esac
need_kvm
own_kvm
# Counting the guest's instructions: 1 or less lets this user.
[ "$(sysctl -n kernel.perf_event_paranoid)" -le 1 ] || set_sysctl kernel.perf_event_paranoid 1
# A guest's ping socket is the host's, so its range holds this user's group.
admits_group || set_sysctl net.ipv4.ping_group_range "$(id -g) $(id -g)"
toolchain
if [ "${1:-}" = --dev ]; then dev; fi
