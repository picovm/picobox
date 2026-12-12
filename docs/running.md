# Running: `wl run`, live environments, and fork

`wl` runs images as `docker run` does, keeps environments alive for
harnesses as `docker run -d` and `docker exec` do, and copies a live
environment, copy-on-write, between two commands.

## Running an image

`wl run` starts an image as `docker run` would: its config (read from
the data directory by `store::config`; the kernel never sees it) gives
the entrypoint and command, which `--entrypoint` and the command line
override, RAM (2 GiB, or `-m` as `512m` or `8g`; files are not in it), the environment (with
Docker's default `PATH` and `HOME` when missing), and the working
directory, which the boot block passes to the kernel (created if
missing). Destroying a VM takes about 10 ms (KVM waits for RCU grace
periods), so `wl run` exits first: a child inherits the VM and tears it
down once `wl` is gone. The child shares `wl`'s memory (`CLONE_VM`; a
fork copied guest RAM's page tables, 2 ms), and `wl` closes its stdio
before making it, so a harness reading the output until it closes
doesn't wait out the teardown (`busybox echo` takes 5 ms end to end).

## Live environments (`crates/host/src/env.rs`)

Agent harnesses start a container and run many commands in it, as
`docker run -d` and `docker exec` do, so `wl` takes the same arguments
(`run -d --name -w --rm`, `exec -w -e`, `stop`, `rm -f`). `wl run -d`
forks a process that boots the VM, listens on `run/<id>.sock` in the
data directory, and serves the environment (`host::env::serve`); `wl`
prints the id once the VM is up. The child lets go of the terminal at
once, since harnesses read `docker run -d`'s output until it closes
(with `--log`, the kernel's log goes to `run/<id>.log` beside it).

The kernel knows nothing of this: the VM's program is a small POSIX `sh`
script, the command server, which starts the environment's own command
in the background (its output dropped, as `docker run -d` keeps it out of
`exec`'s) and then reads commands on its stdin and runs each in a subshell
with stdin empty and stderr merged into stdout (what mini-swe-agent and
SWE-bench's evaluator read). A command comes as lines (the directory, the
argument count, the arguments, with `\` and newline escaped, which the
script undoes only in those that have a `\`: undoing takes a command
substitution, a fork, and it was a third of a step); after its output
the script prints a random per-environment nonce and the exit code,
which the host strips. The client side is one, `host::env::Env`
(`start`, `open`, `exec`, `fork`, `stop`: a request on the socket each,
but `start`, which runs `wl run -d`): `wl exec`, `wl fork`, and `wl stop`
are it, from the command line. `exec` sends a command and gets its output
in chunks, then its exit code (`wl exec`'s own); `wl exec -e` runs the
command under `env`. `python/worldline.py` mirrors it for trainers and
harnesses in Python (the same names, `open` being `Env(id)`; stopping
runs `wl stop`, for its fallback below), and a step costs 0.31 ms (`true` in busybox) where a
`wl exec` process costs 1.65. So a command is the VM's stdin
and its output the VM's output: `--record` journals an environment like
any run, and `wl replay` replays it with no server at all.

The environment lives until `wl stop`, whatever its own command does, as
E2B's and Modal's sandboxes do: under docker a container ends with its
main process, so harnesses give it one that waits (`sleep 2h`, `tail -f
/dev/null`). We accept that and run it, but need none: `wl run -d
python:3-slim` is enough, the image's `python3` exiting at once.

Commands run one at a time, in arrival order. While the server waits for
the next one, the whole VM waits (a read of stdin is a call to the
host), so nothing in the background runs between commands and the
monotonic clock doesn't move, but the wall clock catches up to the
host's time when the next command arrives (`time.md`); a command a
client gave up on (a harness's timeout) runs to its end, its output
dropped, and the commands after it wait. One that never ends (a server,
a loop) would hold the environment, so `wl stop` gives an environment a
second to take its request and then kills its process (the socket's
owner, from `SO_PEERCRED`; the serving process binds it, not the `wl run
-d` that exits once it is up): a harness that times out a step can
always stop the environment and start another. Ending just the command
would need the host to signal the guest while it runs, which the
boundary has no way to do: only the guest makes requests.

## Fork (`Vm::fork`, `wl fork`)

`wl fork <id>` copies a live environment between commands: the copy is a
new environment, with a new id and socket, in the state the original was
in, and the two go on apart. The environment pauses at the server's read
of its next command (its `Server` answers the read with `Interrupted`), and
`Vm::fork` (in `serve`) forks the host process: the copy's guest RAM is
the host's copy-on-write copy, so forking copies nothing, and a page is
copied when either side writes it. KVM keeps a VM to the process that made it, so the
copy makes its own KVM VM over that RAM and a vCPU in the original's
state: registers, segment and control registers, the `xsave` area, XCR0,
and the syscall MSRs. They are read after one more `KVM_RUN` with
`immediate_exit`, which completes the read's MMIO write first.

What lives outside the VM is the copy's to sort out. Host sockets stay
the original's, since a connection can't be in two places: the copy's
`Net` answers `ECONNRESET` for them, and a wait finds them ready at once.
This is decided (2026-10-20), and it is what every
other fork or snapshot system does (Firecracker, E2B, and Modal drop
connections; DMTCP checkpoints both ends; related work): a program
that wants the network again reconnects, so a branch point should sit
between commands, not inside a download.
The journal (with `--record`) is copied as it stands to `<file>.<id>`,
which the copy goes on writing (and a fork of the copy copies that), so
each branch's journal replays it from the start; a journal is written a
record at a time, so the copy has all of it.

Costs (the benchmarks):
the original's `fork` takes 0.3 ms, to 0.7 ms with 256 MB of guest memory
in use (the host copies page tables; guest RAM is in 2 MiB pages, so
they are few), and the copy is ready 0.8 ms after (a new KVM VM and
vCPU). The price comes after: the first write to a shared page copies it,
4 KiB at a time, about 6.5 µs each with the exits, in the original as in
the copy. Writing 16 MB takes 9 ms before a fork and 63 ms after, and
leaves each side with about 33 MB of its own; reading costs nothing
extra. So a copy costs what it writes, and an original that only serves
as a template, never run again, costs nothing.
