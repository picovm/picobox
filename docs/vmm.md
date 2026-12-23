# The VMM: the boundary

`picobox-vmm` turns KVM into the smallest virtual machine Picobox's kernel needs: one vCPU, guest RAM, and a read-only image mapped after it. The guest communicates with the host through seven hypercalls (each a write to a single I/O port) and exits with a `hlt` instruction.

The VMM and the runtime's live responder form the security boundary. Whatever the guest does, it can reach the host only through those seven hypercalls and `hlt`. Of the three interfaces in [design.md](design.md), this document covers **the hypercalls** between the kernel and the VMM; the VM API and exec protocol above it are in [running.md](running.md) and [environments.md](environments.md).

`picobox-runtime` boots and serves VMs with `picobox-vmm`. For foreground runs and offline replay, the CLI passes terminal and tracing options to the runtime (`env::Foreground`). Tests that drive a VM directly also use VMM types.

| File / Crate | Responsibility |
|---|---|
| `picobox-vmm/src/lib.rs` | Security policy (`request_len`, `free_ranges`, `end`), `Responder`, `Vm::run`, and `hypercall`. Debug exits are returned directly as `RunOutcome::Debug` so `picobox-runtime/src/trace.rs` can manage probes through the `Vm`'s `vcpu`. |
| `picobox-vmm/src/cpu.rs` | vCPU lifecycle (`prepare_fork`, `restore_cpu`, `Cpu`, `into_state`, `VmState::resume`) and x86/KVM setup: pinned CPUID (`PINNED`), 64-bit vCPU initialization (`create_vcpu`), KVM memory slots (`kvm_vm`), and the MSR filter (`msr_filter`). |
| `picobox-vmm/src/memory.rs` | Guest memory (`Memory` over `Mmap`), image file mappings (`ImageFiles`), free 2 MiB page reclamation (`give_back`), and copy-on-write checkpoint mappings (`map_file`). |
| `picobox-runtime/src/live.rs` | Live responder (`Live`) connecting `HostIo` (`output`, `stdin`, `stdin_fd`, `now`) and host sockets (`Net`). Translates dialed channels to host sockets, handles `POLL` (including `EDGE` and `stdin_fd`), and triggers idle memory give-back after 1 s (`GIVE_BACK_AFTER_MS`). |
| `picobox-abi` | Shared contract re-exported at the crate root: `hypercall.rs` (port, ops, `CallArea`, `Channel`, `DialKind`, `HangupMode`, `Hypercall`, `Request`, `Response`), `address.rs` (`inet_addr`, `sockaddr`), `memory.rs` (layout constants, `HUGE_PAGES`, `HugePage`, `RAM_START`, limits), `boot.rs` (boot block, CPU startup constants, `GUEST_MSRS`, `INIT_NAME`), and `proofs.rs` (Kani proofs); beside them, not re-exported, `control.rs` (the exec protocol with our init, [environments.md](environments.md)), and `diff.rs` (`/proc/diff`'s kinds, [files.md](files.md)). |

## The boundary

The security boundary includes the KVM engine (`picobox-vmm`) and the live responder (`picobox-runtime::live`) that passes decoded requests to the host. The kernel trusts user programs—syscall pointers are probed, then accessed directly, and bad pointers are `EFAULT` ([kernel.md](kernel.md))—so a malicious program could take over the kernel. That cannot compromise the host, though a compromised kernel could break determinism (for example, by reading the real timestamp counter).

The host and its journals are trusted. The VMM validates response shapes only enough to fail loudly on a corrupted journal.

### Boot inputs and isolation

Before starting the guest, the host provides `Vm::new` with:

- **The kernel binary** (`ImageFiles::kernel`): embedded in `pbox` (`picobox_runtime::KERNEL`), written once into the data directory (`picobox-runtime/src/store/mapped.rs`), and mapped copy-on-write at the start of `KERNEL_SLOT` (`Memory::new`). Starting a VM copies no pages; guest writes to `.data` and `.bss` copy on demand, while code pages remain shared.
- **The boot block**: `BootConfig::boot_block` writes the machine header (boot wall clock, console flag and RAM size) and one complete `EXEC` frame (command, environment, working directory and user) into a single buffer. The frame’s own length delimits it in the call area. The VMM copies it to the start of `HYPERCALL_AREA`. The runtime sets the requested console flag in that copy. The kernel reads it via `read_boot` before its first hypercall overwrites the area.
- **The image** (`ImageFiles`): file descriptors and lengths for the image's metadata and layers, mapped read-only without reading their contents.

The host validates all limits up front (`picobox_runtime::within_limits` and `picobox_runtime::boot`):

- RAM size: 64 MiB to 63 GiB
- Image layers: at most 128 GiB
- Image metadata: at most 1 GiB and 4 million inodes (checked during import by `picobox-oci`'s `write_meta`)
- Boot block: at most 512 KiB (the size of `HYPERCALL_AREA`)

The image is the only host data the guest can read—there are no host mounts or shared directories. Files written by programs live in guest RAM, so nothing on the host changes underneath the VM and branching a VM copies its filesystem state.

### Hypercall transport

At runtime, the guest writes output, reads stdin (under `pbox run -i` or a live environment), and uses the network through seven hypercalls. Each hypercall is an `out` instruction to I/O port `HYPERCALL_PORT` (`picobox-abi`).

The shared `CallArea` occupies all 512 KiB of `HYPERCALL_AREA` in the kernel's first GiB:

- **Request area**: a `Request` header followed by up to `MAX_SEND` (256 KiB) of payload.
- **Response area**: a `Response` header followed by its payload (the remaining space up to 512 KiB).

To issue a hypercall, the guest writes its request into the request area and writes the request length to `HYPERCALL_PORT`. That triggers a single VM exit; when `out` completes, the response is in the response area (which only the VMM writes).

An I/O port is used rather than MMIO or `vmcall`: KVM delivers port-I/O metadata directly to userspace without instruction decoding or emulation (unlike MMIO), and without handling the exit inside the host kernel first (unlike `vmcall`).

### Unsafe code

`picobox-abi` denies `unsafe` but in its `image` module, which reads the mapped image. Every `unsafe` block in `picobox-vmm`, `picobox-abi`'s `image`, `picobox-runtime`, and `picobox` (`pbox`) carries a `// SAFETY:` comment. Each of their crate roots denies `unsafe_op_in_unsafe_fn` and Clippy's `undocumented_unsafe_blocks`.

- Hypercall headers (`Request`, `Response`, and `POLL` pairs) and the boot block are read and written field-by-field in little-endian order with no `unsafe`.
- The remaining `unsafe` blocks cover guest memory access via `Mmap`, vCPU state serialization, and raw `libc` calls (sockets, `epoll`, `fork` and `clone`, stdio and the terminal, signal handlers, rlimits, pidfds, and `perf`).

Two invariants are not checked by the compiler:

1. **Exclusive guest memory access**: the guest writes RAM only during `KVM_RUN` on the `Vm`'s thread, and the host accesses it only through `&mut Vm`. No host reference into guest memory (`CallArea`) lives across a `KVM_RUN`.
2. **Immutable layer files**: once a layer file is visible to any VM, it is never modified (the store writes layers to a temporary file and links them into place), so read-only mappings never change underneath a running VM.

See [kernel.md](kernel.md) ("Unsafe") for the guest-side invariants.

## The calls: byte channels

The guest and host exchange bytes over numbered channels using seven synchronous hypercalls. Each call is a single request/response pair; the guest is stopped while the host handles it, and a VM pauses (for branching, snapshotting, or replay stop) only after a response, so no call is ever in flight in a stopped VM.

- **`Request`**: operation code, channel number, an operation-specific argument, flags, and optional payload bytes.
- **`Response`**: echoes the request's operation and channel (so journals are self-describing without replay), a result (byte count or `-errno`), optional payload bytes, and a host timestamp.
  - The host timestamp is populated only on responses that bring external input: successful `RECV` (on `CONTROL` or a dialed channel), successful `ACCEPT`, and `POLL` when it returns something other than its own timeout ([journals.md](journals.md)). All other responses carry timestamp `0`, enforced by `Response::to`.

The kernel encodes requests exclusively through `Hypercall::encode`, and the VMM reads them exclusively through `Hypercall::decode`. Only `POLL` blocks. There are no message queues: unread channel bytes remain in the host socket's kernel buffers, which provide natural flow control.

### Channels and debug probes

Channels `0`–`3` exist from boot. Init gets the first three as [file descriptors](files.md). The kernel writes directly to the console.

- `CONTROL` (`0`): bidirectional exec protocol (stdin / live commands in, exit codes out; [environments.md](environments.md)).
- `STDOUT` (`1`) and `STDERR` (`2`): kept separate, as in `docker run`.
- `CONSOLE` (`3`): kernel console messages, emitted only when the boot block's `console` flag is set (`pbox run --console`).

The guest allocates dialed channel numbers sequentially starting at `FIRST_DIALED` (`4`), up to 8,190 channels (`MAX_CHANNELS` = 8,191 including `CONTROL`). Because the guest chooses channel numbers deterministically, `DIAL` responses do not need to return a channel ID, and replays assign identical numbers without opening sockets.

For tracing (`--trace`, [running.md](running.md)), the host can arm hardware breakpoint probes via KVM guest debugging (`picobox_runtime::trace::probe` on `Vm`'s `vcpu`). `Vm::run` returns debug exits as `RunOutcome::Debug`; `trace::debugged` re-injects guest-owned trap exceptions and resumes past probes with `RF` set so probes add zero guest instructions.

### Every operation

This table is the complete hypercall specification (`picobox-abi`). Any request with an unknown operation or out-of-range field terminates the VM with `Exit::Violation`.

- A `-` means the field is ignored (the kernel sends `0`; `decode` ignores it).
- Unless noted, `channel` is a dialed channel (`Channel`).
- Socket addresses must be IPv4 (`sockaddr_in`) or IPv6 (`sockaddr_in6`) formatted exactly as `picobox_abi::sockaddr` writes them (flow and scope `0`).
- Calls on a channel unknown to the host (for example, a socket inherited across a branch or replay) return `-ECONNRESET`, except `HANGUP` (all) which returns `0` and `DIAL` which opens it.
- The VMM handles `SEND` on `CONTROL`, `STDOUT`, `STDERR`, and `CONSOLE` directly via `Responder::output`; all other calls go to `Responder::respond`.

| Op | Channel | Arg | Flags | Request Data | Response |
|---|---|---|---|---|---|
| `DIAL` (1) | Free dialed channel, or existing dialed channel to re-connect | `-` | `DialKind`: `0` TCP, `1` UDP, `2` ICMP; OR with `256` (`IPV6`) for IPv6 UDP/ICMP (TCP infers family from address) | TCP: peer `sockaddr`; UDP: optional peer `sockaddr`; ICMP: none | Free channel: `0` (non-blocking TCP connect started, UDP socket optionally connected, or ICMP datagram/ping socket created) or `-errno`. Existing channel: re-runs host `connect` (`-EISCONN` if no peer), returning `-EALREADY`, `0`, `-EISCONN`, or `-errno`. |
| `LISTEN` (2) | Free dialed channel | Port (`u16`) | `-` | `-` | `0` (listening on the environment's address), `-EACCES` under `--no-publish`, `-EMFILE` past `MAX_LISTENERS` (64), or bind's `-errno` (e.g., `-EADDRINUSE`). |
| `ACCEPT` (3) | Listening channel | Free dialed channel for new connection | `-` | `-` | New channel number, followed by peer address in `SOCKADDR_IN6_SIZE` bytes (IPv4 zero-padded for deterministic journaling); or `-errno` (`-EAGAIN` if none ready, `-EINVAL` if not a listener). |
| `RECV` (4) | Dialed channel or `CONTROL` | Max bytes (`<= MAX_RECV`) | `1` (`MSG_PEEK`) or `0`; must be `0` on `CONTROL` | `-` | Byte count (`0` on EOF) followed by bytes (for datagrams, prefixed by sender in `SOCKADDR_IN6_SIZE` bytes), or `-errno` (`-EAGAIN` if none ready). Never blocks. On `CONTROL`, timestamps with `HostIo::now` and allows the host to pause the VM. |
| `SEND` (5) | Dialed channel or boot channel (`CONTROL`, `STDOUT`, `STDERR`, `CONSOLE`) | `-` | `1` (`TO`) if destination address precedes data (dialed channels only), else `0` | Optional destination `sockaddr` (if `TO`), followed by payload bytes | Bytes accepted or `-errno` (`-EAGAIN` if full, `-EISCONN` if `TO` on stream). Boot channels accept all bytes via `Responder::output`. |
| `HANGUP` (6) | Dialed channel | `-` | `HangupMode`: `0` `SHUT_RD`, `1` `SHUT_WR`, `2` `SHUT_RDWR` (channel stays open); `3` close and free channel | `-` | For `0`–`2`: host `shutdown` result (`0` or `-errno`, e.g., `-ENOTCONN`). For `3`: `0`. |
| `POLL` (7) | `-` | `-` | `-` | Timeout (`u64` ns, `FOREVER` for infinite) followed by `1..=MAX_CHANNELS` `(channel, events)` `u32` pairs (`POLLIN`, `POLLOUT`, `EDGE`) | The nanoseconds the host waited (`0` at the timeout) followed by a `u32` event mask per pair (`0` if not ready). Errors/hangups return requested events + `POLLERR`/`POLLHUP` (plus `POLLNVAL` if unknown, and `EDGE` if requested). Host `poll` failure returns `Err`, ending the VM. |

### Exit and design rationale

A VM exits without a hypercall: the kernel executes `hlt` (with interrupts disabled) and places its exit code in `rax`—either `0`–`255` for the program's exit status or `KERNEL_PANIC` (`256`) after logging to the console. Because KVM is configured with no interrupt controller, `hlt` exits to the VMM, which checks `rax` (`end`) and terminates the VM (`pbox` exits `255` on a kernel panic). Any other `rax` value is refused as `Exit::Violation`.

The hypercall design keeps the host/guest interface minimal:

- **Socket-level networking** ([design.md](design.md)): `DIAL` through `POLL` map directly to host socket operations; `EDGE` tracks `EPOLLET` edge events via a per-socket `epoll` ([network.md](network.md)). Guest-to-guest connections to a guest's own listener stay entirely inside the guest.
- **Unified I/O and journaling**: Boot channels (`STDOUT`, `STDERR`, `CONSOLE`) use `SEND`; external inputs (every non-output response) are recorded in the journal uniformly. `CONTROL` reads return `-EAGAIN` when empty, letting the guest block in `POLL` on `HostIo::stdin_fd` while idle memory is reclaimed.
- **No memory hypercall**: The kernel maintains per-2-MiB-page allocation counts in `HUGE_PAGES`. The host reclaims pages with count `0` while the vCPU is stopped—after 1 s idle in `POLL` (lazily via `MADV_FREE`, or `MADV_DONTNEED` for checkpoint-mapped pages) and when freezing a VM in `Vm::prepare_fork` or continuing a replay as a live branch (`MADV_DONTNEED`; [memory.md](memory.md)).

### Validation and security

Any unexpected VM exit—an unknown I/O port, MMIO (such as writing to the read-only image slot), a triple fault, or an MSR access outside `GUEST_MSRS`—terminates the VM with `Exit::Violation`. `Exit::Violation` represents a guest contract breach (reported by `pbox` with exit code `255`); host-side failures return `Err`.

Because a user program could compromise the guest kernel, `hypercall` trusts nothing:

1. `request_len` verifies the port write is 4 bytes and the length is within `REQUEST_HEAD..=(REQUEST_HEAD + MAX_SEND)`.
2. `picobox_abi::decode` validates and parses the request in place into a `Hypercall` enum before any `Responder` sees it. `decode` enforces channel rules (e.g., among boot channels, only `CONTROL` can be read, without peek; any can be written, without a destination address), `sockaddr` layout, `MAX_RECV`, port bounds, flags, and `POLL` pair limits.
3. `msr_filter` (`KVM_X86_SET_MSR_FILTER`, default-deny with `KVM_CAP_X86_USER_SPACE_MSR`) allows only `GUEST_MSRS` (`LSTAR`, `FS_BASE`, `GS_BASE`). This guarantees that a saved `Cpu` state (`KERNEL_MSRS` plus special registers) captures everything the guest could have modified.

A security review covers `picobox-abi`'s `decode`, the Policy section of `picobox-vmm/src/lib.rs`, `hypercall`'s cast to `CallArea`, `Vm::run`'s catch-all `Exit::Violation`, `Memory::give_back`, and `msr_filter`.

Every guest-supplied number that indexes or addresses host memory is bounds-checked without overflow:

| Site | Guest-supplied value | Validation |
|---|---|---|
| `hypercall` | Port write length | `request_len`: 4-byte write, `REQUEST_HEAD..=(REQUEST_HEAD + MAX_SEND)`. |
| `Responder::respond` (`CONTROL` `RECV`) | `arg` (max bytes) | `decode`: `<= MAX_RECV`. `HostIo::stdin` writes directly into that slice of the response. |
| `live.rs` `send` (`TO`) | Destination `sockaddr` | `decode`: within request payload, valid `sockaddr_in`/`sockaddr_in6`. |
| `live.rs` `recv` | `arg` (max bytes) | `decode`: `<= MAX_RECV` (fits in response area after datagram sender). |
| `live.rs` `poll` | `(channel, events)` pairs | `decode`: whole pairs, `1..=MAX_CHANNELS`, each `CONTROL` or `Channel`. |
| `Memory::give_back` | `HugePage` records (`HUGE_PAGES`) | `free_ranges`: checks only `allocated == 0`; computes host address from index within RAM (never the kernel's first GiB). |
| `Memory::give_back_top` | Top 2 MiB page free list (`head`, `FRAMES` links) | Walks at most 512 links, checking each full 32-bit link before following it within the top page. |
| `picobox-runtime/src/trace.rs` `kernel_word` | Kernel-half virtual address | Checked against `Vm`'s memory (`guest_bytes`); returns `None` if out of range. |

**Verification**: `picobox-vmm/fuzz` provides two `cargo-fuzz` targets (`./test.sh fuzz-vmm`): `vmm` fuzzes `hypercall` against a mock `Responder` to verify no panics and no writes outside the response area, and `calls` fuzzes guest call sequences against `Live` without KVM (`picobox-vmm/fuzz/harness.rs`, regressions replayed in `picobox-runtime/tests/calls.rs`). Kani proves `decode` memory safety and `encode`/`decode` round-tripping for requests up to 64 bytes (`picobox-abi/src/proofs.rs`, `./test.sh kani`).

**Network scope**: The host creates only TCP, UDP, and ICMP datagram (ping) sockets—never raw sockets. Destination addresses in `DIAL` and `SEND` are passed to the host network stack unfiltered, as in a container; a compromised guest kernel could reach host loopback services ([network.md](network.md); [design.md](design.md)).

### VMM state and CPUID

All VM state lives in `Vm` (`picobox-vmm/src/lib.rs`): the vCPU, the KVM VM handle, and `Memory`. Everything else (filesystem, processes, clocks, call area) resides in guest memory.

- `Vm::run` routes output to `Responder::output` and other hypercalls to `Responder::respond`. `Live` serves stdin and host sockets, `Recorder` wraps `Live` to write a journal, and `Replay` serves recorded responses with no sockets.
- Any `Responder` can set its `Answer`'s `pause` to pause the VM cleanly. Branching and snapshotting call `Vm::prepare_fork`, fork the host process, release the KVM VM in the child (`Vm::into_state`), and recreate it (`VmState::resume`); host sockets stay with the original ([environments.md](environments.md)).

To keep execution deterministic across machines (glibc, OpenSSL, NumPy, and OpenBLAS select code paths by CPUID), the VMM presents a fixed CPUID table (`PINNED` in `picobox-vmm/src/cpu.rs`):

- **Model**: Intel Haswell (`GenuineIntel`, family `6`, model `0x3f`), 48-bit virtual / 39-bit physical addresses.
- **Exposed features**: x86-64-v3 (AVX2, FMA, BMI1/2, MOVBE, F16C, LZCNT), AES, PCLMULQDQ, ERMS, XSAVEOPT, with `XCR0` (`picobox-abi`) enabling x87, SSE, and AVX.
- **Host requirement**: Intel Haswell or AMD Zen 3 or newer. `picobox-runtime` checks `POPCNT`, `LZCNT`, `BMI1`, `BMI2`, and `MOVBE` before booting or restoring (`host_has_kernel_features`).
- **Omitted features**: AVX-512 (also disabled in `XCR0`) and ADX (vary across hosts); `RDRAND`/`RDSEED` (non-deterministic); hypervisor bit and KVM paravirtual leaves (including `kvmclock`); and TSC frequency (forcing calibration).

## Memory map and boot

Guest physical memory (`picobox-abi`) uses fixed base addresses regardless of RAM or image size:

| Region | Guest Physical Base | Backing & Permissions |
|---|---|---|
| Kernel first GiB | `0` | Anonymous `MAP_NORESERVE` read-write (`KERNEL_SLOT` COW-mapped from kernel file) |
| Guest RAM | `RAM_START` (1 GiB) | Same read-write mapping; default 2 GiB (`-m`), rounded to 2 MiB |
| Image metadata | `META` (64 GiB) | Private read-only file mapping (`MADV_HUGEPAGE`), 2 MiB aligned |
| Image layers | `LAYERS` (65 GiB) | Private read-only file mappings (`MADV_HUGEPAGE`), each 2 MiB aligned |

### Host mappings and KVM slots

`Memory::new` creates two host mappings and registers two KVM memory slots (re-registered on `VmState::resume`):

1. **Read-write slot**: covers the kernel's first GiB and guest RAM together.
2. **Read-only slot** (`KVM_MEM_READONLY`): spans from `META` to the end of the image layers. The range is reserved `PROT_NONE`, with each image file mapped private and read-only at a 2 MiB boundary. Unmapped gaps stay `PROT_NONE`—accessing them triggers `EFAULT` from `KVM_RUN` and ends the VM as `Exit::Violation` (host memory exhaustion also surfaces as `EFAULT`).

Using two slots rather than one per layer avoids per-slot registration overhead (tens of microseconds per slot, growing with slot size—especially on host kernels with KVMGT enabled).

Image files are mapped with `MADV_HUGEPAGE` so KVM can map page-cache folios in 2 MiB pages when host, guest, and file offsets align modulo 2 MiB ([memory.md](memory.md), "The image's frames"). On CPUs with `kvm.nx_huge_pages=Y` (the iTLB multihit mitigation), KVM splits executable 2 MiB mappings back to 4 KiB pages while keeping data mappings at 2 MiB. Pages load on first touch and are shared across VMs via the host page cache; any guest write to the read-only image slot triggers an `MmioWrite` exit and ends the VM.

### Boot page tables and startup

The kernel binary embeds static boot page tables at `BOOT_PAGE_TABLES` (`paging::boot_tables`), so the VMM writes no page tables and VMs share them read-only. They map:

- The kernel's first GiB at `KERNEL_VIRT` (top 2 GiB of virtual address space).
- The first 512 GiB of guest physical memory at `DIRECT_MAP` using 1 GiB global pages (`CR4.PGE`), keeping kernel translations in the TLB across process switches.

Every process copies the upper half of these tables; the lower half belongs to user space.

`create_vcpu` sets `CR3`, `EFER.SCE`, `STAR`, `SFMASK`, `CR4` (including `CR4.TSD`, which makes user-mode `rdtsc`/`rdtscp` fault for virtual-time emulation), and `XCR0`, then enters 64-bit mode at the kernel entry point. `kmain` (`main.rs`) installs the GDT, TSS, IDT, and `LSTAR` via `arch.rs`, reads the boot block, initializes frames, the file tree, CONTROL's channel, and PID 1's fds (the channels), and execs our init (`/pbox-init`) as PID 1, which starts the command `CONTROL`'s first message names.

## A panic's report

When the kernel panics (`hlt` with `KERNEL_PANIC`), triggers `Exit::Violation`, or hits a host error (such as replay divergence), `pbox` prints a diagnostic summary to stderr via `trace::report`:

- The vCPU registers.
- The kernel function containing `rip` (resolved from symbols embedded in `pbox`, or `?` if outside).
- The top word on the stack and its symbol (a return address for frameless functions).

The panic message itself (with file and line) is printed to the kernel console (`--console`). Release kernels omit frame pointers to save guest instructions, so `trace::report` does not unwind the stack.

For a one-off stack trace on a branch, add a stack walk to `trace::report`, rebuild with frame pointers enabled, replay the failing journal, and symbolize the frames with `llvm-addr2line`:

```bash
CARGO_TARGET_X86_64_UNKNOWN_NONE_RUSTFLAGS="-Cforce-frame-pointers=yes -Crelocation-model=static -Ctarget-feature=+popcnt,+lzcnt,+bmi1,+bmi2,+movbe" \
  cargo build-pbox
```

Note that this variable, like plain `RUSTFLAGS`, replaces the bare-metal flags in `.cargo/config.toml`, so it repeats the ones the kernel needs. The built kernel ELF is located under the target directory at `x86_64-unknown-none/release/build/picobox-kernel/*/artifact/bin/picobox_kernel`.
