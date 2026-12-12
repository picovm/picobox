#!/bin/sh
# Everything that must pass before a push: formatting, lints for each
# target, and the tests, in release and in debug (overflow and UB checks;
# not the container cases, a minute there). CI runs only the release tests.
# With --all (after changing containers.json, the importer, or the kernel
# in depth), also the slow container cases and podman's checks of the
# cases' expected outputs and of each image's flattened tree (a minute).
set -e
cd "$(dirname "$0")"
cargo fmt --all --check
cargo clippy --release --all-targets -- -D warnings
cargo clippy -p worldline-kernel --target x86_64-unknown-none -- -D warnings
cargo clippy -p worldline-guest-tests --target x86_64-unknown-none -- -D warnings
cargo test --lib --test programs
cargo test --release -- $([ "$1" = --all ] && echo --include-ignored)
cat target/tmp/containers.md # what each container case did
