#!/bin/sh
# Install what's missing to build, run, test, and measure wl (Ubuntu host
# with KVM); then `cargo install --locked --path crates/wl`
# installs it. With
# --all, also the runtimes ./test.sh --all and the benchmark compare
# against: podman and gVisor.
set -e
cd "$(dirname "$0")"

apt_install() {
	[ -z "$*" ] && return
	sudo apt-get update
	sudo apt-get install -y "$@"
}

missing=
command -v cc >/dev/null || missing="$missing gcc" # drives Rust's linker
command -v curl >/dev/null || missing="$missing curl"
command -v skopeo >/dev/null || missing="$missing skopeo" # wl pulls images with it
apt_install $missing

if [ "$1" = --all ]; then
	missing=
	command -v podman >/dev/null || missing="$missing podman"
	# gVisor (runsc) from its apt suite for one release, so an upgrade never
	# changes what the numbers are measured against. Its key needs curl.
	gvisor=20261012
	if ! runsc --version 2>/dev/null | grep -q "release-$gvisor"; then
		sudo curl -fsSLo /usr/share/keyrings/gvisor.asc https://gvisor.dev/archive.key
		echo "deb [arch=amd64 signed-by=/usr/share/keyrings/gvisor.asc] https://storage.googleapis.com/gvisor/releases $gvisor main" |
			sudo tee /etc/apt/sources.list.d/gvisor.list >/dev/null
		missing="$missing runsc"
	fi
	apt_install $missing
fi

if ! command -v rustup >/dev/null; then
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
	. "$HOME/.cargo/env"
fi
# The toolchain pinned in rust-toolchain.toml, with its target.
rustup toolchain install

[ -w /dev/kvm ] || sudo chmod 666 /dev/kvm # until the next reboot
# perf may count the guest's instructions (the instruction count; until the next
# reboot).
[ "$(cat /proc/sys/kernel/perf_event_paranoid)" -le 1 ] || sudo sysctl -q kernel.perf_event_paranoid=1
# Images live in ~/.local/share/worldline; data/, where the benchmark keeps
# its results, links to it.
mkdir -p ~/.local/share/worldline
ln -sfn ~/.local/share/worldline data
