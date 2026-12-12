# The VMM: the boundary

`picobox-vmm` turns KVM into the smallest machine our kernel needs: one
vCPU, guest RAM, the image mapped read-only after it, and eight hypercalls,
each a write to one I/O port, through which the guest asks the host for anything. It is the security
boundary: whatever the guest does, it reaches the host only through that
hypercall, the first of the three interfaces (`design.md`): **the
hypercalls**, the kernel to the VMM; the VM API and the exec protocol
above them are `running.md`'s and `environments.md`'s. Only `picobox-host` uses it, its files naming what they take from it, and its root re-exporting what `pbox`,
the tests, and the benchmarks need (`Vm`, `Responder`, `Exit`, `Ran`, `Then`, `Snapshot`; live.rs's `Live`, `Net`, `Stdio`, `Input`), so the
boundary's interface is the one `picobox-host` sees. Responding to the guest's calls
live, stdin and the network, is the VMM's too (`picobox-vmm/src/live.rs`), what a
`Stdio` of the host's gives it aside. Its code:

| File | Its job |
|---|---|
| `picobox-vmm/src/lib.rs` | in this order: the Policy section (the port write's length, `request_len`; each response against its call, `check_response`; the pages the guest's counts of frames allocated say it gives back, `free_ranges`; the MSRs the guest may touch are abi's `GUEST_MSRS`, which the x86 section's `msr_filter` installs), which checks what needs the VM's facts and never acts: with abi's `decode`, what a security review reads; the `Responder` and `Vm`'s run loop, which hands the guest's calls to it (output to its `output`, the rest to its `respond`), with `hypercall`; the lifecycle (`save_cpu` and `restore_cpu`, a vCPU's state read out of KVM and set into a new vCPU; `into_snapshot` and `Snapshot::resume`, a VM letting go of KVM, its memory and that state kept, and a KVM VM made again); memory (the kernel's first GiB, guest RAM and the image, `Memory`, over an `Mmap`, with `give_back`, the free 2 MiB pages back to the host by the kernel's counts, `map_file`, a restore's checkpoint pages copy-on-write, kept in `mapped` for the next checkpoint, and `Image`, and the KVM VM's slots, `kvm_vm`); x86 and KVM (the CPUID, `PINNED`; the vCPU in 64-bit mode, `create_vcpu`, and its state for a branch; `msr_filter`); a debug exit is returned as it is (the host arms the probes, handles their exits, sets the signal mask, and reads the registers itself, in `picobox-host/src/profile.rs`, through `Vm::vcpu`) |
| `picobox-vmm/src/live.rs` | `Live`, a live responder: a `Stdio`'s output and stdin (`output`, `stdin`, `stdin_fd`, `now`), the VM's sockets, responding to a read of stdin itself and the rest by `Net`; and `Net`: the guest's dialed channels as host sockets, each call on one passed to its socket, and POLL's poll of them, of their edges, and of stdin's fd, polled again for the time left after a signal, and after giving back the guest's free memory once idle 10 s (`GIVE_BACK_AFTER_MS`; a branch's copy starts with no sockets) |
| `picobox-abi` | what both sides share, in four modules that lib.rs re-exports (every path `picobox_abi::X`): `hypercall.rs`, the calls (the port; the op numbers and `OP_NAMES`, made together from one list by `operations!`; POLL's constants, `MAX_SEND` and `MAX_RECV`, the fixed channels and `MAX_CHANNELS`; the call area, `CallArea`; `Channel` (one from boot or dialed: `is_dialed` says which), `DialKind`, `How`; and `Hypercall`, with `encode`, `decode`, and `brings_input`, the time rule, but for a POLL's own timeout, which picobox-vmm's live.rs tells by `timed_out`) and the request and response heads (`Request` and `Response`, each read and written a field at a time, little-endian, by `read` and `write`, with no unsafe; the live responder's constructor `Response::to`; a POLL pair, made by `pair` and read by `unpair`); `address.rs`, internet addresses as sockaddrs (`inet_addr`, `sockaddr`; a sockaddr's family, `FAMILY_LEN` and `is_family`) and the guest's own (`GUEST_IP` and its network's `GUEST_PREFIX`, `is_own_addr`); `memory.rs`, the memory layout (the table of the kernel's first GiB, its tables at fixed bases among it, the counts of frames taken at `HUGE_PAGES`, a `HugePage` each, whose list fields the host reads only for RAM's top page (`give_back_top`); RAM's base, `RAM_START`; the limits, `RAM_MAX`, `LAYERS_MAX`, `META_MAX`, `INODES_MAX`; the page tables' entry bits); and `boot.rs`, the boot block (with `read_head` and `write_head`, unsafe, for it and the kernel's own structs) and the state the kernel starts in (the CPU state both set up: segment selectors, XCR0, the syscall MSRs and `GUEST_MSRS`, all the guest may touch; the release programs see); Kani's proofs in `proofs.rs` |

## The boundary

The VMM (`picobox-vmm`) is the security boundary; the guest kernel
(`picobox-kernel`) is not. The kernel trusts the program: syscall pointers
are used unchecked, a bad one's fault absorbed for EFAULT (`kernel.md`), and the program could take over the kernel. That is safe
for the host, but a program that took over the kernel could break
determinism, e.g. by reading the real time stamp counter. The host and the
journal are trusted: the VMM checks a response's shape only so that a
corrupted journal fails loudly.

Before the guest starts, the host gives `Vm::new` the kernel binary
(`pbox` embeds it, `picobox_host::KERNEL`; the VMM doesn't build or choose it)
as a file, `Image::kernel` (written once per kernel into the data
directory, `picobox_host::kernel`), which the VMM maps copy-on-write over
`KERNEL_SLOT`'s start (`Memory::new`, a checkpoint's memory too): a
start copies none of it, the guest's writes (.data, .bss) copy a page
each, its code never does, and it stays in the read-write KVM slot with
the rest of the first GiB and RAM, shared by a branch's fork, its touched pages in a checkpoint
(the rest mapped from the file again when it is read),
the boot block as abi encodes it, which the VMM copies to `HYPERCALL_AREA`'s start without
reading it (RAM's size comes beside it, `Vm::new`'s `ram`) (the host's `Run`, the command, its
environment and directory, the wall clock at boot,
RAM's size, and whether the kernel writes its console, written by `Run::boot_block`:
abi's `Boot` head, then
CONTROL's first message, the entrypoint's EXEC (its flags, then the
command, its environment and directory, `picobox-init`), by abi's `boot_block`; init searches `PATH`, in the
guest; the kernel reads it back with abi's `read_boot` before its first call, which writes over it), and the image's files: its
layers and its metadata, as `Image` (each file's fd and length: the
host's `ImageFile` holds each open and mapped), which the VMM maps without reading. The
host checks RAM's size (64 MiB to 63 GiB), the image's within the
room guest memory has for it (its layers 128 GiB, its metadata 1 GiB: abi's
limits, `picobox_host::within_limits`; its inodes, 4 million at most,
counted as it was made, by picobox-image's `write_meta`)
and the boot block's length (`picobox_host::boot`: the whole call area, 512 KiB, at most); the VMM takes them as given. The
image is the only host data the guest reads, by design: no host mounts or
shared directories. A program's files are the image plus what it writes,
in the VM's own RAM (the image's files mapped private and read-only at fixed bases of their own, `META` and `LAYERS`; the kernel's first GiB before it), so nothing on the host changes under it and
a branch of the VM copies its files.
At run time the guest writes output, kernel messages, and its exit, reads
stdin (with `pbox run -i`, and in a live environment, where stdin carries
the commands; the host responds with the end at once for a run with none), and uses the network; the host takes freed memory back by the kernel's counts, with the guest stopped (`memory.md`).

That is the VMM's whole interface: eight hypercalls, each an `out` to the I/O
port `HYPERCALL_PORT` (`picobox-abi`). The call area, abi's `CallArea` at
`HYPERCALL_AREA`'s start in the kernel's first GiB, is a request area (a `Request`
head and `MAX_SEND`, 256 KiB, of data) and then a response area (256 KiB
less the request's head, a `Response` head and its data): 512 KiB, all of
`HYPERCALL_AREA`, so a larger call moves the layout. 256 KiB, not 64: one
stream 18.7 to 21.8 Gbit/s guest to host, 24.8 to 36.7 host to guest. The guest puts a request in the request area and
writes its length to the port: one VM exit, and when the write completes,
its response is in the response area, which only the VMM writes. A port, not an MMIO address: KVM hands a port write to
the VMM from the exit's own information, where an MMIO write is a fault
whose instruction it decodes and emulates first, so a call costs about a
sixth less (measured on a Xeon Silver 4314: 2.91 µs a call
against 3.46, 16%; a fifth on the Haswell it was first measured on). Not
`vmcall` either: KVM handles that in the host kernel, and a port write
reaches the userspace VMM with no decoding at all.

**unsafe.** Each unsafe block in `picobox-vmm`, `picobox-abi`,
`picobox-image`, and `picobox-host` has a `// SAFETY:` comment saying why it holds; each crate
root (and picobox-host's build.rs) denies `unsafe_op_in_unsafe_fn` and clippy's
`undocumented_unsafe_blocks`, so a new one without its comment fails the
lints. The calls' heads (`Request`, `Response`, a POLL's pairs) are read and
written a field at a time with no unsafe; `read_head` and
`write_head`, left for the boot block and the kernel's own structs, are
`unsafe fn`s (their `T` integers alone: no padding, bool, or
references), so each call says so for its type. 93 blocks and 2 impls:
`picobox-vmm` 36 and `Mmap`'s Send and Sync
(guest memory through `Mmap`'s pointer: the call area, `give_back`'s
counts and madvise, the madvise of RAM's 4 KiB and 2 MiB parts, the mapping itself and `Memory::guest_bytes_mut`, the kernel's first GiB and RAM alone, read-write;
kvm-ioctls' `set_xsave` and `set_user_memory_region`; a vCPU's state as
bytes and back, a checkpoint's (`Cpu::as_bytes`, `from_bytes`);
and live.rs's 18, libc calls with no std wrapper,
its sockets and epoll, and a new fd taken as owned), `picobox-abi` 4, all in boot.rs (`read_head`
and `write_head`, and the boot block's read and write), `picobox-image` 4 (the metadata read in place,
`Tree::at` and `table`, and written out, `as_bytes`), `picobox-host` 49: libc calls with no std
wrapper (fork and stdio in pbox.rs and
env/, perf, signals, and KVM_SET_SIGNAL_MASK on the vCPU's fd in profile.rs,
`getrusage` and KVM_GET_STATS_FD on the vCPU's fd in stat.rs), a new fd taken as owned, the metadata's `Tree::at`, build.rs's ELF
headers. env/'s 17 (start.rs 8, server.rs 5, client.rs 3, mod.rs 1): three forks
(relying on the server being one thread, so the child has every lock as
it was), the child's `setpgid` and `dup2` onto stdio (std's handles go on
using fds 0-2, now /dev/null), SIGCHLD ignored, the inherited fds'
`fcntl` and `close` (an fd without close-on-exec is no handle of ours),
PR_SET_PDEATHSIG, `stop`'s SO_PEERPIDFD `getsockopt` (the kernel writes
at most the `i32` it is given), its pidfd taken as owned, and
`pidfd_send_signal` (no siginfo); a command's wait changed (`epoll_ctl`); `malloc_trim` as a command with a large stdin ends; and the owner's watch:
`pidfd_open` and its fd taken as owned (a new fd, closed once, by its
`OwnedFd`), its epoll made by picobox-vmm's `epoll_of`, counted there (both
fds it adds, the listener and the pidfd, live as long as the epoll: the `Server` holds
all three, and a copy rebuilds its epoll in `own`, as it does `command_wait`,
the epoll of a running command's client, made empty with the server),
and `readable`'s `poll` (one `pollfd`, on the stack for the call). live.rs stays on libc
where std::net has a wrapper too: a non-blocking connect,
the ICMP datagram socket, TCP_INFO, and the edges' epoll have none, and
what it could replace (listen, accept, recvfrom, sendto, shutdown) would
save about 10 lines and 8 unsafe blocks less the 8 a typed `HostSocket`
adds back, for two changes: `TcpListener` listens with a backlog of 128,
not SOMAXCONN's 4,096, and accept's and recv_from's `SocketAddr`,
encoded again by `sockaddr`, would drop an IPv6 peer's flowinfo and
scope_id, which the kernel's `sockaddr_in6` keeps (a response's, and
so a journal's, bytes).

What nothing checks on this side, stated plainly: the guest writes its RAM
only in KVM_RUN, on the thread of the `Vm` that owns it, and the host
only through that `Vm`'s `&mut` (`Mmap`'s Send and Sync); no host
reference into it lives across a run (the call area's
`CallArea` is taken after the exit, its use ends before the next run); a
layer's file is never written once a VM can map it (the store writes
each aside and links it into place unless one is there, the tests' layers aside and renamed over the last), so its read-only slice doesn't change
under us. No place known to break either;
the guest's side has its own list (`kernel.md`, "unsafe").

## The calls: byte channels

The guest and the host exchange bytes on numbered channels, by eight
calls, one operation each, each synchronous: the guest stops while the host acts, and a VM
stops (for a branch, a snapshot, or a replay's end) only after a
response, so a stopped one has no call in flight; every call is one
request and
one response, each a fixed head and bytes (`Request`: the op, a channel, an
argument, flags, the last two each op's own; `Response`: the call it
responds to, the request's op and channel, so a
journal of responses reads without a replay; a result, a count or -errno;
and the host's time, on responses that bring something from outside: a
RECV's (stdin's or a dialed channel's) or an ACCEPT's, none an -errno, and a POLL's
but one's own timeout, nothing ready (the guest's: `journals.md`);
0 on the rest, which `Response::to`, the live responder's constructor, keeps so;
a replay writes the journal's recorded ones back as they were).
A request is a `Hypercall`, an enum with a variant per operation (and
`Panic`, an EXIT of `KERNEL_PANIC`), a RECV and SEND taking a channel
from boot as they take a dialed one: the
kernel writes one only by `encode`, and the VMM reads one only by
`decode`. Only POLL waits, for time to pass or
a channel (CONTROL too). There are no messages and no queues: a channel's bytes wait in
the host socket's own buffers, which also do the flow control, until a
call takes them. Channels 0 to 3 exist from boot, our init's fds 0 to 2 and the console, as sockets: `CONTROL`
(the exec protocol, init's messages both ways, the host's in and init's
out: a run's stdin and a live environment's commands, and their exit
codes, `environments.md`), `STDOUT`,
`STDERR` (`pbox run` keeps them apart, as `docker run` does), `CONSOLE`,
the kernel's console, sent only if the boot block's `console` (a bool) asks (`pbox run
--console` shows it on stderr, so a program's output is its own, as under
docker). The host can also stop the guest where it is about to run an address
(`picobox_host::profile::probe`, on the vCPU `Vm::vcpu` hands it: the CPU's four breakpoint registers, set through KVM's guest
debugging). With a probe armed, KVM sends every debug exception to the VMM,
a program's own trap flag's too, and `run` returns each, `Ran::Debug`,
for the host: `profile::debugged` injects a program's back into the guest,
and the trace runs on past a probe's with its instruction run once (RF),
so a probe's exit adds no guest instruction. `picobox-host/src/profile.rs`'s
syscall trace is two or three of them (`debugging.md`). The guest numbers the channels it dials, the lowest number
from 4 (`FIRST_DIALED`) it isn't using, 8,190 of them (below
`net::PAST_DIALED`; with CONTROL, the 8,191 pairs one POLL lists,
`MAX_CHANNELS`; abi's `Channel` takes up to `FIRST_DIALED` + `MAX_CHANNELS`), so a DIAL's response carries no
number, and a replay, which dials nothing, numbers them the same.

### Every operation

Each operation the guest can ask, one row each, is below: the one
reference for the boundary (`picobox-abi` has the numbers and heads both
sides compile against, and `Hypercall`'s `encode` writes each row's fields;
`decode` decides which row a request is, and any
request no row has, or with a field outside what its row allows, ends
the VM, `Exit::Violation`). A channel is a dialed one (abi's `Channel`)
unless the row says otherwise; which kind of socket one is, only the host knows, so a call on one of another kind gets the host socket's own answer (a taken-over kernel's: below). A `-` is a field the operation doesn't read (the
kernel sends 0; `decode` ignores it, as nothing after `decode` reads it).
A sockaddr is an internet one, a sockaddr_in or a
sockaddr_in6, exactly as abi's `sockaddr` writes it (flow and scope 0):
`decode` takes no other. A response is a `Response` head, then the data given;
its time is the host's only on a response that brings something from
outside (a RECV's, on CONTROL or a dialed channel, or an ACCEPT's, none an
-errno, and a POLL's but its own timeout's), 0 on the rest. A call on
a channel the host doesn't know (a branch's copy's, one a replay dialed)
is -ECONNRESET, but a HANGUP's of all of it, 0, and a DIAL's, which dials it. errnos are Linux's, and so are
sockaddrs in responses (sockaddr_in and sockaddr_in6, from the host's calls as they are). The VMM responds to a SEND on CONTROL, STDOUT, STDERR, or CONSOLE
itself, and EXIT has no response; a `Responder` responds to the rest.

| op | channel | arg | flags | data | Response |
|---|---|---|---|---|---|
| DIAL (1) | a free one, from `FIRST_DIALED`, the guest's choice; or a dialed one, to dial again | - | the kind (`DialKind`): 0 TCP, 1 UDP, 2 ICMP; with 256 (IPV6) for a UDP or ICMP socket of IPv6 (a TCP one's family is its address's) | TCP: the peer, a sockaddr; UDP: the peer it connects to, a sockaddr, or none; ICMP: none | a free channel: 0, a TCP connect going on in the background, a UDP socket connected to its peer if it has one (else each send names where to), or the family's ICMP datagram socket (Linux's ping socket); or -errno, no channel then. A dialed one: the host's connect again (to the peer named; -EISCONN with none), which for a stream is Linux's repeated connect's answer, -EALREADY going on, 0 or -EISCONN done, or its error |
| LISTEN (2) | a free one | the port | - | - | 0, the host listening at that port on the environment's address; -EACCES with `--no-publish`, -EMFILE past `MAX_LISTENERS`, or bind's error (-EADDRINUSE: taken) |
| ACCEPT (3) | a listening one | a free channel for the connection | - | - | that channel, then the peer in `SOCKADDR_IN6_SIZE` bytes (an IPv4 one's sockaddr_in, then zeros: the same bytes for the same peer, so two runs alike journal alike); or -errno (-EAGAIN: none yet; -EINVAL: not a listener) |
| RECV (4) | a dialed one, a stream's or a datagram one's; or `CONTROL` | the most to take, at most `MAX_RECV` | 1 to peek (Linux's MSG_PEEK), or 0; on `CONTROL` 0 | - | how many came (0: the end), at most the most, then the bytes, on a datagram channel after the sender in `SOCKADDR_IN6_SIZE` bytes (as ACCEPT's peer); or -errno (-EAGAIN: none yet); never waits. On `CONTROL`: with the time of `Stdio::now`, -EAGAIN for none yet (for a POLL on CONTROL), and the host may stop the VM after it |
| SEND (5) | a dialed one; or one from boot, `CONTROL`, `STDOUT`, `STDERR`, or `CONSOLE` | - | 1 (TO) for an address first (a dialed one's alone: the kernel's, a datagram's), or 0 | the destination if TO, a sockaddr (its family says its length), then the bytes | how many the socket took, or -errno (-EAGAIN: none fit; a stream's with an address the host socket's own answer, Linux's -EISCONN); on `CONTROL`, `STDOUT`, `STDERR`, or `CONSOLE` their count, all taken (`Responder::output`) |
| HANGUP (6) | a dialed one | - | 0, 1, 2: a direction, Linux's SHUT_RD, SHUT_WR, SHUT_RDWR, the channel staying; 3: all of it, the channel gone (`How`) | - | a direction: the host's shutdown's 0 or -errno (a listener's, or an unconnected datagram socket's, -ENOTCONN, as Linux's); all of it: 0 |
| POLL (7) | - | - | - | `Poll { channels, timeout }` (poll(2)'s order); on the wire the timeout first: a timeout (u64 ns, `FOREVER` for none), then a (channel, events) pair of u32s for each channel awaited (dialed ones, CONTROL), each once (the kernel's; `decode` doesn't check for repeats, harmless to the host), one at least and at most `MAX_CHANNELS`; events: POLLIN, POLLOUT, and `EDGE` | 0, then a u32 of events for each pair, in its order (0: none yet); a channel with an error or hung up, or unknown (CONTROL never is), has all it awaits at once with POLLERR and POLLHUP, and an unknown one POLLNVAL too, and `EDGE` if it awaits one; a host poll that fails (more pollfds, two a pair, than the host's soft RLIMIT_NOFILE: a POLL our kernel never makes) answers its -errno, which `check_response` refuses: the host's error, ending the VM |
| EXIT (8) | - | the program's exit code, its low byte (at most 255); or `KERNEL_PANIC` (256), a kernel panic, its line on the console before | - | - | none: the VM is done (after a panic `pbox` exits 255) |

Why these calls: the
network is at the socket level (`design.md`), so DIAL,
LISTEN, ACCEPT, RECV, SEND, HANGUP, and POLL are a host
socket's socket and connect, listen, accept, receive, send or sendto, shutdown or close, and poll, the kernel's sockets each one call from the host's;
output is a call on a channel from boot, so a program's stdout and a
connection's bytes cross the same way; and EXIT ends the VM
(a kernel panic's makes `pbox` exit 255, after the registers and the rip's
function: `debugging.md`). A connection's RECV never waits,
so the VM waits only in POLL. POLL's `EDGE` is
EPOLLET's edges, from an epoll per host socket (`network.md`). Memory
is no call: the kernel counts each 2 MiB page's frames allocated where the
host reads them (abi's `HUGE_PAGES`, whose `allocated` alone it reads), and
the host takes back the pages counted 0, with the vCPU stopped, in a POLL's wait idle 10 s
(lazily, `MADV_FREE`; a restore's file-mapped pages at once, `MADV_DONTNEED`: `memory.md`) and before a branch's or a snapshot's fork, in `Vm::save_cpu` (`MADV_DONTNEED`:
`memory.md`).

The responses of all but output (a SEND on CONTROL, STDOUT, STDERR, or CONSOLE)
and EXIT come from outside the VM: those are the inputs a journal
records, one event each, whatever the call. A RECV on CONTROL is made
when a read of stdin finds nothing the kernel read ahead; with nothing
yet (-EAGAIN) the reader waits on CONTROL as on a socket, and a POLL
listing CONTROL polls `Stdio::stdin_fd` (a live environment's listening
socket, `pbox run -i`'s fd 0), so while it waits the guest runs on, and
its memory is given back once idle. A live environment stops after a RECV on CONTROL
it responds to with -EAGAIN; poll says stdin is always readable (not yet fixed).
A LISTEN crosses only its port: the host listens at the environment's address, or
answers `EACCES` with `--no-publish` (at most 64 a VM, `MAX_LISTENERS`, a
listen past them `EMFILE`), and an ACCEPT on it
takes a connection, whose response is the new channel and the peer, an input as any
RECV's (`network.md`); a connection from the guest to its own listener
stays in the guest.

Any other exit (another port, MMIO such as a write to the image's
read-only slot, a read, a triple fault's shutdown, an MSR outside
`GUEST_MSRS`) ends the VM, `Exit::Violation`.
The kernel is ours, built with the VMM, but a program may have taken it
over (above), so `hypercall` takes nothing on trust. It reads
the port write once (`request_len`): one of other than 4 bytes, or a
length short of a head or past the request area (`REQUEST_HEAD` + `MAX_SEND`), ends the VM.
Then it decodes the request once, in place, before any `Responder` sees it, so that
none, a replay's, can skip it: `decode`, abi's, is the only way to a
`Hypercall` (a plain enum, a
variant per operation, and `Panic`, an EXIT whose code is `KERNEL_PANIC`; a RECV and a SEND take a channel from boot as a dialed one, `decode` holding the rule of which takes which: of those from boot, CONTROL alone is read, with no peek, and any is written, with no address; every other call takes a dialed one alone; each field in range, which is all a
`Responder` is handed: a live one (`Live`) hands `Net` the `Hypercall`, whose functions
take its fields and read the bytes no more): an
op it knows, each channel as its row says (a dialed one a `Channel`), each
sockaddr an internet one exactly as `sockaddr` writes it (a SEND's at its data's start), a
most at most `MAX_RECV`, a port within a u16, an exit code within a byte (or `KERNEL_PANIC`), flags within
what their row has, a POLL's timeout and whole pairs (one at least and at most `MAX_CHANNELS`, each
CONTROL or a dialed channel, its events within POLLIN, POLLOUT, and `EDGE`).
Any other
request ends the VM, `Exit::Violation`, saying what it was (`pbox` reports it and exits 255).
So a guest's request ends its VM, a Violation, and never panics the
VMM; the fuzzer holds it to that (below). A security review reads abi's
`decode` and `picobox-vmm/src/lib.rs`'s Policy section (with what holds the
rest to them: `hypercall`'s one cast to `CallArea`, `run`'s catch-all exit
Violation, `give_back`'s `madvise` of the pages it counts free, and the x86 section's
`msr_filter`).

`Exit::Violation` is the guest's breach of the contract; the host's own
failures are `Err`, apart from it. A response the guest can't be handed
is the responder's: `hypercall` checks each `Responder`'s response against its call
(`check_response`: a RECV's count at most what it asked, an ACCEPT's channel the
one it named, a POLL's result not negative and its data a word for each pair, the host's time only
where `brings_input` says) before it writes the response head, and one
that fails is an `Err`, never Refused; a replay calls `check_response` itself, so
its error names the journal's index. With nothing to copy, the
request is read where it lies, decoded once, and the response written in
its own area. The MSR filter (`msr_filter`: `KVM_X86_SET_MSR_FILTER`, default
deny, `GUEST_MSRS` allowed: the three the kernel writes, LSTAR and the
FS and GS bases, the rest being the VMM's to set (`create_vcpu`), with `KVM_CAP_X86_USER_SPACE_MSR` exiting on
the filter) makes any other rdmsr or wrmsr an exit, Refused, so a copy's
saved state (`Cpu`, the syscall MSRs `KERNEL_MSRS`, with EFER and the bases in
the special registers) is all the guest could have set.

Every number the guest gives that addresses
host memory is checked without overflow first: by `request_len`, by
`decode`, or by slicing; the counts `give_back` reads address
nothing: a page's address is the host's, from the count's index, within
RAM, never the kernel's first GiB (the call area's among it). The sites:

| Site | The guest's number | Checked by |
|---|---|---|
| `hypercall` | the port's length, the request's | `request_len`: 4 bytes, a head to `REQUEST_HEAD` + `MAX_SEND` |
| `Responder::respond`, a RECV on CONTROL | `arg`, the most to read | `decode`: at most MAX_RECV |
| `live.rs`'s `send` (a SEND with an address) | the destination, at the data's start | `decode`: within the request's data, an internet sockaddr exactly as `sockaddr` writes it (its family says its length) |
| `live.rs`'s `recv` | `arg`, the most to take | `decode`: at most MAX_RECV, the response's room past a datagram's sender's |
| `live.rs`'s `poll` | the pairs' channels | `decode`: whole pairs, at most `MAX_CHANNELS`, each CONTROL or a `Channel` |
| `Memory::give_back` | the 2 MiB pages' records (abi's `HugePage`, 8 bytes a 2 MiB page of RAM) | `free_ranges`: only whether each `allocated` is 0, the list's fields never read; an address from the record's index, whole pages within RAM, never the first |
| `Memory::give_back_top` | RAM's top 2 MiB page's free list: its record's `head` and its frames' links in `FRAMES` | at most 512 links, each a place checked within the page, the walk ending at the first past it: only that page's frames given back, the guest's own |
| `picobox-host/src/profile.rs`'s `kernel_word` (by its `word`: the trace, and `report`, where a failed run's guest was) | an address in the kernel's half | within `Vm::guest_memory`, or None |

`picobox-vmm/fuzz` holds three cargo-fuzz targets (libFuzzer, under
AddressSanitizer, outside the workspace, on the tree's pinned nightly:
`cargo fuzz run calls`, `decode`, or `vmm` in picobox-vmm). `decode`
is abi's `decode` alone, no VMM, no host, and no
sockets: any bytes, a request of
a length `request_len` lets through, `decode` into a `Hypercall` whose
slices all lie within the request and which `encode` writes back to
bytes that decode to it again, or an error: what the others can't see
(a slice past the request would read the area's other bytes
unnoticed), with no host's cost a request.
`vmm` is the VMM alone, with no host code: a fake `Responder` in the fuzz
crate responds with a response of the bytes' choosing, of any size and
content, and now and then a stop; whatever comes, `hypercall` never
panics and writes nothing of guest memory but the response area, every
request `decode` refuses is Refused, and every response `check_response` refuses
is an `Err`, never handed to the guest.
`calls` makes bytes all a guest hands the
VMM and a live responder but the exit's kind, with no KVM (`picobox-vmm/tests/fuzz`;
the live host is `picobox_vmm::live`): a
memory of 2 MiB of RAM, a page no one may touch past it, and steps,
each a hypercall (the port write's bytes, then bytes written at
the request area, then `hypercall`, a stop gone on from as
`Vm::run` does). Every sockaddr points
at its own loopback peers, so nothing dials out (a network namespace
needs privileges here), and a POLL waits a millisecond at most. Each
step is responded to or Refused, an `Err` from the host there a bug, and the VM's sockets are all closed after. What `calls`
found is kept in `picobox-vmm/tests/fuzz/found` (the inputs that panicked the
VMM before the checks that are now `decode`, rewritten in the new format, with a corpus covering what the target reaches),
which `picobox-vmm/tests/calls.rs`'s `found_by_fuzzing` replays on stable in the unit
tier; abi's unit tests round-trip every operation through `encode` and
`decode` and refuse each field out of its range, and `lib.rs`'s
`free_ranges_are_whole_pages_of_ram` tries every way 13
pages' counts can be (all `free_ranges` looks at is whether each is
0), `free_ranges_of_runs` the ranges of all free, all taken,
single taken pages and the most RAM's untouched middle, and
`give_back_takes_only_pages_counted_all_free` madvises a VM's
memory by them (no fuzz target reaches `give_back`: the fake host never
calls it). Kani proves what `decode` samples
for every request up to 64 bytes, op by op, and that a decoded call's
slices lie within its request, up to 64 bytes too (an IPv6 SEND's head and
address are 44), and the round trip within
small bounds (`picobox-abi/src/proofs.rs`, `#[cfg(kani)]`; run by hand, not by the tests). A request only a taken-over kernel sends harms only its
own guest: a DIAL of one kind on a channel of another is the host's connect again on whatever socket it is, or -EISCONN for one naming no peer. What its
programs choose is checked as Linux would: a connect's or bind's
sockaddr not an internet one fails with `EAFNOSUPPORT` in the kernel, as
`network.md` says, and so does a sendto's on an IPv4 socket (`EINVAL` on
an IPv6 one), so no request carries one, and the host makes only internet sockets:
TCP, UDP, or, for an ICMP DIAL, the family's ICMP datagram socket, never a
raw one. Each address a socket goes to, a DIAL's (again too)
and a SEND's, goes to the host's socket as it is, unchecked (a guest's network is the host's, unfiltered),
the host network's to route, as for a container: a kernel taken over
could reach the host's loopback services this way, which the kernel
never asks for (`network.md`; `design.md`'s Limits says what a guest
reaches).

The VMM's state is one struct, `Vm` (`picobox-vmm/src/lib.rs`): the vCPU,
the KVM VM, and guest memory (the kernel's first GiB, RAM and the
image, with RAM's size: `Memory`, its fields private, so `Memory::from_map`
checks once that the first GiB, which holds the call area, and RAM are
within the mapping); a hypercall is a function
of the memory alone (`hypercall`), so the fuzzer drives one with no vCPU
(the guest's dialed channels are a live responder's, below). Everything else
(the file tree, processes, time, even the call area) is in the guest memory the guest writes, its first GiB and RAM. `Vm::run` hands a hypercall's exit to `hypercall`,
which turns it into calls on a `Responder`: a SEND on CONTROL, STDOUT, STDERR, or CONSOLE goes to its `output`, with the channel
(the terminal for `pbox run`, a live environment's server, a buffer in
tests, a journal wrapping any of them), and the VMM responds to it; every
other call but EXIT goes to `Responder::respond` as its `Hypercall`,
with the response area's data, where the response's data goes, and
`give_back`, which a live responder's wait calls once idle; the
responder returns the response's head (`Response::to`'s), its data's length,
and whether to stop, and the VMM checks it and writes the head. A live responder
(`Live`, picobox-vmm's live.rs) responds to it: a RECV on CONTROL by its
`Stdio::stdin` (its `Input`: so many bytes; -EAGAIN for `NoneYet`, which only
a source with a `stdin_fd` says; or -EAGAIN and a stop for `Pause`), read into
a buffer of `MAX_RECV` that `Live` keeps and copied
into the response, with the time from `Stdio::now` (the host's clock unless
the source says otherwise: tests say none); the rest from its `Net`,
the VM's sockets, with the host's clock. A journal wrapping a live responder
records each response, its head and then its data (`Recorder`), and a replay gives the recorded one in its place
(`Replay`: the recorded op and channel must be the call's, and the response pass `check_response`),
with no sockets; so only the journals know of journals, and only a live
host holds sockets (a branch's copy drops the original's: `env/server.rs`'s
`disown`). A `Responder` can
stop the VM after any response it gives (`Then::Stop`, and `run` returns
`Ran::Stopped`, not an `Exit`; a `stdin` read's `None`, a response of
-EAGAIN, as nothing yet); the next `run` goes on from there, the guest
finding that response as any, so a stopped VM is its memory and vCPU and
nothing else. A branch or snapshot copies a stopped VM:
`Vm::save_cpu` reads the vCPU's state where its KVM VM was made (KVM keeps a
VM to the process that made it), and in a forked process `Vm::into_snapshot`
lets that KVM VM go, leaving a `Snapshot` (guest RAM, the image, the
state; not the channels, whose connections
stay the original's: the copy finds them reset),
which `Snapshot::resume` makes a VM again in the process that calls it:
a branch's child at once, a snapshot's for each copy. Its parts are
public, and the vCPU's state is plain bytes (`Cpu` is `repr(C)`), so the host
writes one out as a checkpoint and builds one again over fresh memory
(`Memory::new`), the checkpoint's pages mapped over it from its file
(`Memory::map_file`, which keeps the ranges for the next checkpoint's
`Memory.mapped`), to resume (`environments.md`).


CPUID is not the host's but a fixed table, `PINNED` in lib.rs's x86 and KVM section, the
same on every host: glibc picks its string functions and copy
thresholds by CPUID, and OpenSSL, numpy, and OpenBLAS their kernels, so
on another CPU a run could take other paths, and its journal diverge.
The table is a Haswell's (GenuineIntel, family 6, model 0x3f) with its
user features: x86-64-v3 (AVX2, FMA, BMI1/2, MOVBE, F16C, LZCNT), AES,
PCLMULQDQ, ERMS, and XSAVEOPT; its caches are Haswell's but L3, unshared,
listed in leaf 4 and by descriptor in leaf 2 too, L3 24 MiB and 24
ways in both (descriptor 0xec, the nearest to a Haswell's 25 MiB and
20; glibc's twelve cache queries then find every cache in leaf 2 and walk leaf 4
for none: 22 CPUID exits a glibc exec, against 55 with leaf 2 as 0xff
alone (measured with Ubuntu 24.04's `/bin/true`),
and the highest leaf below 0x14 and `AT_MINSIGSTKSZ` one fewer each); 48
virtual and 39 physical address bits (the fewest such a CPU has, and
enough for `MEMORY_MAX`, 512 GiB, the direct map's, which the kernel's first GiB, the most RAM and the most image fit in). Hosts are assumed at least that recent, Intel's Core since Haswell
or AMD's since Zen 3, which have all of it. The kernel's crate is
built for them too, with POPCNT, LZCNT, BMI1, BMI2, and MOVBE (Cargo.toml's
kernel profiles; integer instructions only: its code leaves the program's
SSE and AVX registers alone, which a syscall's entry doesn't save), and
pbox refuses a host without any of them, by name, before it boots a VM
or restores a checkpoint (picobox-host's `host_has_kernel_features`). Its memcpy
and memset are its own (arch.rs; memmove is compiler_builtins'), one `rep
movsb` or `rep stosb` each, for
ERMS, which compiler_builtins' precompiled versions don't use; a host
without ERMS runs them correctly, only slower, so pbox doesn't check for
it. Nothing checks the rest: on an
older host a program would fault on an instruction the guest was told exists.
Left out: AVX-512, ADX, and the like, which current hosts vary in having
(Haswell lacks them); RDRAND and RDSEED (KVM then makes them invalid
instructions, SIGILL, but AMD's KVM can't trap RDRAND or RDSEED, so there they still work),
which are inputs a journal couldn't record; the hypervisor bit and KVM's
paravirtual leaves (kvmclock reads host time); a brand string, which
nothing has needed; and the TSC's frequency (leaves 0x15 and 0x16, zero:
not enumerated, so programs calibrate). Past the highest leaf KVM
answers as Intel's CPUs do, with the highest's bytes, so leaf 0 names
0x13, a leaf the table hasn't, and every leaf past the table's is zero.
A Haswell's own highest is 0xd; leaf 0 says 0x13 on purpose, and set
back to 0xd it would give leaf 0xd's bytes again for 0xe on, the TSC's
leaves among them (`tests/syscalls`' `cpuid_is_pinned` fails then);
leaves 0xe on read zeros. Not 0x14 or more: glibc asks leaf 0x14
(processor trace) when the highest reaches it, a CPUID exit an exec. Hiding a feature doesn't disable it, but for
AVX-512, whose registers XCR0 leaves off: a program that uses ADX or SHA
without asking CPUID still runs where the host has them, and faults
where it doesn't. The table is fixed per build, as the kernel
is, so a journal doesn't carry it. The VMM enables the extended state
the table has (`CR4.OSXSAVE`; picobox-abi's `XCR0`: x87, SSE, AVX,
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

The sampling profiler (`pbox run --sample`, read by `pbox report`) is the host's (`picobox-host/src/profile.rs`),
the VMM's part `Ran::Signal`, `Vm::vcpu`, and `guest_memory`: the host
sets the vCPU's signal mask itself (`profile::signal_mask`), so a signal
reaches KVM_RUN, which then returns `EINTR` and `run` with
`Ran::Signal`, and reads its registers (KVM_GET_REGS) and guest
memory (its `kernel_word`). The one unsafe block this takes is that
ioctl (KVM_SET_SIGNAL_MASK, which kvm-ioctls doesn't wrap): KVM reads
the 12 bytes of a `[u32; 3]` on the stack (a sigset's length, 8, then
the empty set) from the vCPU's own fd, which the `Vm` keeps open for
the call; nothing unchecked beyond that, and no break known. The
probes and the registers are kvm-ioctls' safe calls. What sends the signal is a perf
counter of the thread's guest instructions that overflows every N of
them. SIGPROF is blocked in the thread but inside
KVM_RUN (`KVM_SET_SIGNAL_MASK`, an empty mask there: pbox blocks no
other signal), so it never interrupts a syscall of the host's own (a
poll, a read of stdin) and is never delivered: KVM blocks it again as
KVM_RUN returns, and `Profile::sample` takes it with a zero-timeout
`sigtimedwait`, records the guest's rip, and the run goes
on. One that comes while the host responds to a call waits for the next
KVM_RUN, which returns at once: the host's time is sampled at the
guest's call. A sample reads the guest's registers (KVM_GET_REGS): its rip alone (`pbox
report` names the kernel's).

The guest can't see a sample: the exit and the register read change
nothing in it, and no host time reaches it, so a profiled run's output,
trace, and guest instruction and branch counts are an unprofiled run's
(`picobox-host/tests/cli.rs`' `sample_leaves_the_run_unchanged`). A
sample costs a return to the VMM, about a call's cost.

## Memory map and boot

Guest physical memory (`picobox-abi`) is the kernel's first GiB, RAM at
1 GiB (`RAM_START`), the image's metadata at `META` (64 GiB, past RAM's most)
and its layers at `LAYERS` (65 GiB, past the metadata's most), whatever
RAM's size and the image's: two host mappings (`Memory::new`), the
first anonymous, read-write and `MAP_NORESERVE`, the second the image's,
reserved `PROT_NONE` from `META` to the layers' end with its files
mapped private and read-only over it, each from a 2 MiB boundary (the
rest, the metadata's room past it and the gaps between files, stays
reserved: no other mapping lands there, and a guest's access, KVM_RUN's
EFAULT, ends its VM refused, as one outside guest memory does (EFAULT
is also the host unable to back guest memory, which the refusal's
reason names too),
`a_read_between_the_images_files_ends_the_run`) and with
`MADV_HUGEPAGE`: the host's page cache holds a file in pieces of up to
2 MiB; the host maps such a piece with one 2 MiB entry, and KVM then
maps it 2 MiB at a time, only where the file's offset and the guest's
and host's addresses agree modulo 2 MiB (`-m` rounds RAM up to whole
2 MiB pages, so RAM's map whole too; `memory.md`'s "The image's frames" has what it saves and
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
cache. The kernel's tables, in its first GiB, have room for the limits
(`memory.md`), but the host backs only what they fill. Most of RAM is in 2 MiB host pages
(`memory.md` says where, and why). The kernel's first GiB and RAM, one
read-write host mapping, are one KVM memory slot, and the image
another, read-only, from `META` to the layers' end, registered at boot
and again by
`Snapshot::resume`; each costs about 30 us (under strace, 23
to 65, ten starts at load ~7: a slot's registration waits out an SRCU
grace period, below).

A slot's cost grows with its size on Ubuntu 24.04's stock 6.8, built
with KVMGT (Intel GPU virtualization), which keeps two bytes for each
page of every slot, so a start pays for the slots' size. On Linux 7.0 too a slot's cost grows with its size, less: about 20 µs
a small one and 52-55 µs at 128 GiB (measured on a Xeon
Silver 4314, cores 32-47, the performance governor: the slot ioctls'
time a start by `strace -T`, medians of 30-40 rounds, 40-43 µs for two
slots, 78 for four with the two extra 1 GiB each, 83 at 8 GiB, 144 at
128 GiB, on a build with dummy slots), much of it an SRCU grace
period KVM waits out, asleep, with the callback on CPU 0.
The MSR filter goes in before the slots: `KVM_X86_SET_MSR_FILTER` waits out
a grace period too, which SRCU expedites on a VM that has had none (about
40 µs); set after the slots, it waited a normal one, 4.0 ms of every
start (median of 30).

The kernel's file holds boot page tables at `BOOT_PAGE_TABLES`, in its slot past `_start`'s page (constant bytes, picobox-kernel's `paging::boot_tables`, so the VMM writes none and every VM shares the pages its kernel never writes), that map
the kernel's 1 GiB at `KERNEL_VIRT` (the top 2 GiB of the address space)
and the first 512 GiB of physical memory (the kernel's first GiB, RAM, and the image) at
`DIRECT_MAP`, in 1 GiB pages, global (`CR4.PGE`), so the TLB keeps them
when the kernel switches between processes' page tables, and
the VMM sets CR3 to them and starts the vCPU in 64-bit mode at the kernel's entry. The kernel
adds nothing to them (its heap is in the first GiB, in the direct map:
`memory.md`), and every process's page tables copy their upper half.
The lower half of every address space belongs to the program.

The kernel's `kmain` (`main.rs`) has its own `arch.rs` install its GDT, TSS,
and IDT and point `syscall` at its entry (LSTAR). The VMM's `create_vcpu`
set the rest already: EFER.SCE, STAR, SFMASK, CR4, and XCR0; the three
syscall MSRs are `KERNEL_MSRS`, which a branch's vCPU state carries. `kmain` then sets up the frames, the file
tree, pid 1, and /proc's two inode numbers, and runs the command from the boot block. `CR4.TSD` makes `rdtsc`
and `rdtscp` fault in user mode; the kernel emulates them from virtual
time.
