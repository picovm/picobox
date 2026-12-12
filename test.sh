#!/bin/sh
# ./test.sh [tier]: formatting, lints and one tier's tests (unit by default; all: every tier
# but kani and trinity). Cost on 6 cores, images pulled; a cold build adds about 3 minutes:
#   unit         the tests beside the code (release and debug), the repository's checks  1 min
#   syscalls     tests/syscalls/programs in the VM against their native output           1 min
#   images       base images' commands and applications (tests/images/images.json)       10 s
#   features     pbox's own: layers, environments, forks, memory, network, CLI           2 min
#   kani         picobox-abi's proofs, alone (./setup.sh --dev)                          long
#   trinity [s]  alone: Trinity on the debug kernel, s seconds of guest time (60);       2 min
#                needs docker
# Not run here: the native outputs (`cargo test --release --test syscalls -- --ignored`,
# PBOX_BLESS=1 rewrites them), slow cases (`--test images -- --ignored`), the internet's
# (`--test network -- --ignored`), the VMM's fuzzer (`cargo fuzz run calls` in picobox-vmm/fuzz).
set -e
cd "$(dirname "$0")"
# A hung test binary fails in 5 minutes (exit 124); tests/data.sh gives it its data directory.
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="timeout 300 $PWD/tests/data.sh"
tier=${1:-unit}
case $tier in
all | unit | syscalls | images | features) ;;
kani)
	cargo kani --version >/dev/null 2>&1 || { echo "run ./setup.sh --dev" >&2 && exit 2; }
	exec cargo kani -p picobox-abi -Z stubbing
	;;
trinity) exec tests/trinity.sh "${2:-60}" ;;
*)
	echo "usage: ./test.sh [unit | syscalls | images | features | kani | trinity [seconds]]" >&2
	exit 2
	;;
esac
on() { [ "$tier" = all ] || [ "$tier" = "$1" ]; }
cargo fmt --all --check
cargo clippy --release --all-targets -- -D warnings
cargo clippy -p picobox-kernel -p picobox-syscall-programs --target x86_64-unknown-none -- -D warnings
if on unit; then
	cargo test --release --lib --bins --test docs --test calls
	cargo test --lib
	cargo check --manifest-path picobox-vmm/fuzz/Cargo.toml
fi
if on syscalls; then
	cargo test --release --test syscalls
	cargo test --test syscalls
fi
if on images; then
	cargo test --release --test images
fi
if on features; then
	cargo test --release --test layers --test environment --test branch --test memory \
		--test network --test python --test cli --test output --test teardown
	# Alone and a case at a time: it measures what the host holds of a VM.
	cargo test --release --test resident -- --test-threads=1
fi
