#!/bin/sh
# Installs what pbox needs to build, run, and test on an Ubuntu host with
# KVM (with sudo). Images go in ~/.local/share/picobox, which pbox makes:
# link it to a large disk first if / is small.
#   ./setup.sh         the toolchain, uv, and the host's settings
#   ./setup.sh --kani  also Kani, for picobox-abi's proofs
#   ./setup.sh host    the host's settings alone (/dev/kvm, sysctls)
set -e
cd "$(dirname "$0")"
case ${1:-} in
"" | --kani | host) ;;
*)
	echo "usage: ./setup.sh [--kani | host]" >&2
	exit 2
	;;
esac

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
	# /dev/kvm for group kvm, now and when it is next made.
	getent group kvm >/dev/null || sudo groupadd --system kvm
	echo 'KERNEL=="kvm", GROUP="kvm", MODE="0660", OPTIONS+="static_node=kvm"' |
		sudo tee /etc/udev/rules.d/99-kvm.rules >/dev/null
	sudo udevadm control --reload-rules
	sudo udevadm trigger --name-match=kvm
	sudo udevadm settle
	user=$(id -un)
	if ! id -nG | grep -qw kvm; then
		sudo usermod -aG kvm "$user"
		echo "setup: added $user to group kvm: log in again (or run \`newgrp kvm\`) to use /dev/kvm"
	fi

	# For counting the guest's instructions (perf_event_open), and the guest's
	# ping sockets, which are the host's (docs/network.md).
	printf 'kernel.perf_event_paranoid = 1\nnet.ipv4.ping_group_range = 0 2147483647\n' |
		sudo tee /etc/sysctl.d/60-picobox.conf >/dev/null
	sudo sysctl -q -p /etc/sysctl.d/60-picobox.conf
}

# First, so a host pbox can't run on fails before anything is installed.
host
if [ "${1:-}" = host ]; then
	exit
fi

if ! command -v cc >/dev/null; then # Rust's linker
	sudo apt-get update
	sudo apt-get install -y gcc
fi

if ! command -v rustup >/dev/null; then
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
	. "$HOME/.cargo/env"
fi
# rust-toolchain.toml's toolchain (a rustup before 1.28 needs updating first).
rustup toolchain install || { rustup self update && rustup toolchain install; }

# uv, and the Python the binding's tests run (3.12, the oldest they take).
if ! command -v uv >/dev/null && ! [ -x ~/.local/bin/uv ]; then
	curl -LsSf https://astral.sh/uv/install.sh | sh
fi
"$(command -v uv || echo ~/.local/bin/uv)" python install -q 3.12

# Kani, for picobox-abi's proofs (run by hand: picobox-abi/src/proofs.rs).
# Here, in the tree, so its setup finds the toolchain where rustup has no
# default.
if [ "${1:-}" = --kani ] && ! cargo kani --version >/dev/null 2>&1; then
	cargo install --locked kani-verifier
	cargo kani setup
fi

ln -sfn ~/.local/share/picobox data
