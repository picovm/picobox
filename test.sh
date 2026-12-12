#!/bin/sh
# Run the test apps in the VM. Most must behave exactly as they do natively
# on the host (same stdout and exit code); some must make the kernel panic.

VMM=target/release/vmm
KERNEL=target/aarch64-unknown-none-softfloat/release/kernel
failed=0

check() {
	if [ "$2" = "$3" ]; then
		echo "ok    $1"
	else
		echo "FAIL  $1"
		failed=1
	fi
}

same_as_host() {
	native=$("apps/$1"; echo "exit $?")
	vm=$("$VMM" "$KERNEL" "apps/$1" 2>/dev/null; echo "exit $?")
	check "$1" "$native" "$vm"
}

kernel_panics() {
	vm=$("$VMM" "$KERNEL" "apps/$1" 2>/dev/null; echo "exit $?")
	check "$1" "panic" "$(echo "$vm" | grep -q 'kernel panicked' && echo panic)"
}

same_as_host hello
same_as_host enosys
same_as_host regs
same_as_host bigwrite
kernel_panics udf
kernel_panics timer

exit $failed
