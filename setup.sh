#!/bin/sh
# Install what's missing to build, run, test, and measure nook (Ubuntu host
# with KVM and Linux 7.0, not 24.04's stock 6.8: docs/vmm.md); then
# `cargo install --locked --path crates/host` installs it.
# With --all, also docker, which ./test.sh --all compares against; what
# only the benchmarks need is in the benchmarks' own setup.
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
apt_install $missing

if [ "$1" = --all ]; then
	# Docker, the reference ./test.sh --all checks nook against, and its
	# socket for us alone: an ACL takes effect at once, where the docker
	# group needs a new login; it is root's power, as sudo already is.
	missing=
	command -v docker >/dev/null || missing="$missing docker.io"
	command -v setfacl >/dev/null || missing="$missing acl"
	apt_install $missing
	sudo systemctl enable -q --now docker
	sudo setfacl -m "u:$(id -un):rw" /var/run/docker.sock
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
# Images live in ~/.local/share/kernook; data/, where the benchmark keeps
# its results, links to it.
mkdir -p ~/.local/share/kernook
ln -sfn ~/.local/share/kernook data
