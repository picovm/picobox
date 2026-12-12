# The VMM: the boundary

`crates/vmm` turns KVM into the smallest machine our kernel needs: one
vCPU, guest RAM, a disk that starts as the image, and one register through
which the guest asks the host for anything. It is the security boundary:
whatever the guest does, it reaches the host only through that
register. Only `crates/host` uses it, re-exporting what `nook`, the tests,
and the benchmarks need (`Vm`, `Host`, `Run`, `Exit`, `Mmap`), so the
boundary's interface is the one `host` sees. About 600 lines of code:

| File | Its job |
|---|---|
| `crates/vmm/src/lib.rs` | `Vm`: guest RAM, the disk, the boot block, the run loop that answers the guest's calls, and the `Snapshot` a branch or snapshot copies |
| `crates/vmm/src/arch.rs` | the vCPU: boot page tables, 64-bit mode, CPUID, and its state for a branch |
| `crates/vmm/src/net.rs` | `Net`: the guest's sockets as host sockets (reset in a branch's copy) |
| `crates/abi` | what both sides share: the memory map, the boot block, the calls' byte layout, the MSRs the kernel sets, the boot page tables' entries, and how an internet address reads (`socket_addr`, for the kernel's loopback, the VMM's sockets, and traces) |

## The boundary

The VMM (`crates/vmm`) is the security boundary; the guest kernel
(`crates/kernel`) is not. The kernel trusts the program: syscall pointers
are checked only against its mappings (`kernel.md`), and the program could take over the kernel. That is safe
for the host, but a program that took over the kernel could break
determinism, e.g. by reading the real time stamp counter.

Before the guest starts, the host gives `Vm::new` the kernel binary
(`nook` embeds it, `host::KERNEL`; the VMM doesn't build or choose it),
the boot block (where the image's index is, the wall
clock at boot, flags, argv, envp, and cwd), and the image's files: its
layers, then its index, which the VMM maps without reading. The
image is the only host data the guest reads, by design: no host mounts or
shared directories. A program's files are the image plus what it writes,
on the VM's own disk (the image's files mapped private, one after another), so nothing on the host changes under it and
a branch of the VM copies its files.
At run time the guest writes output, kernel messages, and its exit, reads
stdin (with `nook run -i`, and in a live environment, where stdin carries
the commands), uses the network, and gives freed memory back.

That is the VMM's whole interface: one register, the I/O port `CALL`
(`crates/abi`). The guest puts a request in `IO_BUF` (64 KiB of guest
RAM) and writes its length to `CALL` (`out`): one VM exit, and when the
write completes, the answer is in `IO_BUF`. A port, not an MMIO address:
KVM hands a port write to the VMM from the exit's own information, where
an MMIO write is a fault whose instruction it decodes and emulates first,
so a call costs about 2.3 µs (a fifth) less on a Haswell host
(the measurements). Every call is synchronous, so
what comes from outside arrives only when the guest asked for it, at a
point a replay repeats. A request is an op, a handle, and the op's data;
an answer is a result (or -errno), the host's time (only input carries
it), and the op's data (the bytes of each are in `crates/abi`'s module
doc, their one home):

