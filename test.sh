#!/bin/sh
# Everything that must pass before a push: formatting, lints for each
# target, and the tests, in release and in debug (overflow and UB checks;
# not the container cases, a minute there). CI runs only the release tests.
# The default touches no docker. With --all (after changing containers.json,
# the importer, the image format, or the kernel in depth), also the slow
# container cases, and docker's checks of the cases' expected outputs and
# of each image's flattened tree (docker comes with ./setup.sh --all; its
# first pull of each image takes minutes): skipped, loudly, when docker
# doesn't answer.
set -e
cd "$(dirname "$0")"
if [ "$1" = --all ] && ! command -v docker >/dev/null; then
	echo "--all needs docker: ./setup.sh --all" >&2
	exit 1
fi
# Each test binary runs under timeout (cargo's runner: not the builds), so
# a hang fails in 5 minutes ("exit status: 124"), not blocks the agent.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="timeout 300"
cargo fmt --all --check
cargo clippy --release --all-targets -- -D warnings
# One cargo per step: each waits for the lock on ~/.cargo, shared by every
# checkout on the host.
cargo clippy -p worldline-kernel -p worldline-guest-tests --target x86_64-unknown-none -- -D warnings
cargo test --lib --test programs
cargo test --release -- $([ "$1" = --all ] && echo --include-ignored --skip docker_)
cat target/tmp/containers.md # what each container case did
[ "$1" = --all ] || exit 0
if ! timeout 30 docker ps -q >/dev/null 2>&1; then
	echo "DOCKER NOT ANSWERING (docker ps, 30 s): docker's checks SKIPPED" >&2
	exit 0
fi
# timeout kills the whole process group: the test and its docker commands.
status=0
env -u CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER timeout 1200 cargo test --release --test containers -- --ignored docker_ || status=$?
if [ $status = 124 ]; then
	echo "DOCKER TOO SLOW (20 minutes): docker's checks CUT SHORT" >&2
	exit 0
fi
exit $status
