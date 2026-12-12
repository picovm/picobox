#!/bin/sh
# Install what's missing to build, run, test, and measure nook (Ubuntu host
# with KVM and Linux 7.0, not 24.04's stock 6.8: docs/vmm.md); then
# `cargo install --locked --path crates/host` installs it.
# With --all, also the runtimes ./test.sh --all and the benchmark compare
# against: podman, docker, and gVisor.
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
	missing=
	command -v podman >/dev/null || missing="$missing podman"
	command -v docker >/dev/null || missing="$missing docker.io"
	# Compose, which Harbor's docker, podman, and kata environments run
	# every task through (the benchmark harness: the references beside nook).
	docker compose version >/dev/null 2>&1 || missing="$missing docker-compose-v2"
	command -v setfacl >/dev/null || missing="$missing acl"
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
	# Docker's daemon (rootful), and its socket for us alone: an ACL takes
	# effect at once, where the docker group needs a new login; it is
	# root's power, as sudo already is. Until the daemon restarts.
	sudo systemctl enable -q --now docker
	sudo setfacl -m "u:$(id -un):rw" /var/run/docker.sock
	# uv runs SWE-bench's own Python (the benchmarks: the tasks, grading)
	# and TUA-Bench's setup.
	command -v uv >/dev/null || curl -LsSf https://astral.sh/uv/install.sh | sh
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
