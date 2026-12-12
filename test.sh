#!/bin/sh
# Everything that must pass before a push: formatting, lints for each
# target, and the tests, in release and in debug (overflow and UB checks;
# not the container cases, a minute there). CI runs only the release tests.
# It touches no docker: a container case's expected output is written in
# tests/containers.json. The slow container cases (LibreOffice, Playwright)
# are ignored here: `cargo test --release --test containers -- --ignored`
# runs them, after changing them or what they need.
set -e
cd "$(dirname "$0")"
# Each test binary runs under timeout (cargo's runner: not the builds), so
# a hang fails in 5 minutes ("exit status: 124"), not blocks the agent.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="timeout 300"
cargo fmt --all --check
cargo clippy --release --all-targets -- -D warnings
# One cargo per step: each waits for the lock on ~/.cargo, shared by every
# checkout on the host.
cargo clippy -p kernook-kernel -p kernook-guest-tests --target x86_64-unknown-none -- -D warnings
cargo test --lib --test programs
cargo test --release
cat target/tmp/containers.md # what each container case did
