#!/bin/sh
# Everything that must pass before a push: formatting, lints, and the
# tests by tier (`./test.sh unit|vm|e2e` for one; all by default):
#   unit  the tests beside the code (in release and in debug), and the
#         repository's checks (docs, size)
#   vm    in the VM: our test programs against the host (tests/vm/programs.rs,
#         in release and in debug, for overflow and UB checks), real images'
#         files and runs, live environments, forks, memory, and `nook` itself
#   e2e   the cases of tests/containers.json (each case's output in
#         target/tmp/cases/, the table in target/tmp/cases.md; NOOK_CASE=<name>
#         runs one, slow ones too) and the network through real servers
# It touches no docker: a case's expected output is in containers.json. The
# slow cases (a browser, LibreOffice, a Go build) run with
# `cargo test --release --test cases -- --ignored`.
set -e
cd "$(dirname "$0")"
# Each test binary runs under timeout (cargo's runner: not the builds), so
# a hang fails in 5 minutes ("exit status: 124"), not blocks the agent.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="timeout 300"
tier=${1:-all}
cargo fmt --all --check
# The host's crates, then the guest's: the kernel and the test programs build
# for bare metal (x86_64-unknown-none), which one cargo can't give some
# crates and not others. Release, so the tests below reuse the build.
cargo clippy --release --all-targets -- -D warnings
cargo clippy -p kernook-kernel -p kernook-guest-tests --target x86_64-unknown-none -- -D warnings
if [ "$tier" = all ] || [ "$tier" = unit ]; then
	echo "== unit"
	cargo test --release --lib --bins --test docs --test size
	cargo test --lib
fi
if [ "$tier" = all ] || [ "$tier" = vm ]; then
	echo "== vm"
	cargo test --release --test programs --test images --test environment --test fork --test memory
	cargo test --release -p kernook-host --test cli
	cargo test --test programs
fi
if [ "$tier" = all ] || [ "$tier" = e2e ]; then
	echo "== e2e"
	cargo test --release --test cases --test network
	cat target/tmp/cases.md
fi
