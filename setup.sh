#!/bin/sh
# It changes the host (sudo): agents run it only with the user's yes.
# Install what's missing to build, run, test, and measure nook (Ubuntu host
# with KVM; Linux 6.8 works, 7.0's memory slots are cheaper: docs/vmm.md); then
# `cargo install --locked --path kernook-cli` installs it. What only the
# benchmarks need (docker and the other runtimes, Harbor) is in the benchmarks' own setup.
set -e
cd "$(dirname "$0")"

. bench/setup/common.sh # apt_install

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

# nook may count the guest's instructions (--stat, --sample, --trace,
# the instruction count: nook's own counter, perf_event_open; until the next
# reboot).
[ "$(cat /proc/sys/kernel/perf_event_paranoid)" -le 1 ] || sudo sysctl -q kernel.perf_event_paranoid=1
# Images live in ~/.local/share/kernook; data/, where the benchmark keeps
# its results, links to it.
mkdir -p ~/.local/share/kernook
ln -sfn ~/.local/share/kernook data

# --- state: the host as nook sees it (reads only)
atleast() { [ "$(printf '%s\n' "$1" "$2" | sort -V | head -n1)" = "$1" ]; }
answer() { if "$@"; then echo yes; else echo no; fi; }
rw() { [ -r "$1" ] && [ -w "$1" ]; }
kernel=$(uname -r)
kernel=${kernel%%-*}
cat <<EOF
setup: state
  kernel               $kernel (at least 6.8, for nook: $(answer atleast 6.8 "$kernel"))
  /dev/kvm rw now      $(answer rw /dev/kvm)
  docker socket rw     $(answer rw /var/run/docker.sock) (the suites need it)
EOF
