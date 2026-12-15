#!/bin/sh
# ./test.sh [tier]: one tier (unit by default; all: every tier but kani,
# fuzz-vmm, fuzz-kernel and stress).
#   lint             fmt and clippy, the guest's code too          1 min
#   unit             the crates' own tests and the docs' links     1 min
#   syscalls         test programs in the VM against native Linux  1 min
#   images           commands and applications in real images      20 s
#   features         pbox end to end                               1 min
#   cli              the pbox command                              30 s
#   kani             picobox-abi's proofs (./setup.sh --dev)       long
#   fuzz-vmm [s]     the VMM's fuzzer (./setup.sh --dev)           2 min
#   fuzz-kernel [s]  Trinity, a syscall fuzzer, on the debug
#     [seed]         kernel (the first run builds its image)       2 min
#   stress [s]       stress-ng in rounds in an environment         1 min
# The tiers that run the system are crates of tests/: syscalls
# tests/syscalls, images tests/images, features and cli tests/pbox (with
# unit's docs, fuzz-kernel and stress);
# tests/common is what they share.
# Slow, internet and native-output cases are #[ignore]d: run them with
# `cargo test --release --test NAME -- --ignored` (PBOX_BLESS=1 rewrites
# native outputs, the same from a debug build).
set -e
cd "$(dirname "$0")"
# A hung test fails after 5 minutes.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="timeout 300"
tier=${1:-unit}
case $tier in
all | lint | unit | syscalls | images | features | cli) ;;
kani)
	cargo kani --version >/dev/null 2>&1 || { echo "run ./setup.sh --dev" >&2 && exit 2; }
	# Three at once: a harness peaks at about 6 GB.
	exec cargo kani -p picobox-abi -Z stubbing -j 3 --output-format=terse
	;;
fuzz-vmm)
	cargo fuzz --version >/dev/null 2>&1 || { echo "run ./setup.sh --dev" >&2 && exit 2; }
	cd picobox-vmm/fuzz
	# New inputs go to corpus/; found/ is only read.
	for target in calls vmm; do
		mkdir -p "corpus/$target"
		cargo fuzz run "$target" "corpus/$target" found -- -max_total_time="${2:-60}"
	done
	exit
	;;
fuzz-kernel)
	# As long as it's asked to run, and 15 minutes more for its image's
	# first build.
	export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="timeout $((${2:-60} + 900))"
	export PBOX_TRINITY_SECONDS="${2:-60}" PBOX_TRINITY_SEED="${3:-1}"
	exec cargo test --test fuzz_kernel -- --ignored --nocapture
	;;
stress)
	# As long as it's asked to run, and 5 minutes more.
	export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="timeout $((${2:-60} + 300))" PBOX_STRESS_SECONDS="${2:-60}"
	exec cargo test --release --test stress -- --ignored --nocapture
	;;
*)
	echo "usage: ./test.sh [lint | unit | syscalls | images | features | cli | kani | fuzz-vmm [seconds] | fuzz-kernel [seconds [seed]] | stress [seconds]]" >&2
	exit 2
	;;
esac
on() { [ "$tier" = all ] || [ "$tier" = "$1" ]; }
if on lint; then
	cargo fmt --all --check
	cargo clippy --release --all-targets -- -D warnings
	cargo clippy -p picobox-kernel -p picobox-init -p tests-syscalls --features tests-syscalls/programs --target x86_64-unknown-none -- -D warnings
fi
if on unit; then
	cargo test --release --lib --bins --test docs --test calls
	cargo test --lib
	cargo check --manifest-path picobox-vmm/fuzz/Cargo.toml
fi
if on syscalls; then
	cargo test --release -p tests-syscalls
	cargo test -p tests-syscalls
fi
if on images; then
	cargo test --release -p tests-images
fi
if on features; then
	cargo test --release -p tests-pbox --test features --test environment --test branch
	# One case at a time: it measures the host's memory.
	cargo test --release -p tests-pbox --test resident -- --test-threads=1
fi
if on cli; then
	cargo test --release -p tests-pbox --test cli --test output --test teardown
fi
