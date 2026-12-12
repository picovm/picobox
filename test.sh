#!/bin/sh
# Everything that must pass before a push: formatting, lints, and the
# tests by tier (`./test.sh <tier>` for one; all by default):
#   unit      beside the code (in release and in debug), and the repo's checks
#   syscalls  our test programs (tests/syscalls/programs) in the VM against what
#             they give natively, kept in tests/syscalls/expected (in release
#             and in debug, for overflow and UB checks)
#   host      checks those files are still the host's, the programs run
#             natively: before a push that touches them (PBOX_BLESS=1 rewrites
#             the files; a new program's, an empty one, first)
#   commands  base images' commands (tests/commands/commands.json)
#   apps      applications (tests/apps/apps.json)
#   features  pbox's own: images' files and layers, live environments, forks,
#             memory, the network, the `pbox` command, and the Python binding
# The lints and (for unit and syscalls) the debug build run as jobs beside
# the release build; then the tests, as jobs (a binary each, unit's
# together), all at once in two waves: the rest, then those whose cases
# race real time (measured, "test.sh"); then resident, alone. A
# job's output goes to target/tmp/test/<job>.log; a line per job says
# whether it passed and in how long, and a failed one's log follows at
# the end.
# A case's run goes to target/tmp/<tier>/<image>-<name>.out, the tier's table to
# target/tmp/<tier>.md; PBOX_CASE=<name> runs one, slow ones too. It touches no
# docker: a case's expected output is in its json. The slow cases (a browser,
# LibreOffice, a Go build) run with `cargo test --release --test apps -- --ignored`.
# Once the images are pulled (into data/), nothing here reaches beyond this
# host; the internet's cases (DNS upstream, PyPI) run with
# `cargo test --release --test network -- --ignored`, before a push that
# touches socket.rs, net.rs, or picobox-host's respond.rs. Harbor's trials of a
# task built by docker (one cancelled in its build, one evicted as it stops,
# one past its build timeout) run on the host's docker and its load: `cargo
# test --release -p <benchmark crate> --lib -- --ignored an_image_whose
# an_evicted_image a_build_past`, before a push that touches the benchmark harness or
# how pbox.py tags its images.
set -e
cd "$(dirname "$0")"
# Each test binary runs under timeout (cargo's runner: not the builds), so
# a hang fails in 5 minutes ("exit status: 124"), not blocks the agent;
# and with a data directory of its own (tests/data.sh), its images
# PBOX_DATA's if set (an absolute path), else the tests' own store,
# ~/.cache/picobox-test-store, hard-linked on first use from the user's
# (the images the tests' code names alone; rm -rf it to fill it again,
# or to free what the user's gc removed of them):
# never the user's data directory unless PBOX_DATA names it.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="timeout 300 $PWD/tests/data.sh"
tier=${1:-all}
on() { [ "$tier" = all ] || [ "$tier" = "$1" ]; }
logs=target/tmp/test
rm -rf $logs
mkdir -p $logs
cargo fmt --all --check
# `job <name> <command>`: run in the background, its output in its log and
# its seconds in its .time.
jobs=
job() {
	name=$1
	shift
	(
		start=$(date +%s)
		status=0
		"$@" || status=$?
		echo $(($(date +%s) - start)) > $logs/$name.time
		exit $status
	) > $logs/$name.log 2>&1 &
	jobs="$jobs $name:$!"
}
failed=
# Wait for the jobs started so far, a line each.
finish() {
	for j in $jobs; do
		name=${j%:*}
		if wait "${j#*:}"; then
			echo "ok      $name ($(cat $logs/$name.time) s)"
		else
			echo "FAILED  $name ($(cat $logs/$name.time) s)"
			failed="$failed $name"
		fi
	done
	jobs=
}
# Ended early (a build failed, or ^C), the script ends its jobs too, each
# one's processes, found by parent: no signal to the script reaches them
# (background jobs ignore ^C, and timeout, cargo's runner, puts each test
# binary in a process group of its own).
tree() {
	echo "$1"
	for child in $(pgrep -P "$1"); do
		tree "$child"
	done
}
stop() {
	for j in $jobs; do
		kill $(tree "${j#*:}") 2>/dev/null || true
	done
}
trap stop EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# In a target directory of their own, so that they and the builds don't
# wait on each other's lock (cargo's is per profile: release's and
# debug's builds go at once). The host's crates, then the guest's: the
# kernel and the test programs build for bare metal (x86_64-unknown-none),
# which one cargo can't give some crates and not others. (The first builds
# them too, as artifact dependencies, through clippy's driver: a kernel
# and test programs of its own, in target/clippy.)
lints() {
	cargo clippy --target-dir target/clippy --release --all-targets -- -D warnings &&
		cargo clippy --target-dir target/clippy -p picobox-kernel -p picobox-syscall-programs \
			--target x86_64-unknown-none -- -D warnings
}
job clippy lints
# Beside the release build; the debug tests' jobs then find it done.
if on unit || on syscalls; then
	job build-debug cargo test --no-run --lib --test syscalls
fi
cargo build --release --bin pbox # the benchmarks' live.rs tests drive it
cargo test --release --no-run
if on syscalls; then
	job syscalls cargo test --release --test syscalls
	job syscalls-debug cargo test --test syscalls
fi
if on host; then
	job host cargo test --release --test syscalls -- --ignored expected_is_the_hosts
fi
for t in commands apps; do
	if on $t; then
		job $t cargo test --release --test $t
	fi
done
if on features; then
	for t in images environment fork memory python; do
		job $t cargo test --release --test $t
	done
fi
finish
# Then these, with little beside them: their cases race real time (the
# network's servers, `pbox`'s teardown, the benchmark's spin), which load loses
# more often: network's cases still flake (a known gap in
# the evaluation and tests).
if on unit; then
	job unit cargo test --release --lib --bins --test docs --test size --test calls
	job unit-debug cargo test --lib
fi
if on features; then
	for t in network cli output teardown; do
		job $t cargo test --release --test $t
	done
fi
finish
# Last, alone and a case at a time: resident.rs measures what the host
# holds of a VM (smaps), which a loaded host's memory pressure and huge
# pages change.
if on features; then
	job resident cargo test --release --test resident -- --test-threads=1
fi
finish
for t in commands apps; do
	if on $t && ! echo "$failed" | grep -qw $t; then
		cat target/tmp/$t.md
	fi
done
for name in $failed; do
	echo "== $name failed: $logs/$name.log"
	cat $logs/$name.log
done
[ -z "$failed" ]
