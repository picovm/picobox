#!/bin/sh
# Install what's missing to build, run, test, and measure nook (Ubuntu host
# with KVM; Linux 6.8 works, 7.0's memory slots are cheaper: docs/vmm.md); then
# `cargo install --locked --path crates/host` installs it. What only the
# benchmarks need (docker and the other runtimes, Harbor) is in the benchmarks' own setup.
set -e
cd "$(dirname "$0")"

. bench/scripts/common.sh # apt_install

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

# Needed for the clock, and
# optional: nook runs without the PMU. KVM's mediated PMU at every boot;
# the parameter is kvm_intel's alone.
if [ -d /sys/module/kvm_intel ]; then
	conf=/etc/modprobe.d/kernook-kvm.conf
	line='options kvm_intel enable_mediated_pmu=1'
	if [ "$(cat $conf 2>/dev/null)" != "$line" ]; then
		echo "$line" | sudo tee $conf >/dev/null
		echo "setup: wrote $conf (needed for the instruction clock)"
	fi
	# The watchdog's perf event keeps a mediated vCPU from running (EBUSY).
	conf=/etc/sysctl.d/90-kernook-nmi-watchdog.conf
	line='kernel.nmi_watchdog = 0'
	if [ "$(cat $conf 2>/dev/null)" != "$line" ]; then
		echo "$line" | sudo tee $conf >/dev/null
		echo "setup: wrote $conf (needed for the instruction clock)"
	fi
	if [ "$(cat /sys/module/kvm_intel/parameters/enable_mediated_pmu)" = N ]; then
		echo "setup: the mediated PMU (needed for the instruction clock) is off until the next boot, or"
		echo "  until kvm_intel is reloaded with every VM closed (lsmod's use count for it 0):"
		echo "  sudo sysctl -w kernel.nmi_watchdog=0 && sudo modprobe -r kvm_intel kvm && sudo modprobe kvm_intel enable_mediated_pmu=1"
	fi
fi
# perf may count the guest's instructions (the instruction count; until the next
# reboot).
[ "$(cat /proc/sys/kernel/perf_event_paranoid)" -le 1 ] || sudo sysctl -q kernel.perf_event_paranoid=1
# Images live in ~/.local/share/kernook; data/, where the benchmark keeps
# its results, links to it.
mkdir -p ~/.local/share/kernook
ln -sfn ~/.local/share/kernook data

# --- state: the host as nook and the clock see it (reads only)
atleast() { [ "$(printf '%s\n' "$1" "$2" | sort -V | head -n1)" = "$1" ]; }
answer() { if "$@"; then echo yes; else echo no; fi; }
rw() { [ -r "$1" ] && [ -w "$1" ]; }
kernel=$(uname -r)
kernel=${kernel%%-*}
if command -v cpuid >/dev/null; then
	pmu=$(cpuid -1 -l 0xa | sed -n 's/.*version ID *= *[^(]*(\([0-9]*\)).*/\1/p')
elif grep -qw arch_perfmon /proc/cpuinfo; then
	pmu='present, version unknown (install cpuid)'
else
	pmu=none
fi
cat <<EOF
setup: state
  kernel               $kernel (at least 6.8, for nook: $(answer atleast 6.8 "$kernel"); 7.0, for the mediated PMU: $(answer atleast 7.0 "$kernel"))
  PMU version          $pmu (the mediated PMU needs 4)
  enable_mediated_pmu  $(cat /sys/module/kvm_intel/parameters/enable_mediated_pmu 2>/dev/null || echo 'no kvm_intel') (Y for the instruction clock)
  kvm enable_pmu       $(cat /sys/module/kvm/parameters/enable_pmu) (Y for the instruction clock)
  nmi_watchdog         $(cat /proc/sys/kernel/nmi_watchdog) (0 for the instruction clock)
  /dev/kvm rw now      $(answer rw /dev/kvm)
  docker socket rw     $(answer rw /var/run/docker.sock) (the suites need it)
EOF
