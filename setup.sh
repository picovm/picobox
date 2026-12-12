#!/bin/sh
# It changes the host (sudo): agents run it only with the user's yes.
# Install what's missing to build, run, test, and measure pbox (Ubuntu host
# with KVM; Linux 6.8 works, 7.0's memory slots are cheaper: docs/vmm.md); then
# `cargo install --locked --path picobox-cli` installs it. What only
# comparing it with other runtimes needs (docker and the others) is not here.
#
#     ./setup.sh [DATA]
#
# DATA, if given, is where the data directory lives (a large disk's
# /mnt/nvme/picobox): ~/.local/share/picobox becomes a link to it.
set -e
place=${1:+$(realpath -m "$1")}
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

if ! command -v rustup >/dev/null; then
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
	. "$HOME/.cargo/env"
fi
# The toolchain pinned in rust-toolchain.toml, with its target (a rustup
# before 1.28 wants it named: Ubuntu hosts came with 1.27).
rustup toolchain install || { rustup self update && rustup toolchain install; }

# KVM for this user. A module reload or a reboot makes /dev/kvm afresh as
# root:kvm 0660 with no ACL, so access lasts only through the kvm group,
# which takes at the next login; until then the device is opened to all.
if ! [ -e /dev/kvm ]; then
	echo "setup: no /dev/kvm: virtualization is off in the firmware, or kvm_intel/kvm_amd isn't loaded" >&2
	exit 1
fi
user=$(id -un)
if ! id -nG "$user" | grep -qw kvm; then
	sudo usermod -aG kvm "$user"
	echo "setup: added $user to group kvm; it takes at the next login"
fi
if ! [ -r /dev/kvm ] || ! [ -w /dev/kvm ]; then
	sudo chmod 666 /dev/kvm
	echo "setup: /dev/kvm opened to all until it is next made (module reload, reboot)"
fi

# pbox may count the guest's instructions (--stat, --sample, --trace,
# its own counter, perf_event_open; until the next reboot).
[ "$(cat /proc/sys/kernel/perf_event_paranoid)" -le 1 ] || sudo sysctl -q kernel.perf_event_paranoid=1
# A guest's ping socket is the host's, made as pbox's user (its group in
# net.ipv4.ping_group_range; some hosts have "1 0", none: docs/network.md),
# until the next reboot.
read -r low high < /proc/sys/net/ipv4/ping_group_range
gid=$(id -g)
{ [ "$low" -le "$gid" ] && [ "$gid" -le "$high" ]; } || sudo sysctl -q net.ipv4.ping_group_range="0 2147483647"
# Images live in ~/.local/share/picobox; data/, where the benchmark keeps
# its results, links to it.
if [ "$place" ]; then
	data=~/.local/share/picobox
	if [ -d "$data" ] && [ ! -L "$data" ] && [ "$(ls -A "$data")" ]; then
		echo "setup: $data is a directory with files in it: move them to $place first" >&2
		exit 1
	fi
	[ -L "$data" ] || [ ! -d "$data" ] || rmdir "$data" # empty, checked above
	mkdir -p "$place" ~/.local/share
	ln -sfn "$place" "$data"
fi
mkdir -p ~/.local/share/picobox
ln -sfn ~/.local/share/picobox data

# --- state: the host as pbox sees it (reads only)
atleast() { [ "$(printf '%s\n' "$1" "$2" | sort -V | head -n1)" = "$1" ]; }
answer() { if "$@"; then echo yes; else echo no; fi; }
rw() { [ -r "$1" ] && [ -w "$1" ]; }
kernel=$(uname -r)
kernel=${kernel%%-*}
cat <<EOF
setup: state
  kernel               $kernel (at least 6.8, for pbox: $(answer atleast 6.8 "$kernel"))
  /dev/kvm rw now      $(answer rw /dev/kvm)
  docker socket rw     $(answer rw /var/run/docker.sock) (the suites need it)
EOF
