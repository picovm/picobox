#!/bin/sh
# Formatting, lints, and the tests by tier: `./test.sh [tier]`, `unit` by
# default; `all` runs every tier but host.
#
#   tier      what it runs                               needs, costs
#   unit      tests beside the code (release, debug),    KVM; minutes
#             the repository's checks
#   syscalls  the test programs (tests/syscalls/         KVM; minutes
#             programs) in the VM against what they give
#             natively (tests/syscalls/expected), release
#             and debug
#   host      that tests/syscalls/expected is still the  only when asked;
#             host's (PBOX_BLESS=1 rewrites it)          not in `all`
#   commands  base images' commands                      pulls several GB
#             (tests/commands/commands.json)
#   apps      applications (tests/apps/apps.json)        pulls several GB
#   features  pbox's own: images, live environments,     pulls some images
#             branches, memory, the network, the CLI,
#             the Python binding
#
# Each job's output goes to target/tmp/test/<job>.log, a case's run to
# target/tmp/<tier>/<image>-<name>.out, the commands and apps tiers'
# table of cases to target/tmp/<tier>.md. PBOX_CASE=<name> runs one case,
# slow ones too. Slow cases (a browser, LibreOffice, a Go build) run with
# `cargo test --release --test apps -- --ignored`; those that reach the
# internet (DNS upstream, PyPI) with
# `cargo test --release --test network -- --ignored`. Once the images are
# pulled, nothing else leaves this host.
set -e
cd "$(dirname "$0")"
# Each test binary runs under timeout (cargo's runner: not the builds), so
# a hang fails in 5 minutes ("exit status: 124"), not blocks the caller;
# and tests/data.sh.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="timeout 300 $PWD/tests/data.sh"
tier=${1:-unit}
case $tier in
unit | syscalls | host | commands | apps | features | all) ;;
*)
	echo "usage: ./test.sh [unit | syscalls | host | commands | apps | features | all]" >&2
	exit 2
	;;
esac
on() { [ "$tier" = all ] || [ "$tier" = "$1" ]; }
logs=target/tmp/test
clippy=${CARGO_TARGET_DIR:-target}/clippy
rm -rf $logs
mkdir -p $logs
cargo fmt --all --check
# Shell scripts at shellcheck's warnings. SC2046: $(...) split into words
# is how they build commands. Those without #! are a guest's `sh -c`
# text, whose failed cd fails its run anyway (SC2164).
sc="uvx --from shellcheck-py shellcheck -S warning -e SC2046"
$sc $(git grep -l '^#!' -- '*.sh')
$sc -s sh -e SC2164 $(git grep -L '^#!' -- '*.sh')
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
# and test programs of its own, in the target directory's clippy/.)
lints() {
	cargo clippy --target-dir "$clippy" --release --all-targets -- -D warnings &&
		cargo clippy --target-dir "$clippy" -p picobox-kernel -p picobox-syscall-programs \
			--target x86_64-unknown-none -- -D warnings
}
job clippy lints
# Beside the release build; the debug tests' jobs then find it done.
if on unit || on syscalls; then
	job build-debug cargo test --no-run --lib --test syscalls
fi
cargo build --release --bin pbox --bin pbox-images # tests that drive the binary run it
cargo test --release --no-run
if on syscalls; then
	job syscalls cargo test --release --test syscalls
	job syscalls-debug cargo test --test syscalls
fi
if [ "$tier" = host ]; then
	job host cargo test --release --test syscalls -- --ignored expected_is_the_hosts
fi
for t in commands apps; do
	if on $t; then
		job $t cargo test --release --test $t
	fi
done
if on features; then
	for t in images environment branch memory python; do
		job $t cargo test --release --test $t
	done
fi
finish
# Then these, with little beside them: their cases race real time (the
# network's servers, `pbox`'s teardown, a spin's timing), which load
# loses more often: network's cases still flake under load.
if on unit; then
	job unit cargo test --release --lib --bins --test docs --test calls
	job unit-debug cargo test --lib
fi
if on features; then
	for t in network cli output teardown; do
		job $t cargo test --release --test $t
	done
fi
finish
# Last, alone and a case at a time: resident.rs measures what the host
# holds of a VM (smaps), which a loaded host's memory pressure and 2 MiB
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
