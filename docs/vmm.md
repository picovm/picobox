# The VMM: the boundary

`crates/vmm` turns KVM into the smallest machine our kernel needs: one
vCPU, guest RAM, the image mapped read-only, and seven registers through
which the guest asks the host for anything. It is the security boundary:
whatever the guest does, it reaches the host only through those
registers. About 750 lines; `crates/abi` holds the constants both sides
share.

## The boundary

The VMM (`crates/vmm`) is the security boundary; the guest kernel
(`crates/kernel`) is not. The kernel trusts the program: syscall pointers
are not checked, and the program could take over the kernel. That is safe
for the host, but a program that took over the kernel could break
determinism, e.g. by reading the real time stamp counter.

Before the guest starts, the host gives it the kernel binary, the boot
block (the image's length, the wall clock at boot, flags, argv, envp, and
cwd), and the image. The image is the only host
data the guest reads, by design: no host mounts or shared directories. A
program's files are the image plus what it writes, all in guest memory, so
nothing on the host changes under it and a fork of the VM forks its files.
At run time the guest writes output, kernel messages, and its exit, reads
stdin (with `wl run -i`, and in a live environment, where stdin carries
the commands), uses the network, and gives freed memory back.
That is the VMM's whole interface: seven MMIO registers (`crates/abi`),
with data passed in `IO_BUF` (64 KiB of guest RAM), so each request is one
VM exit:

| Register | Meaning |
|---|---|
| `STDOUT` | the program's output (fd 1): the u64 written is how much of `IO_BUF` to print |
| `STDERR` | its errors (fd 2), the same way: `wl run` keeps them apart, as `docker run` does |
| `LOG` | kernel messages, the same way; `wl` shows them on stderr only with `WL_LOG=1`, so a program's output is its own, as under docker |
| `STDIN` | read stdin: at most the u64 written; the VMM puts the count (u64, 0 at the end), the host's time when it came (or 0), and the bytes in `IO_BUF` |
| `NET` | a network request (connect, send, receive, shut down, close, wait) of the u64 written bytes in `IO_BUF`; the VMM puts the answer there, with the host's time |
| `RELEASE` | free frames the host may take back: the u64 written is how many bytes of their addresses are in `IO_BUF` (see `memory.md`) |
| `EXIT` | the VM is done: the u64 written is the program's exit code, or 256 if the kernel panicked (after logging why; `wl` then exits 255) |

Any other exit (another address, port I/O, a read) ends the VM with an
error. The VMM's state is one struct, `Vm` (`crates/vmm/src/lib.rs`): the
vCPU, the KVM VM, guest RAM, and the image it maps; everything else (the
file tree, processes, time, even `IO_BUF`) is in guest RAM, but for the
host sockets of a run with the network (`Net`, which the `Host` holds).
`Vm::run` turns the exits into calls on a `Host` (stdout, stderr, log, read,
net): the terminal for `wl run`, a buffer in tests, a journal wrapping
either. A `Host` can pause the VM at a read of stdin (`Exit::Paused`);
`run` resumes it with the read, and `Vm::fork` copies it. CPUID is the host's, minus RDRAND, RDSEED, the hypervisor bit,
and KVM's paravirtual leaves (on AMD, RDRAND still works; see the README's risks). As on Linux,
the kernel enables the extended state the CPU has (`CR4.OSXSAVE`; XCR0:
x87, SSE, AVX, AVX-512), so programs can use AVX and read XCR0 with
`xgetbv`, which numpy does at start-up.

## Memory map and boot

Guest physical memory (`crates/abi`): RAM (8 GiB, of which the host
allocates only what is touched, but KVM's bookkeeping for the memory slot
grows with its size: 0.16 ms a GiB, so a start takes 6.0 ms, not 4.9 ms
with 1 GiB, which cargo builds outgrow; the kernel's frame lists take
room for all of RAM, but the host backs only what they fill; in 2 MiB
host pages above `small_pages`, 24 MiB with 8 GiB: memory-heavy programs run 10-20% faster, for about 15 MiB more
host memory per VM) at 0, MMIO at 256 GiB and the image at 384 GiB, out of RAM's way
(the image is a read-only memory slot: the VMM gets the image file
mapped, so its pages load on first touch and VMs share them in the host's
page cache). The VMM (`arch.rs`) writes boot page tables at `PAGE_TABLES` that map the
kernel's 1 GiB at `KERNEL_VIRT` (the top 2 GiB of the address space)
and the first 512 GiB of physical memory (RAM, MMIO, the image) at
`DIRECT_MAP`, in 1 GiB pages, and starts the vCPU in 64-bit mode at the kernel's entry.
The lower half of every address space belongs to the program.

The kernel (`arch/mod.rs`) installs its GDT, TSS, and IDT, enables `syscall`,
sets up the heap, physical frames, the file tree, pid 1, and runs the
command from the boot block. `CR4.TSD` makes `rdtsc` and `rdtscp` fault
in user mode; the kernel emulates them from virtual time.
