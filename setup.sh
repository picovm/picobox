#!/bin/sh
# ./setup.sh [--dev]: set up an Ubuntu 24.04 host with KVM (sudo): its
# settings and the Rust toolchain, to build and run pbox; with --dev, also
# Kani and cargo-fuzz, for the proofs and the fuzzer (slow: both build
# from source).
set -e
cd "$(dirname "$0")"

host() {
	if ! [ -e /dev/kvm ]; then
		echo "setup: no /dev/kvm: virtualization is off in the firmware, or kvm_intel/kvm_amd isn't loaded" >&2
		exit 1
	fi
	if ! command -v setfacl >/dev/null; then
		sudo apt-get update
		sudo apt-get install -y acl
	fi
	# /dev/kvm read-write for this user by an ACL, now and whenever udev
	# makes it again: no group to join, no new login. 99-, after
	# 73-seat-late's uaccess, which sets the device's ACL afresh.
	echo "KERNEL==\"kvm\", RUN+=\"/usr/bin/setfacl -m u:$(id -un):rw /dev/kvm\"" |
		sudo tee /etc/udev/rules.d/99-picobox-kvm.rules >/dev/null
	sudo udevadm control --reload
	sudo udevadm trigger --name-match=kvm
	sudo udevadm settle
	# Counting the guest's instructions needs perf_event_open; a guest's
	# ping socket is the host's, opened by pbox's user, in this group.
	gid=$(id -g)
	printf 'kernel.perf_event_paranoid = 1\nnet.ipv4.ping_group_range = %s %s\n' "$gid" "$gid" |
		sudo tee /etc/sysctl.d/60-picobox.conf >/dev/null
	sudo sysctl -q -p /etc/sysctl.d/60-picobox.conf
	if ! [ -w /dev/kvm ]; then
		echo "setup: /dev/kvm is still not writable: /etc/udev/rules.d/99-picobox-kvm.rules didn't apply" >&2
		getfacl /dev/kvm >&2
		exit 1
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
}

case ${1:-} in
"") host; toolchain ;;
--dev) host; toolchain; dev ;;
*) echo "usage: ./setup.sh [--dev]" >&2; exit 2 ;;
esac
