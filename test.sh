#!/bin/bash
# ./test.sh [tier]: one tier (unit by default; all: every tier but kani,
# fuzz-vmm, fuzz-kernel and stress, about 40 s after an edit to the kernel).
# The times are the tiers' own, once built.
#   lint             fmt and clippy, the guest's code too          10 s
#   unit             the crates' own tests and the docs' links    15 s
#   syscalls         test programs in the VM against native Linux  10 s
#   images           commands and applications in real images      5 s
#   features         pbox end to end                               20 s
#   cli              the pbox command                              15 s
#   kani             picobox-abi's proofs (./setup.sh --dev)       long
#   fuzz-vmm [s]     the VMM's fuzzer (./setup.sh --dev)           2 min
#   fuzz-kernel [s]  Trinity, a syscall fuzzer, on the debug
#     [seed]         kernel (the first run builds its image)       2 min
#   stress [s]       stress-ng in rounds in an environment         1 min
# tests/syscalls and tests/images have their own tiers. tests/pbox covers
# features, cli, fuzz-kernel and stress. They share tests/common. Run
# tests/docs alone with cargo test --test docs, without building a VM.
# A tier builds first, then runs its test binaries at once, each one's
# output shown if it fails; a case that measures the host runs last, alone.
# Slow, internet and native-output cases are #[ignore]d: run them with
# `cargo test --release --test NAME -- --ignored` (PBOX_BLESS=1 rewrites
# native outputs, the same from a debug build).
set -e
cd "$(dirname "$0")"
tier=${1:-unit}
seconds=${2:-60}
# A hung binary ends after 300 s (the slowest takes about 20, but a tier's
# first run pulls its images), the harness having named the case at 60: "has
# been running for over". timeout ends the binary's children too, in a process
# group of its own, which an interrupt misses: it ends with cargo (--pdeathsig).
runner() {
	export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="setpriv --pdeathsig TERM timeout $1"
}
runner 300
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
		cargo fuzz run "$target" "corpus/$target" found -- -max_total_time="$seconds"
	done
	exit
	;;
fuzz-kernel)
	# As long as it's asked to run, and 15 minutes more for its image's
	# first build.
	runner "$((seconds + 900))"
	export PBOX_TRINITY_SECONDS="$seconds" PBOX_TRINITY_SEED="${3:-1}"
	exec cargo test --test fuzz_kernel -- --ignored --nocapture
	;;
stress)
	# As long as it's asked to run, and 5 minutes more.
	runner "$((seconds + 300))"
	export PBOX_STRESS_SECONDS="$seconds"
	exec cargo test --release --test stress -- --ignored --nocapture
	;;
*)
	echo "usage: ./test.sh [lint | unit | syscalls | images | features | cli | kani | fuzz-vmm [seconds] | fuzz-kernel [seconds [seed]] | stress [seconds]]" >&2
	exit 2
	;;
esac
on() { [ "$tier" = all ] || [ "$tier" = "$1" ]; }

logs=$(mktemp -d)
trap 'rm -rf "$logs"' EXIT
jobs=
# Each job is a process group of its own (`set -m`), ended with the script and
# without the script's caller, which may share the script's group.
interrupted() {
	for group in $(jobs -p); do
		kill -- "-$group" 2>/dev/null || true
	done
	exit 1
}
trap interrupted HUP INT TERM
# Report successes as they finish. The parent prints each failed log in full.
start() {
	job=$1
	shift
	set -m
	(
		began=$(date +%s)
		"$@" >"$logs/$job" 2>&1
		echo "ok      $job, $(($(date +%s) - began)) s"
	) </dev/null &
	set +m
	jobs="$jobs $job:$!"
}
finish() {
	failed=
	for job in $jobs; do
		if ! wait "${job#*:}"; then
			name=${job%:*}
			failed="$failed $name"
			echo "FAILED  $name"
			cat "$logs/$name"
		fi
	done
	jobs=
	[ -z "$failed" ] || { echo "failed:$failed" >&2 && exit 1; }
}

# One build per profile. No -p: that would build the crates again with
# each package's own features. Only libraries and syscalls run both ways.
unit=
tests=
debug=
on unit && unit="--lib --bins --test docs --test calls" debug="$debug --lib"
on syscalls && tests="$tests syscalls" debug="$debug --test syscalls"
on images && tests="$tests images"
on features && tests="$tests features environment branch resident"
on cli && tests="$tests cli output teardown"

# These share the debug build directory. The first failure ends the job.
debug_builds() {
	[ -z "$debug" ] || cargo test --no-run $debug
	if on lint; then
		cargo clippy --all-targets -- -D warnings
		cargo clippy -p picobox-kernel -p picobox-init -p tests-syscalls --features tests-syscalls/programs --target x86_64-unknown-none -- -D warnings
	fi
	if on unit; then
		cargo check --manifest-path picobox-vmm/fuzz/Cargo.toml
	fi
}
on lint && cargo fmt --all --check
release=$unit
for test in $tests; do
	release="$release --test $test"
done
[ -z "$release" ] || start release-build cargo test --release --no-run $release
if on lint || [ -n "$debug" ]; then
	start debug-build-and-lint debug_builds
fi
finish

if on unit; then
	start unit cargo test --release $unit
	start unit-debug cargo test --lib
fi
on syscalls && start syscalls-debug cargo test --test syscalls
for test in $tests; do
	[ "$test" = resident ] && continue
	start "$test" cargo test --release --test "$test"
done
finish
if on features; then
	# Alone, a case at a time: it measures the host's memory.
	start resident cargo test --release --test resident -- --test-threads=1
	finish
fi
