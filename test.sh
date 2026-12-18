#!/bin/sh
# ./test.sh [tier]: one tier (unit by default; all: every tier but kani,
# fuzz-vmm, fuzz-kernel and stress, about 40 s after an edit to the kernel).
# The times are the tiers' own, once built.
#   lint             fmt and clippy, the guest's code too          10 s
#   unit             the crates' own tests and the docs' links     5 s
#   syscalls         test programs in the VM against native Linux  10 s
#   images           commands and applications in real images      5 s
#   features         pbox end to end                               20 s
#   cli              the pbox command                              15 s
#   kani             picobox-abi's proofs (./setup.sh --dev)       long
#   fuzz-vmm [s]     the VMM's fuzzer (./setup.sh --dev)           2 min
#   fuzz-kernel [s]  Trinity, a syscall fuzzer, on the debug
#     [seed]         kernel (the first run builds its image)       2 min
#   stress [s]       stress-ng in rounds in an environment         1 min
# The tiers that run the system are crates of tests/: syscalls
# tests/syscalls, images tests/images, features and cli tests/pbox (with
# unit's docs, fuzz-kernel and stress);
# tests/common is what they share.
# A tier builds first, then runs its test binaries at once, each one's
# output shown if it fails; a case that measures the host runs last, alone.
# Slow, internet and native-output cases are #[ignore]d: run them with
# `cargo test --release --test NAME -- --ignored` (PBOX_BLESS=1 rewrites
# native outputs, the same from a debug build).
set -e
cd "$(dirname "$0")"
tier=${1:-unit}
# A hung binary ends after 90 s (the slowest takes 15, or 40 on four cores),
# the harness having named the case at 60: "has been running for over". Not
# so soon until the tier has passed on this host, as its first run pulls its
# images. timeout ends the binary's children too, in a process group of its
# own, which an interrupt misses: it ends with cargo (--pdeathsig).
passed="${XDG_DATA_HOME:-$HOME/.local/share}/picobox-test-store/passed"
limit=90
[ -e "$passed/$tier" ] || limit=600
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="setpriv --pdeathsig TERM timeout $limit"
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
	export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="setpriv --pdeathsig TERM timeout $((${2:-60} + 900))"
	export PBOX_TRINITY_SECONDS="${2:-60}" PBOX_TRINITY_SEED="${3:-1}"
	exec cargo test --test fuzz_kernel -- --ignored --nocapture
	;;
stress)
	# As long as it's asked to run, and 5 minutes more.
	export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="setpriv --pdeathsig TERM timeout $((${2:-60} + 300))" PBOX_STRESS_SECONDS="${2:-60}"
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
trap 'trap "" TERM; kill 0; exit 1' INT TERM # the jobs too
jobs=
# start NAME COMMAND...: the command as a job, its output in a log.
start() {
	job=$1
	shift
	(
		began=$(date +%s)
		code=0
		"$@" >"$logs/$job" 2>&1 || code=$?
		echo "$(($(date +%s) - began)) s" >"$logs/$job.took"
		exit $code
	) &
	jobs="$jobs $job:$!"
}
# finish: every job's end, a line each, and the output of those that failed,
# which end the script.
finish() {
	failed=
	for job in $jobs; do
		name=${job%:*}
		if wait "${job#*:}"; then
			echo "ok      $name, $(cat "$logs/$name.took")"
		else
			failed="$failed $name"
			cat "$logs/$name"
			echo "FAILED  $name, $(cat "$logs/$name.took")"
		fi
	done
	jobs=
	[ -z "$failed" ] || { echo "failed:$failed" >&2 && exit 1; }
}

# The tests of the tiers asked for, by profile. Never with -p: cargo would
# build the crates again with each package's own features.
release=''
debug=''
on unit && release="$release --lib --bins --test docs --test calls" debug="$debug --lib"
on syscalls && release="$release --test syscalls" debug="$debug --test syscalls"
on images && release="$release --test images"
on features && release="$release --test features --test environment --test branch --test resident"
on cli && release="$release --test cli --test output --test teardown"

# What shares the debug profile's build directory, one after another. Each
# with its own ||: `start` runs this where set -e does nothing.
debug_builds() {
	[ -z "$debug" ] || cargo test --no-run $debug || return
	if on lint; then
		cargo clippy --all-targets -- -D warnings || return
		cargo clippy -p picobox-kernel -p picobox-init -p tests-syscalls --features tests-syscalls/programs --target x86_64-unknown-none -- -D warnings || return
	fi
	if on unit; then
		cargo check --manifest-path picobox-vmm/fuzz/Cargo.toml || return
	fi
}
if on lint; then
	cargo fmt --all --check
fi
[ -z "$release" ] || start release-build cargo test --release --no-run $release
if on lint || [ -n "$debug" ]; then
	start debug-build-and-lint debug_builds
fi
finish

if on unit; then
	start unit cargo test --release --lib --bins --test docs --test calls
	start unit-debug cargo test --lib
fi
if on syscalls; then
	start syscalls cargo test --release --test syscalls
	start syscalls-debug cargo test --test syscalls
fi
if on images; then
	start images cargo test --release --test images
fi
if on features; then
	for test in features environment branch; do
		start $test cargo test --release --test $test
	done
fi
if on cli; then
	for test in cli output teardown; do
		start $test cargo test --release --test $test
	done
fi
finish
if on features; then
	# Alone, a case at a time: it measures the host's memory.
	start resident cargo test --release --test resident -- --test-threads=1
	finish
fi
mkdir -p "$passed"
touch "$passed/$tier"
