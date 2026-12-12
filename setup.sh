#!/bin/sh
# ./setup.sh [--dev]: set up an Ubuntu 24.04 host with KVM (sudo) to build
# and run pbox; with --dev, also Kani and cargo-fuzz, for the proofs and
# the fuzzer (slow: both build from source). Each step skips what is
# already in place.
set -e
cd "$(dirname "$0")"

# /dev/kvm this user's, with no group to join and no new login. A rule,
# not a chown: udev sets the node's owner again on each change event, and
# KVM sends one per VM. Its group and mode stay. Without udev, a chown
# for now and the kvm group from the next login.
kvm() {
	if ! [ -e /dev/kvm ]; then
		echo "setup: no /dev/kvm: virtualization is off in the firmware, or kvm_intel/kvm_amd isn't loaded" >&2
		exit 1
	fi
	[ -w /dev/kvm ] && return # already: the kvm group, or a seat's uaccess
	if ! command -v udevadm >/dev/null; then # no udev (a container, WSL): nothing resets the owner
		sudo usermod -aG kvm "$(id -un)"
		sudo chown "$(id -un)" /dev/kvm
		echo "setup: /dev/kvm yours until reboot; the kvm group's after your next login" >&2
		return
	fi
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
	# gcc, Rust's linker; python3-venv, for README's install of the binding.
	packages="gcc python3-venv"
	if ! dpkg -s $packages >/dev/null 2>&1; then
		sudo apt-get update
		sudo apt-get install -y $packages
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
"" | --dev) ;;
*) echo "usage: ./setup.sh [--dev]" >&2 && exit 2 ;;
esac
kvm
sysctls
toolchain
if [ "${1:-}" = --dev ]; then dev; fi
