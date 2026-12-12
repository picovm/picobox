#!/bin/sh
# Install what's missing to build, run, test, and measure nook (Ubuntu host
# with KVM and Linux 7.0, not 24.04's stock 6.8: docs/vmm.md); then
# `cargo install --locked --path crates/host` installs it.
# With --all, also the runtimes ./test.sh --all and the benchmark compare
# against: podman, docker, gVisor, and Kata.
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
	command -v zstd >/dev/null || missing="$missing zstd" # Kata's release
	apt_install $missing
	# Kata Containers (a KVM microVM per container) from its static release,
	# pinned as gVisor is, under /opt/kata with its containerd shim on the
	# PATH: the route its docs give for docker (kata-manager.sh would
	# replace containerd too).
	kata=4.3.1
	if ! /opt/kata/runtime-rs/bin/containerd-shim-kata-v2 --version 2>/dev/null | grep -q "$kata"; then
		curl -fsSL "https://github.com/kata-containers/kata-containers/releases/download/$kata/kata-static-$kata-amd64.tar.zst" |
			zstd -dc | sudo tar -C / -x
		sudo ln -sf /opt/kata/runtime-rs/bin/containerd-shim-kata-v2 /usr/local/bin/containerd-shim-kata-v2
	fi
	# Kata on Cloud Hypervisor too (its default, kata, is QEMU): a shim of
	# its own name. The shim takes only its default configuration's path
	# (KATA_CONF_FILE naming another shipped one is refused), so it runs in
	# a mount namespace of its own where that path is Cloud Hypervisor's.
	conf=/opt/kata/share/defaults/kata-containers/runtime-rs
	printf '#!/bin/sh\nexec unshare -m sh -c '"'"'mount --bind %s/configuration-clh-runtime-rs.toml %s/configuration.toml && exec /opt/kata/runtime-rs/bin/containerd-shim-kata-v2 "$@"'"'"' sh "$@"\n' "$conf" "$conf" |
		sudo tee /usr/local/bin/containerd-shim-kata-clh-v2 >/dev/null
	sudo chmod +x /usr/local/bin/containerd-shim-kata-clh-v2
	# All as docker runtimes (Harbor's kata environment takes any:
	# --ek kata_runtime=runsc), merged into the daemon's config, which a
	# SIGHUP reloads with no restart: running containers go on. gVisor
	# writes the container's files through to the host (--overlay2=none),
	# or docker cp, which Harbor's logs come out by, doesn't see them.
	sudo python3 -c '
import json, os
p = "/etc/docker/daemon.json"
c = json.load(open(p)) if os.path.exists(p) else {}
c.setdefault("runtimes", {}).update({
    "kata": {"runtimeType": "io.containerd.kata.v2"},
    "kata-clh": {"runtimeType": "io.containerd.kata-clh.v2"},
    "runsc": {"path": "/usr/bin/runsc", "runtimeArgs": ["--overlay2=none"]},
})
os.makedirs("/etc/docker", exist_ok=True)
json.dump(c, open(p, "w"), indent=2)
'
	# Docker's daemon (rootful), and its socket for us alone: an ACL takes
	# effect at once, where the docker group needs a new login; it is
	# root's power, as sudo already is. Until the daemon restarts.
	sudo systemctl enable -q --now docker
	sudo kill -HUP "$(pidof dockerd)" # the runtimes above
	# Podman's API socket, which Harbor's podman environment's compose needs.
	systemctl --user enable -q --now podman.socket
	sudo setfacl -m "u:$(id -un):rw" /var/run/docker.sock
	# uv runs SWE-bench's own Python (the benchmarks: the tasks, grading)
	# and TUA-Bench's setup.
	command -v uv >/dev/null || curl -LsSf https://astral.sh/uv/install.sh | sh
	# Harbor (a benchmark runner), pinned.
	"$(command -v uv || echo ~/.local/bin/uv)" tool install -q harbor==0.25.0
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
