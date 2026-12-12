#!/bin/sh
# Everything that must pass before a push: formatting, lints, and the
# tests by tier (`./test.sh <tier>` for one; all by default):
#   unit      beside the code (in release and in debug), and the repo's checks
#   syscalls  our test programs (tests/syscalls/programs) in the VM against the host
#             (in release and in debug, for overflow and UB checks)
#   commands  base images' commands (tests/commands/commands.json)
#   apps      applications (tests/apps/apps.json)
#   features  nook's own: images' files and layers, live environments, forks,
#             memory, the network, and the `nook` command
# A case's run goes to target/tmp/<tier>/<image>-<name>.out, the tier's table to
# target/tmp/<tier>.md; NOOK_CASE=<name> runs one, slow ones too. It touches no
# docker: a case's expected output is in its json. The slow cases (a browser,
# LibreOffice, a Go build) run with `cargo test --release --test apps -- --ignored`.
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
cargo clippy -p kernook-kernel -p kernook-syscall-programs --target x86_64-unknown-none -- -D warnings
on() { [ "$tier" = all ] || [ "$tier" = "$1" ]; }
if on unit; then
	echo "== unit"
	cargo build --release --bin nook # the live tests drive it
	cargo test --release --lib --bins --test docs --test size --test calls
	cargo test --lib
fi
if on syscalls; then
	echo "== syscalls"
	cargo test --release --test syscalls
	cargo test --test syscalls
fi
for t in commands apps; do
	if on $t; then
		echo "== $t"
		cargo test --release --test $t
		cat target/tmp/$t.md
	fi
done
if on features; then
	echo "== features"
	cargo test --release --test images --test environment --test fork --test memory --test network
	cargo test --release -p kernook-host --test cli --test output
fi
