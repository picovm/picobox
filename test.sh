#!/bin/sh
# Everything that must pass before a push: formatting, lints for each
# target, and the tests: in release, all of them, including podman's checks
# of the container cases' expected outputs and of each image's flattened
# tree; in debug (overflow and UB checks), all but the container cases (a
# minute there). CI runs only the release tests.
set -e
cd "$(dirname "$0")"
cargo fmt --all --check
cargo clippy --release --all-targets -- -D warnings
cargo clippy -p worldline-kernel --target x86_64-unknown-none -- -D warnings
cargo clippy -p worldline-guest-tests --target x86_64-unknown-none -- -D warnings
cargo test --lib --test programs
cargo test --release -- --include-ignored
cat target/tmp/containers.md # what each container case did
