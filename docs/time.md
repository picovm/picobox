# Time and randomness

Time inside the VM is virtual so runs repeat identically. Real timestamps enter only where needed—such as TLS certificates and signed package lists—alongside network responses and stdin, and are journaled with them so replays see the exact same clock. Randomness comes from a deterministic PRNG initialized from a fixed state. For the design rationale and trade-offs, see [design.md](design.md).

## How time works

### Monotonic (boot) clocks

`CLOCK_MONOTONIC` and the other boot clocks (and the CPU-time clocks, since CPU time isn't counted) are backed by a virtual counter that advances by 10 µs (`time::CHARGE`) when each syscall finishes and on every emulated `rdtsc` or `rdtscp`. Nothing inside a syscall advances the counter but a host wait (a `POLL` that finds a channel ready lets the time the host waited pass, a few microseconds for a non-blocking one); a syscall that blocks and retries is charged once when it completes, so a program's clock does not depend on wake-up mechanics.

- **Syscalls vs. pure compute:** syscall loops (such as polling with zero-timeout `select`) advance virtual time deterministically, letting sleeping threads wake and allowing work to race against timers as on Linux. Pure CPU loops without syscalls or `rdtsc` take zero virtual time, and in-guest timers never fire during them. There is no vDSO, so `libc` always enters the kernel for clock reads.
- **`sched_yield`:** yielding when no other thread is runnable advances time by up to 1 ms (`sched::YIELD_WAIT`, capped at the soonest deadline) while polling any pending host sockets ([processes.md](processes.md)), giving external network responses time to arrive.
- **Clock resolution:** `clock_getres` reports 1 ns resolution for every clock id Linux has (an id it lacks is `EINVAL`; runtimes like Python's `asyncio` fire every timer due within the reported resolution).
- **Sleeps and timeouts:** `nanosleep`, `clock_nanosleep`, and timed waits yield to other runnable threads. When no thread can run, the counter jumps directly to the earliest deadline—unless waiting on a host socket, which waits in real time and advances the counter by the elapsed duration. Waits of 292 years or more (such as `sleep infinity`) have no deadline and block indefinitely without jumping time.

### Wall clock (`CLOCK_REALTIME`)

`CLOCK_REALTIME` is the monotonic counter plus a virtual boot timestamp (`time::Clock`).

The boot timestamp starts at the OCI image's `created` field (passed via the boot block), clamped to at least `2026-01-01` (also used if `created` is missing, unreadable, or past year 2554). This guarantees no image file has a future mtime and offline runs repeat identically.

Real wall-clock time enters through `Response::time` on hypercall responses that deliver external input:

- **`POLL` with ready channels:** carries the host's current time, and its result, the nanoseconds the host waited, passes on `CLOCK_MONOTONIC` too, so the two clocks stay apart by what they were. A `POLL` that times out (or a non-blocking poll that finds nothing ready) carries `0`, advances virtual time by exactly its timeout, and logs only its channel count in the journal ([journals.md](journals.md)).
- **Network reads and accepts:** `RECV` returning bytes or EOF, and `ACCEPT` returning a new connection.
- **Stdin and commands (`CONTROL`):** `RECV` on `CONTROL` (from `pbox run -i` or `pbox exec` in a live environment) carries the host's time, so the wall clock advances across agent steps as real time passes—keeping file mtimes, `date`, and Python bytecode caches consistent with Docker.
- **Non-input responses:** `DIAL`, `SEND`, `HANGUP`, `-errno` results, and test hosts without real time carry `0`.

Whenever a response carries a host timestamp ahead of the guest's wall clock, the virtual boot timestamp steps forward (never backward) to match it. Even a blocking `connect` (whose `DIAL` returns `0`) subsequently waits in `POLL`, so the first DNS exchange updates the wall clock before TLS certificates, signed package lists, or API tokens are validated.

Stepping the wall clock leaves `CLOCK_MONOTONIC` untouched, so active timeouts and durations are unaffected (matching NTP stepping a Linux clock at boot). Between commands in a live environment, however, the guest waits in `POLL` in real time, so both monotonic and wall clocks advance ([environments.md](environments.md)).

## Randomness

Every entropy source available to guest programs produces the same sequence for the same inputs:

- **`getrandom`, `/dev/random`, and `/dev/urandom`:** backed by a seeded `xorshift64` stream (`pseudo::random`) generating 8 bytes per step (unused trailing bytes from the final step of a call are discarded). Writing to `/dev/random` or `/dev/urandom` mixes each byte into the state (XORing it in and multiplying by the golden ratio, replacing a zero state with `1`), so a program can deterministically reseed the stream.
- **`AT_RANDOM`:** draws the next 16 bytes from the same stream for each launched program (used by `glibc` for stack canaries and pointer guards).
- **`rdtsc` and `rdtscp`:** return virtual time plus seeded jitter from a separate PRNG (`time::tsc`), isolated so clock reads do not perturb `getrandom` and writes to `/dev/urandom` do not affect `rdtsc`. The jitter stays under the 10 µs per-read increment, keeping `rdtsc` strictly increasing. This satisfies libraries like `aws-lc` that seed from `rdtsc` timing jitter when `RDRAND` is unavailable and abort if successive deltas are constant or repeating.
- **Hardware RNG and ASLR:** `RDRAND` and `RDSEED` are omitted from the fixed `CPUID` ([vmm.md](vmm.md)), and address space layout randomization is disabled.

### Reseeding branches

Because every run—and every branch from a shared parent—starts with the same RNG state, identical branches make identical random choices unless their inputs differ. To give each branch its own random stream, write a distinct seed to `/dev/urandom`:

```bash
pbox exec <copy> sh -c 'echo N > /dev/urandom'
```
