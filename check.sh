#!/bin/sh
# Everything that must pass before a push (CI runs it too): formatting,
# lints for each target, and the tests in release and, for the kernel's
# own tests, debug (overflow and UB checks; the container cases take a
# minute there, against seconds in release).
set -e
cd "$(dirname "$0")"
cargo fmt --all --check
cargo clippy --release --all-targets -- -D warnings
cargo clippy -p worldline-kernel --target x86_64-unknown-none -- -D warnings
cargo clippy -p worldline-guest-tests --target x86_64-unknown-none -- -D warnings
cargo test --test programs --test import
cargo test --release
