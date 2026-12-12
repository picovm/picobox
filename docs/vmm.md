# The VMM: the boundary

`kernook-vmm` turns KVM into the smallest machine our kernel needs: one
vCPU, guest RAM, the image mapped read-only after it, and one hypercall
through which the guest asks the host for anything. It is the security
boundary: whatever the guest does, it reaches the host only through that
hypercall. Only `kernook-host` uses it, re-exporting what `nook`, the tests,
and the benchmarks need (`Vm`, `Host`, `Call`, `parse`, `Exit`, `Ran`, `Then`, `Mmap`, `Image`, `State`), so the
boundary's interface is the one `host` sees. Responding to the guest's calls
live, stdin and the network, is the host's (`kernook-host/src/respond.rs`),
counted with the VMM. Its code:

| File | Its job |
|---|---|
| `kernook-vmm/src/lib.rs` | in this order: the Policy section (`Call`, `parse`, `request_len`, RELEASE's range check `runs`, and `outside`, where a sockaddr goes on the host: the host's own addresses only at the gateway), which validates the guest's bytes and never acts, the section a security review reads; the `Host` and `Vm`'s run loop, which hands the guest's calls to it (output to its `output`, the rest to its `respond`), with `hypercall` and `release`; the lifecycle (`save`, `snapshot`, the `State` a branch or snapshot copies, `State::resume`); memory (guest RAM and the image, `Mmap` and `Image`, and the KVM VM's slots, `kvm_vm`); last, the host's debug hooks, which return on a probe or a signal for the host to look (`signal_mask`, `probe`, `regs`) |
| `kernook-vmm/src/arch.rs` | the vCPU: boot page tables, 64-bit mode, CPUID, and its state for a branch |
| `kernook-host/src/respond.rs` | `Live`, a live host: a `Source`'s output and stdin (`output`, `stdin`, `stdin_fd`, `now`), the VM's sockets, and the give-back policy, responding to a RECV of stdin itself and the rest by `Net` (a WAIT cut short by the policy); and `Net`: the guest's dialed channels as host sockets, each call on one passed to its socket, and WAIT's poll of them, of their edges, and of stdin's fd, polled again for the time left after a signal (a branch's copy starts with none) |
| `kernook-abi` | what both sides share, in four sections, in this order: the calls (the port and buffer, then each call's constants under its own comment: the call numbers, DIAL's modes, HANGUP's hows, EXIT's flags, WAIT's and RECV's, and the fixed channels), the request and response heads (`Request`, `Response`, `read_head`, `write_head`), the memory layout (with the boot page tables' entries), and the boot block with the state the kernel starts in (the CPU state both set up: segment selectors, XCR0, the MSRs the kernel sets; the release programs see) |

## The boundary

The VMM (`kernook-vmm`) is the security boundary; the guest kernel
(`kernook-kernel`) is not. The kernel trusts the program: syscall pointers
are used unchecked, a bad one's fault absorbed for EFAULT (`kernel.md`), and the program could take over the kernel. That is safe
for the host, but a program that took over the kernel could break
determinism, e.g. by reading the real time stamp counter.

Before the guest starts, the host gives `Vm::new` the kernel binary
(`nook` embeds it, `host::KERNEL`; the VMM doesn't build or choose it),
the boot block as abi encodes it, which the VMM copies in without
reading but for RAM's size (the host's `Run`, the command, its
environment and directory, the wall clock at boot, the random seed, and
RAM's size, and whether the kernel sends its log, written by `Run::boot_block`:
abi's `Boot` head, where the image's metadata is among it, then argv,
envp, and cwd as NUL-ended strings, by abi's `boot_block`; the kernel
reads it back with abi's `read_boot`), and the image's files: its
layers, then its metadata, as `Image` (each file's fd and length, and
the metadata's inode count, which the host reads: the host's `Layer`
holds each open and mapped), which the VMM maps without reading. The
host checks RAM's size (64 MiB at least, `MEMORY_MAX` with the image)
and the boot block's length (`host::boot`); the VMM takes them as given. The
image is the only host data the guest reads, by design: no host mounts or
shared directories. A program's files are the image plus what it writes,
in the VM's own RAM (the image's files mapped private and read-only after it, each from a 2 MiB boundary), so nothing on the host changes under it and
a branch of the VM copies its files.
At run time the guest writes output, kernel messages, and its exit, reads
stdin (with `nook run -i`, and in a live environment, where stdin carries
the commands; the host responds with the end at once for a run with none), uses the network, and gives freed memory back.

That is the VMM's whole interface: one hypercall, an `out` to the I/O
port `HYPERCALL_PORT` (`kernook-abi`). The guest puts a request in
`HYPERCALL_BUF_ADDR` (64 KiB of guest RAM) and writes its length to the port:
one VM exit, and when the write completes, any response is in
`HYPERCALL_BUF_ADDR`. A port, not an MMIO address: KVM hands a port write to
the VMM from the exit's own information, where an MMIO write is a fault
whose instruction it decodes and emulates first, so a call costs about a
fifth less (the measurements). Not
`vmcall` either: KVM handles that in the host kernel, and a port write
reaches the userspace VMM with no decoding at all.

## The calls: byte channels

The guest and the host exchange bytes on numbered channels, by seven
calls, each synchronous: the guest stops while the host acts, and a VM
stops (for a branch, a snapshot, or a replay's end) only after a
response, so a stopped one has no call in flight; every call is one
request and
one response, each a fixed head and bytes (`Request`: the op, a channel, an
argument, flags, the last two each op's own; `Response`: the call it
responds to, the request's op and channel, which it keeps in place (they are
the request's first eight bytes, and abi's `write_response` writes only the
rest), so a
journal of responses reads without a replay; a result, a count or -errno;
and the host's time, on responses that bring something from outside: a WAIT's, a RECV's
that isn't -errno; 0 on the rest). Only WAIT waits, for time to pass or
a channel (STDIN too). There are no messages and no queues: a channel's bytes wait in
the host socket's own buffers, which also do the flow control, until a
call takes them. Channels 0 to 3 exist from boot: `STDIN`, `STDOUT`,
`STDERR` (`nook run` keeps them apart, as `docker run` does), and `LOG`,
the kernel's log, sent only if the boot block's `log` (a bool) asks (`nook run
--log` shows it on stderr, so a program's output is its own, as under
docker). The VMM can also stop the guest where it is about to run an address
(`Vm::probe`: the CPU's four breakpoint registers, set through KVM's guest
debugging; `run` returns `Ran::Probe` and goes on from there with the
instruction run once, so a probe's exit adds no guest instruction). With a
probe armed KVM sends every debug exception to the VMM, a program's own trap
flag's too, which it injects back into the guest. `host/src/profile.rs`'s
syscall trace is two or three of them (`debugging.md`). The guest numbers the connections it dials, the lowest number
from 4 (`FIRST_DIALED`) it isn't using, so a DIAL's response carries no
number, and a replay, which dials nothing, numbers them the same.

### Every operation

Each operation the guest can ask, one row each, is below: the one
reference for the boundary (`kernook-abi` has the numbers and heads both
sides compile against; `parse` decides which row a request is, and any
request no row has, or with a field outside what its row allows, ends
the VM with an error). A `-` is a field the operation doesn't read (the
kernel sends 0). A response is a `Response` head, then the data given;
its time is the host's only on a response that brings something from
outside (a WAIT's, a RECV's that isn't -errno), 0 on the rest. A call on
a channel the host doesn't know (a branch's copy's, one a replay dialed)
is -ECONNRESET, but a HANGUP_CLOSE's 0. errnos are Linux's, and so are
sockaddrs (sockaddr_in and sockaddr_in6, passed between the guest and
the host's calls as they are). The VMM responds to output and RELEASE
itself, and EXIT has no response; a `Host` responds to the rest.

| op | Mode | channel | arg | flags | data | Response |
|---|---|---|---|---|---|---|
| DIAL (1) | stream | a free one, from `FIRST_DIALED`, the guest's choice | - | `DIAL_STREAM` (and any value no other DIAL row has) | the peer, a sockaddr_in or sockaddr_in6 | 0, the connect going on in the background (a DIAL again asks how it goes), or -errno, no channel then |
| DIAL | datagram | a free one | - | `DIAL_DATAGRAM` | the family alone, a u16 | 0 (a UDP socket, each send naming where to), or -errno |
| DIAL | ping | a free one | - | `DIAL_PING` | the family alone, a u16 | 0 (the family's ICMP datagram socket, Linux's ping socket), or -errno |
| DIAL | again | a stream dialed | - | `DIAL_AGAIN` | the peer again | as Linux's repeated connect answers it: -EALREADY going on, 0 or -EISCONN done, or its error |
| DIAL | listen | a free one | - | `DIAL_LISTEN` | a sockaddr_in at 127.0.0.1 | 0, the host listening at its port on the environment's `--addr`; -EACCES with no `--addr`, -EMFILE past `MAX_LISTENERS`, or bind's error (-EADDRINUSE: taken) |
| SEND (2) | output | `STDOUT`, `STDERR`, or `LOG` | - | - | the bytes | their count, all taken (`Host::output`) |
| SEND | dialed | a dialed one | the destination sockaddr's length (a datagram channel's; 0 for none), within the data | - | that sockaddr, then the bytes | how many the socket took, or -errno (-EAGAIN: none fit) |
| RECV (3) | stdin | `STDIN` | the most to take, at most `MAX_RECV` | - | - | how many came (0: the end), then the bytes, with the time of `Source::now`; or -EAGAIN, none yet (a live environment's, for a WAIT on STDIN; `nook run -i` reads blocking); the host may stop the VM after it |
| RECV | dialed | a stream or datagram one | the most to take, at most `MAX_RECV` | Linux's MSG_PEEK or 0 | - | how many came (0: the end), then the bytes, on a datagram channel after the sender in `SOCKADDR_IN6_SIZE` bytes; or -errno (-EAGAIN: none yet); never waits |
| RECV | accept | a listening one | a free channel for the connection, at most `MAX_RECV` | - | - | that channel, then the peer in `SOCKADDR_IN6_SIZE` bytes; or -errno (-EAGAIN: none yet) |
| WAIT (4) | - | - | the frames freed since the last give-back, less those taken again since | - | a timeout (u64 ns, `FOREVER` for none), then a (channel, events) pair of u32s for each channel awaited (dialed ones, STDIN), each once, one at least; events: POLL* and `EDGE` | the ns that passed, then a u32 of events for each pair, in its order (0: none yet); a channel with an error or hung up, or unknown, has all it awaits at once with POLLERR and POLLHUP, and an unknown one `EDGE` and POLLNVAL too; none ready by the timeout, which the host may cut short (`Live::give_back`): the host wants memory back (RELEASE) |
| HANGUP (5) | shutdown | a dialed one | - | Linux's SHUT_RD, SHUT_WR, or SHUT_RDWR | - | shutdown's 0 or -errno |
| HANGUP | close | any | - | `HANGUP_CLOSE` | - | 0; the channel is gone |
| RELEASE (6) | - | - | - | - | the addresses (u64s) of free whole 2 MiB pages (`HUGE_PAGE_SIZE`) | the data's length, all taken; the pages read as their old data or zero after, and those not whole pages of RAM are skipped |
| EXIT (7) | code | - | - | the program's exit code (its low byte) | - | none: the VM is done |
| EXIT | panic | - | - | `EXIT_PANIC`, the kernel having logged why | - | none: the VM is done, and `nook` exits 255 |

Why these calls: the
network is at the socket level (`design.md`), so DIAL, SEND, RECV, WAIT,
and HANGUP are a host socket's connect, send, receive, poll, and
shutdown or close, the kernel's sockets each one call from the host's;
output is a SEND on a channel from boot, so a program's stdout and a
connection's bytes cross the same way; RELEASE gives memory back, the
one thing the host takes that isn't bytes; and EXIT ends the VM
(`EXIT_PANIC` makes `nook` exit 255, after the registers and the rip's
function: `debugging.md`). A connection's RECV never waits,
so the VM waits only in WAIT, and in a RECV of stdin from a host that
reads it blocking (`nook run -i`). WAIT's `EDGE` is
EPOLLET's edges, from an epoll per host socket (`network.md`). When the
guest gives memory back is the host's call (`Live::give_back`,
`memory.md`): a WAIT carries the frames freed since the last give-back,
and the host may cut it short, for the kernel, finding nothing ready
before its timeout, to RELEASE.

The responses of all but output, RELEASE,
and EXIT come from outside the VM: those are the inputs a journal
records, one record each, whatever the call. A RECV of stdin is made
when a read of stdin finds nothing the kernel read ahead; with nothing
yet (-EAGAIN) the reader waits on STDIN as on a socket, and a WAIT
listing STDIN polls `Source::stdin_fd` (a live environment's listening
socket), so between commands the guest runs on. `nook run -i`'s
terminal is read blocking still (`Source::stdin_fd` none): its whole VM
waits at the RECV, as before. A live environment stops after a RECV of
stdin it responds to with -EAGAIN; poll says stdin is always readable (a known gap).
Memory goes back by RELEASE, a call of its own (a list of free 2 MiB
pages' addresses), not with an input. A listen is a DIAL
(`DIAL_LISTEN`: the host listens at the environment's `--addr`, or
answers `EACCES` without one; at most 64 a VM, `MAX_LISTENERS`, a
listen past them `EMFILE`) and an accept a RECV
on it, whose response is the new channel and the peer, an input as any
RECV's (`network.md`); a connection from the guest to its own listener
stays in the guest.

Any other exit (another port, MMIO, a read) ends the VM with an error.
The kernel is ours, built with the VMM, but a program may have taken it
over (above), so `hypercall` takes nothing on trust. It decodes
the port write once (`request_len`): one of other than 4 bytes, or a
length short of a head or past the buffer, ends the VM with an error.
Then it parses the request once, before any `Host` sees it, so that
none, a replay's, can skip it (`parse`, into a `Call`: a plain enum, a
variant per thing the VMM does, each field in range, which is all a
`Host` is handed: a live host hands `Net` the `Call`, whose functions
take its fields and read the bytes no more): an
op it knows, a SEND's sockaddr within its data, a RECV's most within the
response, a WAIT's timeout and whole pairs (one at least), a DIAL's family an internet one, and a listen's
address 127.0.0.1 (the host binds the port at the environment's
`--addr` in its place, so a guest names no other). Any other
request ends the VM, with an error saying what it was.
So a guest's request ends its VM, with an error, and never panics the
VMM; the fuzzer holds it to that (below). A RELEASE's pages not whole
2 MiB pages of RAM are skipped. Every number the guest gives that addresses
host memory is checked without overflow first: by `request_len`, by
`parse`, or by slicing, or, where `release` makes a raw pointer,
each page against RAM's end before runs of them are made (a run's
end, summed, could wrap past 2^64 to 0 and pass the bound). The sites:

| Site | The guest's number | Checked by |
|---|---|---|
| `hypercall` | the port's length, the request's | `request_len`: 4 bytes, a head to HYPERCALL_BUF's 64 KiB |
| `Host::respond`, a RECV of stdin | `arg`, the most to read | `parse`: at most MAX_RECV |
| `net.rs`'s `send` | `arg`, a datagram's sockaddr's length | `parse`: within the request's data |
| `net.rs`'s `recv` | `arg`, the most to take | `parse`: at most MAX_RECV, the response's room past a datagram's sender's |
| `release` (RELEASE) | each 2 MiB page's address | aligned, and a whole page below RAM's end, each before runs are made |
| the host's `kernel_word` (the profiler's `walk`, the trace) | an address in the kernel's half | within `Vm::guest_memory`, or None |

`kernook-vmm/fuzz` holds two cargo-fuzz targets (libFuzzer, under
AddressSanitizer, outside the workspace, on the tree's pinned nightly:
`cargo fuzz run parse` or `cargo fuzz run calls` in kernook-vmm). `parse`
is the Policy section alone, no host and no sockets: any bytes, the
first eight RAM's size and the rest a request of a length `request_len`
lets through, `parse` into a `Call` whose slices all lie within the
request, or an error, and a RELEASE's `runs` whole 2 MiB pages within
RAM: what `calls` can't see (a slice past the request would read the
buffer's other bytes unnoticed, and `release`'s MADV_FREE is lazy),
with no host's cost a request.
`calls` makes bytes all a guest hands the
VMM and a live host but the exit's kind, with no KVM (`kernook-host/tests/fuzz`,
and the host's `src/respond.rs` included by path, since the fuzz cannot
depend on the host crate, whose build.rs refuses the sanitizer's
RUSTFLAGS): a
memory of 2 MiB of RAM, a page no one may touch past it, and steps,
each a hypercall (the port write's bytes, then bytes written at
HYPERCALL_BUF, then `hypercall`, a stop gone on from as
`Vm::run` does; a step that once walked made-up registers is skipped: the
walk is the host's now, through `kernel_word`). Every sockaddr points
at its own loopback peers, through the gateway, so nothing dials out (a network namespace
needs privileges here), and a WAIT waits a millisecond at most. Each
response is checked, and the VM's sockets are all closed after. What `calls`
found is kept in `kernook-host/tests/found` (the inputs that panicked the
VMM before the check that is now `parse`, and a corpus covering what the target reaches),
which the host's `calls.rs`'s `found_by_fuzzing` replays on stable in the unit
tier; `lib.rs`'s unit tests release every short run of 2 MiB pages around
RAM's ends, and no part of a page. A request only a taken-over kernel sends harms only its
own guest: a DIAL with DIAL_AGAIN on a datagram channel `connect`s the host's
UDP socket, which then takes datagrams from that peer alone (the kernel
connects a datagram socket in the guest and never sends it). What its
programs choose is checked as Linux would: a connect's or bind's
sockaddr not an internet one fails with `EAFNOSUPPORT` in the kernel, as
`network.md` says, so a DIAL of one is a taken-over kernel's, and ends
the VM (the VMM reads a DIAL's family, and makes only internet sockets:
TCP, UDP, or, for DIAL_PING, the family's ICMP datagram socket, never a
raw one).
Each sockaddr a socket goes to, a DIAL's, a DIAL again's, and a
datagram SEND's, which comes with each send, passes `outside` first
(the Policy section, called by the live host's `connect` and `send`):
the gateway, 172.17.0.1 (IPv4 or v4-mapped), becomes the host's
127.0.0.1, and the host's other own addresses (loopback, any address,
link-local, the rest of 172.17/16) are `EPERM` at once (`network.md`),
whatever the kernel asks; the rest the VMM passes to the host's calls as
they are. A sendto's is the program's own, which the host's Linux checks
as it would the program's (a Unix socket's path is `EAFNOSUPPORT` on an
IPv4 socket, `EINVAL` on an IPv6 one).

