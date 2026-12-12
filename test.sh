#!/bin/sh
# Everything that must pass before a push: formatting, lints for each
# target, and the tests, in release and in debug (overflow and UB checks;
# not the container cases, a minute there). CI runs only the release tests.
# With --all (after changing containers.json, the importer, or the kernel
# in depth), also the slow container cases and podman's checks of the
# cases' expected outputs and of each image's flattened tree (a minute;
# podman comes with ./setup.sh --all).
set -e
cd "$(dirname "$0")"
if [ "$1" = --all ] && ! command -v podman >/dev/null; then
	echo "--all needs podman: ./setup.sh --all" >&2
	exit 1
fi
cargo fmt --all --check
cargo clippy --release --all-targets -- -D warnings
# One cargo per step: each waits for the lock on ~/.cargo, shared by every
# checkout on the host.
cargo clippy -p worldline-kernel -p worldline-guest-tests --target x86_64-unknown-none -- -D warnings
cargo test --lib --test programs
cargo test --release -- $([ "$1" = --all ] && echo --include-ignored)
cat target/tmp/containers.md # what each container case did