| Op | Meaning |
|---|---|
| `WRITE` | bytes to a stream: `STDOUT` (fd 1), `STDERR` (fd 2: `nook run` keeps them apart, as `docker run` does), or `LOG`, the kernel's log, sent only if the boot block's `log` asks (`nook run --log` shows it on stderr, so a program's output is its own, as under docker) |
| `READ` | read stdin, at most the size given: the count (0 at the end), the host's time when it came (or 0), and the bytes |
| `NET_*` | a network request (socket, connect, send, receive, shut down, close, wait), answered with the host's time (`network.md`) |
| `RELEASE` | free frames the host may take back: their addresses (see `memory.md`) |
| `EXIT` | the VM is done: the handle is the program's exit code, or `EXIT_PANIC` if the kernel panicked (after logging why; `nook` then exits 255) |

Any other exit (another port, MMIO, a read) ends the VM with an
error. The kernel is ours, built with the VMM, so its requests aren't
checked: it sends no other op, and a malformed request would panic the
VMM (bounds checks keep it safe); what its programs choose (a socket's
family, an address) is, as `network.md` says.

The VMM's state is one struct, `Vm` (`crates/vmm/src/lib.rs`): the vCPU,
the KVM VM, guest RAM, the disk, and the guest's host sockets (`Net`).
Everything else (the file tree, processes, time, even `IO_BUF`) is in
guest RAM. `Vm::run` turns the exits into calls on a `Host` (stdout,
stderr, log, read, now, net): the terminal for `nook run`, a live
environment's server, a buffer in tests, a journal wrapping any of them.
It answers `WRITE`, `READ`, `RELEASE`, and `EXIT` through the `Host`'s
methods, a read's time from `Host::now` (the host's clock unless the
`Host` says otherwise: tests say none); a `NET_*` request goes whole to
`Host::net` with the VM's `Net`, which serves it unless the `Host`
answers it itself: a journal wrapping the `Host` records the answer, and
a replay gives the recorded one, the `Net` never serving it (it only
numbers the sockets a replay made, gone, `Net::answered`, so that a
branch of a recording finds them reset). So only the
journals know of journals, and no `Host` holds sockets. A
`Host` can pause the VM at a read of stdin (`Exit::Paused`); `run`
resumes it with the read. A branch or snapshot copies a paused VM:
`Vm::save` reads the vCPU's state where its KVM VM was made (KVM keeps a
VM to the process that made it), and in a forked process `Vm::snapshot`
lets that KVM VM go, leaving a `Snapshot` (guest RAM, the disk, the
state, and the sockets, reset: their connections stay the original's), which `Snapshot::resume` makes a VM again in the process that
calls it: a branch's child at once, a snapshot's for each copy.

CPUID is not the host's but a fixed table, `PINNED` in `arch.rs`, the
same on every host: glibc picks its string functions and copy
thresholds by CPUID, and OpenSSL, numpy, and OpenBLAS their kernels, so
on another CPU a run could take other paths, and its journal diverge.
The table is a Haswell's (GenuineIntel, family 6, model 0x3f) with its
user features: x86-64-v3 (AVX2, FMA, BMI1/2, MOVBE, F16C, LZCNT), AES,
PCLMULQDQ, ERMS, and XSAVEOPT; its caches are Haswell's, unshared; 48
virtual and 39 physical address bits (the fewest such a CPU has, and
enough for the disk's end at 512 GiB). Hosts are assumed at least that recent, Intel's Core since Haswell
or AMD's since Zen 3, which have all of it; nothing checks: on an older
host a program would fault on an instruction the guest was told exists.
Left out: AVX-512, ADX, and the like, which current hosts vary in having
(Haswell lacks them); RDRAND and RDSEED (KVM then makes them invalid
instructions, but AMD's KVM can't trap RDRAND, so there it still works),
which are inputs a journal couldn't record; the hypervisor bit and KVM's
paravirtual leaves (kvmclock reads host time); a brand string, which
nothing has needed. Hiding a feature doesn't disable it, but for
AVX-512, whose registers XCR0 leaves off: a program that uses ADX or SHA
without asking CPUID still runs where the host has them, and faults
where it doesn't. The table is fixed per build, as the kernel
is, so a journal doesn't carry it. The kernel enables the extended state
the table has (`CR4.OSXSAVE`; kernook-abi's `XCR0`: x87, SSE, AVX,
an 832-byte xsave area per thread), so programs can use AVX and read
XCR0 with `xgetbv`, which numpy does at start-up. `tests/syscalls/syscalls.rs`
checks every leaf a program sees (all glibc chooses by), and
`tests/features/fork.rs` that a fork's copy (a new vCPU) sees them too.

On an AMD host the Intel vendor string has a cost, not a difference: KVM
then intercepts the guest's invalid-opcode faults (#UD), to emulate what
Intel's CPUs have and AMD's lack in 64-bit mode (SYSENTER and SYSEXIT),
so each #UD a program takes is a VM exit and an emulation attempt before
the guest gets it, as it would have: slower, and the same every run.

## Memory map and boot

Guest physical memory (`crates/abi`) is RAM at 0 and
the disk at 384 GiB, out of RAM's way. RAM is 2 GiB, of which the host
allocates only what is touched. Files
aren't in RAM, so ruff's build, which outgrew 4 GiB, fits in 2 (not 1). The kernel's frame lists
take room for all of RAM, but the host backs only what they fill. Most
of RAM is in 2 MiB host pages (`memory.md` says where, and why). The
disk (`Mmap::disk`) is 128 GiB of host address space reserved for
nothing, the image's layers' files mapped private, one after another,
over its start: its pages load on
first touch, VMs share those they only read in the host's page cache,
and the host copies one a VM writes, for it alone; a branch copies the
disk as it does RAM; files' new pages are in 2 MiB host pages
(`memory.md`). RAM and the disk are a KVM memory slot each, mapped
whole at boot, which `Snapshot::resume` registers again.

The host needs a kernel where a memory slot's cost doesn't grow with its
size: Linux 7.0, where a slot takes about 45 µs whatever its size, and
KVM's bookkeeping for it is 4 bytes a 2 MiB page (0.25 MB a VM for the
disk). Not
Ubuntu 24.04's stock 6.8: built with KVMGT (Intel GPU virtualization),
it keeps two bytes for each page of every slot, used or not, so the
disk alone would cost 20 ms a start and 70 MB a VM.

The VMM (`arch.rs`) writes boot page tables at `PAGE_TABLES` that map
the kernel's 1 GiB at `KERNEL_VIRT` (the top 2 GiB of the address space)
and the first 512 GiB of physical memory (RAM and the disk) at
`DIRECT_MAP`, in 1 GiB pages, global (`CR4.PGE`), so the TLB keeps them
when the kernel switches between processes' page tables (what that saves:
the measurements), and
starts the vCPU in 64-bit mode at the kernel's entry. The kernel adds
its heap's pages to these tables, global too (`frame.rs`), before any
process's page tables copy their upper half. The lower half of every
address space belongs to the program.

The kernel's `kmain` (`main.rs`) has `arch.rs` install its GDT, TSS,
and IDT and enable `syscall` (the MSRs it sets are `KERNEL_MSRS`, which a
branch's vCPU state carries), then sets up the heap and frames, the file
tree, and pid 1, and runs the command from the boot block. `CR4.TSD` makes `rdtsc`
and `rdtscp` fault in user mode; the kernel emulates them from virtual
time.