The VMM's state is one struct, `Vm` (`kernook-vmm/src/lib.rs`): the vCPU,
the KVM VM, and guest memory (RAM and the image) with RAM's size; a
hypercall is a function of the memory alone (`hypercall`), so the fuzzer
drives one with no vCPU (the guest's dialed channels are a live host's,
below). Everything else (the file tree, processes, time, even
`HYPERCALL_BUF_ADDR`) is
in guest RAM. `Vm::run` hands a hypercall's exit to `hypercall`,
which turns it into calls on a `Host`: SEND on
`STDOUT`, `STDERR`, or `LOG` goes to its `output`, with the channel
(the terminal for `nook run`, a live environment's server, a buffer in
tests, a journal wrapping any of them), and the VMM responds to it; every
other call but RELEASE and EXIT goes to `Host::respond` as its `Call`
(parsed again from a copy of the request, which the response overwrites),
with the hypercall buffer the response goes in, the request's op and
channel still at its head (a replay reads them there). A live host
(`Live`, the host crate's) responds to it: a RECV of stdin by its
`Source::stdin` (at once, a response of -EAGAIN for `WouldBlock` from a source with
a `stdin_fd`), with the time from `Source::now` (the host's clock unless
the source says otherwise: tests say none); the rest from its `Net`,
the VM's sockets, with the host's clock. A journal wrapping a live host
records each response, and a replay gives the recorded one in its place,
with no sockets; so only the journals know of journals, and only a live
host holds sockets (a branch's copy drops the original's: `env.rs`'s
`disown`). A `Host` can
stop the VM after any response it gives (`Then::Stop`, and `run` returns
`Ran::Paused`, not an `Exit`; a `stdin` read's `None`, a response of
-EAGAIN, as nothing yet); the next `run` goes on from there, the guest
finding that response as any, so a stopped VM is its memory and vCPU and
nothing else. A branch or snapshot copies a stopped VM:
`Vm::save` reads the vCPU's state where its KVM VM was made (KVM keeps a
VM to the process that made it), and in a forked process `Vm::snapshot`
lets that KVM VM go, leaving a `State` (guest RAM, the image, the
state; not the channels, whose connections
stay the original's: the copy finds them reset),
which `State::resume` makes a VM again in the process that calls it:
a branch's child at once, a snapshot's for each copy. Its parts are
public, and the state is plain bytes (`State` is `repr(C)`), so the host
writes one out as a checkpoint and builds one again over fresh memory
(`Mmap::memory`) to resume (`running.md`).

CPUID is not the host's but a fixed table, `PINNED` in `arch.rs`, the
same on every host: glibc picks its string functions and copy
thresholds by CPUID, and OpenSSL, numpy, and OpenBLAS their kernels, so
on another CPU a run could take other paths, and its journal diverge.
The table is a Haswell's (GenuineIntel, family 6, model 0x3f) with its
user features: x86-64-v3 (AVX2, FMA, BMI1/2, MOVBE, F16C, LZCNT), AES,
PCLMULQDQ, ERMS, and XSAVEOPT; its caches are Haswell's, unshared,
listed in leaf 4 and, but for L3, by descriptor in leaf 2 too (glibc's
twelve cache queries then walk leaf 4 only for L3 and L4: 41 CPUID exits
a glibc exec, not 57, the measurements); 48
virtual and 39 physical address bits (the fewest such a CPU has, and
enough for `MEMORY_MAX`, 512 GiB, the most RAM and the image take together). Hosts are assumed at least that recent, Intel's Core since Haswell
or AMD's since Zen 3, which have all of it; nothing checks: on an older
host a program would fault on an instruction the guest was told exists.
Left out: AVX-512, ADX, and the like, which current hosts vary in having
(Haswell lacks them); RDRAND and RDSEED (KVM then makes them invalid
instructions, SIGILL, but AMD's KVM can't trap RDRAND, so there it still works),
which are inputs a journal couldn't record; the hypervisor bit and KVM's
paravirtual leaves (kvmclock reads host time); a brand string, which
nothing has needed; and the TSC's frequency (leaves 0x15 and 0x16, zero:
not enumerated, so programs calibrate). Past the highest leaf KVM
answers as Intel's CPUs do, with the highest's bytes, so leaf 0 names
0x16, a leaf the table hasn't, and every leaf past the table's is zero.
A Haswell's own highest is 0xd; leaf 0 says 0x16 on purpose, and set
back to 0xd it would give leaf 0xd's bytes again for 0xe on, the TSC's
leaves among them (`tests/syscalls`' `cpuid_is_pinned` fails then);
leaves 0xe to 0x16 read zeros. Hiding a feature doesn't disable it, but for
AVX-512, whose registers XCR0 leaves off: a program that uses ADX or SHA
without asking CPUID still runs where the host has them, and faults
where it doesn't. The table is fixed per build, as the kernel
is, so a journal doesn't carry it. The kernel enables the extended state
the table has (`CR4.OSXSAVE`; kernook-abi's `XCR0`: x87, SSE, AVX,
an 832-byte xsave area per thread), so programs can use AVX and read
XCR0 with `xgetbv`, which numpy does at start-up. `tests/syscalls/syscalls.rs`
checks every leaf a program sees (all glibc chooses by) and those past
the highest, and
`tests/features/fork.rs` that a fork's copy (a new vCPU) sees them too.

On an AMD host the Intel vendor string has a cost, not a difference: KVM
then intercepts the guest's invalid-opcode faults (#UD), to emulate what
Intel's CPUs have and AMD's lack in 64-bit mode (SYSENTER and SYSEXIT),
so each #UD a program takes is a VM exit and an emulation attempt before
the guest gets it, as it would have: slower, and the same every run.

## Profiling

The sampling profiler (`nook run --profile`; the measurements, "How it's
measured", says how to use it) is the host's (`kernook-host/src/profile.rs`),
the VMM's part two calls: `Vm::signal_mask` lets a signal reach KVM_RUN,
which then returns `EINTR` and `run` with `Ran::Signal`, and `regs` and
`guest_memory` let the host look (its `kernel_word`). What sends the signal is a perf
counter of the thread's guest instructions that overflows every N of
them. SIGPROF is blocked in the thread but inside
KVM_RUN (`KVM_SET_SIGNAL_MASK`, an empty mask there: nook blocks no
other signal), so it never interrupts a syscall of the host's own (a
poll, a read of stdin) and is never delivered: KVM blocks it again as
KVM_RUN returns, and `Profile::sample` takes it with a zero-timeout
`sigtimedwait`, records where the guest was (`walk`), and the run goes
on. One that comes while the host responds to a call waits for the next
KVM_RUN, which returns at once: the host's time is sampled at the
guest's call. A sample reads the guest's registers (KVM_GET_REGS):
the rip, and in the kernel (a rip in its half) the word at the top of
its stack and up to 16 return addresses up its frame-pointer chain, read
from guest memory where `KERNEL_VIRT` maps physical 0, each frame within
the kernel's image and its one stack (below `BOOT_ADDR`), the chain going up
the stack, and stopping at the first address outside. The word at the
stack's top is the return address only when the rip is in a function
without a frame (compiler_builtins' memcpy, built without frame
pointers); profiling decides. A sample of a program is its rip
alone.

The guest can't see a sample: the exit and the register read change
nothing in it, and no host time reaches it, so a profiled run's output,
trace, and guest instruction and branch counts are an unprofiled run's
(`kernook-host/tests/cli.rs`' `profile_leaves_the_run_unchanged`). A
sample costs a return to the VMM, about a call's cost (the measurements).

## Memory map and boot

Guest physical memory (`kernook-abi`) is RAM at 0, then the image, right
after it: one host mapping (`Mmap::memory`), anonymous and
`MAP_NORESERVE`, with the image's layers' files and its metadata mapped
private and read-only over the range past RAM, each from a 2 MiB
boundary (the gaps between, under 2 MiB each, never backed) and with
`MADV_HUGEPAGE`: the host's page cache holds a file in pieces of up to
2 MiB; the host maps such a piece with one 2 MiB entry, and KVM then
maps it 2 MiB at a time, only where the file's offset and the guest's
and host's addresses agree modulo 2 MiB (`-m` rounds RAM up to whole
2 MiB for it; `memory.md`'s "The image's frames" has what it saves and
costs). A host with `kvm.nx_huge_pages=Y` (this one's: the iTLB
multihit mitigation, on Cascade Lake) has KVM split a 2 MiB mapping the
guest executes from back to 4 KiB pages, so programs' code in the image
stays at 4 KiB; data read from it doesn't. The
host allocates only what is touched: the image's pages load on first
touch, and VMs share them in the host's page cache, as the guest never
writes them (it copies a file into RAM first: `files.md`'s I1); a write
there, a kernel bug, ends the run (the image's KVM slot is read-only,
`KVM_MEM_READONLY`, so the write is an `MmioWrite` exit at its address)
where the host would have made a private copy unseen. RAM is 2 GiB (`-m`), and
files' copies and new pages are RAM's, so `-m` bounds programs
and files together, as Docker's memory cgroup counts tmpfs and the page
cache. The kernel's frame lists take room for RAM and the image, and its
inode table for the metadata's inodes (the VMM reads their count from the
metadata's header), but the host backs only what they fill. Most of RAM is in 2 MiB host pages
(`memory.md` says where, and why). RAM and the image are two KVM memory
slots, the image's read-only, registered at boot and again by
`State::resume`; the second costs each about 30 us (under strace, 23
to 65, ten starts at load ~7: a slot's registration waits out an SRCU
grace period, below).

A slot's cost grows with its size on Ubuntu 24.04's stock 6.8, built
with KVMGT (Intel GPU virtualization), which keeps two bytes for each
page of every slot, so a start pays for the slots' size (more history
in an earlier measurement). On Linux 7.0 a slot takes about 45 µs whatever its size, most of it
an SRCU grace period KVM waits out, asleep, with the callback on CPU 0
(the measurements, on a branch's slot).

The VMM (`arch.rs`) writes boot page tables at `BOOT_PAGE_TABLES` that map
the kernel's 1 GiB at `KERNEL_VIRT` (the top 2 GiB of the address space)
and the first 512 GiB of physical memory (RAM and the image) at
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
tree, pid 1, and /proc's two inode numbers, and runs the command from the boot block. `CR4.TSD` makes `rdtsc`
and `rdtscp` fault in user mode; the kernel emulates them from virtual
time.
