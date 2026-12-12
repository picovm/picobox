# Design

How the code works today. The README has the goals and the reasoning
behind them; the rest is left for later. Keep this in step with the code:
change it in the same commit.

## The boundary

The VMM (`crates/vmm`) is the security boundary; the guest kernel
(`crates/kernel`) is not. The kernel trusts the program: syscall pointers
are not checked, and the program could take over the kernel. That is safe
for the host, but a program that took over the kernel could break
determinism, e.g. by reading the real time stamp counter.

Before the guest starts, the host gives it the kernel binary, the boot
block (the image's length, flags, argv, envp, and cwd), and the image. The image is the only host
data the guest reads, by design: no host mounts or shared directories. A
program's files are the image plus what it writes, all in guest memory, so
nothing on the host changes under it and a fork of the VM forks its files.
At run time the guest writes output, kernel messages, and its exit, reads
stdin (only with `wl run -i`), and uses the network.
That is the VMM's whole interface: five MMIO registers (`crates/abi`),
with data passed in `IO_BUF` (64 KiB of guest RAM), so each request is one
VM exit:

| Register | Meaning |
|---|---|
| `CONSOLE` | output: the u64 written is how much of `IO_BUF` to print |
| `LOG` | kernel messages, the same way; `wl` shows them on stderr only with `WL_LOG=1`, so a program's output is its own, as under docker |
| `READ` | read stdin: at most the u64 written; the VMM puts the count (u64, 0 at the end) and the bytes in `IO_BUF` |
| `NET` | a network request (connect, send, receive, shut down, close, wait) of the u64 written bytes in `IO_BUF`; the VMM puts the answer there, with the host's time |
| `EXIT` | the VM is done: the u64 written is the program's exit code, or 256 if the kernel panicked (after logging why; `wl` then exits 255) |

Any other exit (another address, port I/O, a read) ends the VM with an
error. The VMM's state is one struct, `Vm` (`crates/vmm/src/lib.rs`): the
vCPU, the KVM VM, guest RAM, and the image it maps; everything else (the
file tree, processes, time, even `IO_BUF`) is in guest RAM, but for the
host sockets of a run with the network (`Net`, which the `Host` holds).
`Vm::run` turns the exits into calls on a `Host` (console, log, read,
net): the terminal for `wl run`, a buffer in tests, a journal wrapping
either. A `Host` can pause the VM at a read of stdin (`Exit::Paused`);
`run` resumes it with the read, and `Vm::fork` copies it. CPUID is the host's, minus RDRAND, RDSEED, the hypervisor bit,
and KVM's paravirtual leaves (on AMD, RDRAND still works; see the README's risks). As on Linux,
the kernel enables the extended state the CPU has (`CR4.OSXSAVE`; XCR0:
x87, SSE, AVX, AVX-512), so programs can use AVX and read XCR0 with
`xgetbv`, which numpy does at start-up.

## Memory map and boot

Guest physical memory (`crates/abi`): RAM (1 GiB, of which the host
allocates only what is touched, but KVM's bookkeeping for the memory slot
grows with its size: 4 GiB adds 1 ms to every start; in 2 MiB host pages where possible:
memory-heavy programs run 10-20% faster, for about 18 MiB more host memory
per VM) at 0, MMIO at 256 GiB and the image at 384 GiB, out of RAM's way
(the image is a read-only memory slot: the VMM gets the image file
mapped, so its pages load on first touch and VMs share them in the host's
page cache). The VMM writes boot page tables at `PAGE_TABLES` that map the
kernel at `KERNEL_VIRT` (the top 2 GiB) and all physical memory at
`DIRECT_MAP`, and starts the vCPU in 64-bit mode at the kernel's entry.
The lower half of every address space belongs to the program.

The kernel (`main.rs`) installs its GDT, TSS, and IDT, enables `syscall`,
sets up the heap, physical frames, the file tree, pid 1, and runs the
command from the boot block. `CR4.TSD` makes `rdtsc` and `rdtscp` fault
in user mode; the kernel emulates them from virtual time.

## Physical memory (`frame.rs`)

The host backs guest RAM with 2 MiB pages and zeroes each the first time
it is touched, so the layout keeps a run's memory together. The first
2 MiB hold the boot page tables, the kernel and its stack, the boot block,
and `IO_BUF`; the kernel gets 512 KiB, which the VMM checks at compile
time (an unoptimized kernel would outgrow it, so debug builds compile it
with `opt-level = 1`). The rest is one pool: the kernel heap
(`linked_list_allocator`, which carves allocations from the bottom; a
buddy allocator writes into every half it splits), holding the file tree
and written file data, grows up from 2 MiB, 2 MiB at a time, and page
frames are handed out from the top of RAM down; RAM runs out (a panic)
when they meet, whatever the mix. Never used frames need no zeroing, and
freed ones are reused first, so the same run gets the same addresses;
they carry a reference count, since fork shares them. The image's pages
are mapped in place and never counted. `busybox true` touches 3 of the host's 2 MiB pages.

## Virtual memory (`mm.rs`, `arch/paging.rs`)

A process's address space (`Space`) is its page table plus a sorted `Vec`
of VMAs: a range, its protection, and optionally a file and offset (for
`mmap` of a file), which is a snapshot of the file: nothing else writes it
meanwhile, we assume. A writable `MAP_SHARED` file mapping copies its
touched pages back into the file when it is unmapped (`munmap`, exit,
exec), which is enough for Go's linker, which writes its output that way;
a `read` before then sees the old data, and a forked child's copy is
private. Pages are allocated on first touch, in the page fault
handler:

- anonymous: a zeroed frame;
- a file page whose data in the image is a whole, page-aligned page: the
  image's own frame, mapped read-only (a write copies it);
- any other file page: a copy of the data (the tail past the end of the
  file reads as zero).

`fork` shares every mapped page, read-only in both processes; a write fault
on a shared page copies it, or just makes it writable if no one else maps
it any more (copy-on-write). `mmap` places mappings top-down below an 8 MiB
stack that ends at `0x7fff_ffff_f000` (or at a fixed address); `munmap`,
`mprotect`, and `brk` split VMAs; `mremap` shrinks a mapping, grows it in
place, or moves its page table entries to a new range. Unmapping walks the page tables and skips
missing ones; exit and exec free the page tables too.

Layout: a program linked at a fixed address lives there; a
position-independent one at `0x5555_5555_4000`, as Linux does without
address randomization, with its brk heap after it; its ELF interpreter
wherever `mmap` puts it.

## Processes and threads (`proc.rs`, `arch/trap.rs`)

One vCPU and cooperative scheduling: a thread runs until a syscall blocks
or it exits. A blocking syscall (a read of an empty pipe, `wait4`, `poll`
with nothing ready, a futex wait, a sleep) doesn't wait inside the kernel:
it rewinds the program's instruction pointer to its `syscall` instruction
and marks the thread blocked; when the thread runs again, it simply
retries (a thread woken from a futex, or a sleep that timed out, returns
the result it was given instead; a poll that timed out retries once more
without waiting, so it reports what is ready by then, and select empties
its sets). So there are no kernel threads and one kernel stack
serves all. Which blocked threads are worth retrying comes from an event
count, bumped whenever a pipe or an eventfd is written, a pipe is closed,
a thread or process exits, a socket becomes ready, or a connection waits
to be accepted. Waits with a timeout end when virtual time
reaches it (a retried wait keeps its first deadline). When no thread can
run and a program waits for a socket, the VMM waits for the network, up
to the earliest timeout, and time moves as far as that took; otherwise
time jumps to the earliest timeout, and with none it is a deadlock and the
kernel panics. A thread that yields (`sched_yield`) while no other can run
counts as waiting too, until something happens: time jumps to the
earliest timeout, so a thread spinning on `sched_yield` until a sleeper
wakes doesn't spin forever; it only looks at the network, without
waiting, since what it waits for may be no socket. (A thread woken by a
ready socket runs: it is not yielding, though no other thread can run.)

A process is a group of threads (its pid is its first thread's tid)
sharing an address space and fd table. An address space has an id and a
count of the processes using it (more than one after a `CLONE_VM` clone,
i.e. vfork); a thread names its space by id, and the last process to exit
or exec frees it. The running thread's space and fd table live in `mm` and
`file`; `mm` parks the other spaces, and `proc` the other processes' fd
tables. The syscall entry saves all
of a thread's registers (`TrapFrame`); with the FPU, SSE, and AVX state
(saved by `xsave`) and the TLS pointer (`Cpu`), that is all of its CPU
state. After each syscall, if
the current thread can't go on (blocked, exited, a vfork parent, or it
yielded), the next one that can runs, in round-robin order; switching to
another process swaps the address space and fd table too.

`fork` creates a process with a copy of the memory; `vfork` and
`posix_spawn` (`CLONE_VM`) one sharing it, as in Linux, so the child's
writes (glibc's report of a failed exec) reach the parent, which waits
until the child execs or exits; `clone` with `CLONE_VM | CLONE_THREAD` creates a thread.
`futex` wait and wake work per process; a thread's exit zeroes and wakes
its `CLONE_CHILD_CLEARTID` word (pthread_join), and the last thread's exit
ends the process; `exit_group` ends them all. `execve` replaces the
program after checking it can (errors leave the old one), ends the other
threads, and closes fds marked close-on-exec. An exited process stays a
zombie for `wait4`; when pid 1 exits, the VM does, as a container does
with its main process. `setsid` returns the pid (there is one session).
There are no signals yet (`sigaltstack` and `tgkill` are accepted), and a
fault in a program panics the kernel.

## Files (`fs.rs`, `file.rs`, `fd.rs`)

One in-memory tree that starts as the image and fills in lazily: a
directory's entries are read from the image the first time it is used, and
a file's data points into the image until its first write copies it into
the heap. Deleting removes the node, so there is no overlay and no
whiteouts; a hard link is a second name for the same node, which counts
its names, and the tree, being guest memory, will fork with the VM. Inode
numbers are image entry indices (a hard link's are its first entry's),
then a counter; directory order is by
name, and `getdents64` resumes after the last name it returned, so
entries removed meanwhile (`rm -r` deleting as it reads) don't make it
skip others. `/dev/null`, `/dev/zero`, `/dev/random`, and `/dev/urandom` (`getrandom`'s
bytes, the same every run) are added at boot.

The tree is `fs.rs`; open files and their syscalls are `file.rs`, and each
process's fd table and working directory `fd.rs`. Open files are shared by
`dup` and `fork`, offset included, as in Linux; each fd also has a
close-on-exec flag. fd 0 is `/dev/null`, or with
`wl run -i` a pipe whose reads ask the VMM (`READ`); the whole VM waits for
the answer, so nothing runs meanwhile and the run doesn't depend on when
input comes (poll says it is always readable). 1 and 2 share the console,
which looks like a pipe, as under `docker run` without `-t`.
`readv` and `writev` take the buffers in turn and stop at a short
transfer, as Linux does: a socket takes what it can, and the program
writes the rest. Pipes have unbounded buffers, so writers never block, and writing with no
readers left is `EPIPE` (no `SIGPIPE` yet); a read blocks while the pipe
is empty and has writers (or fails with `EAGAIN` with `O_NONBLOCK`, set at
open, by `fcntl`, or by `ioctl(FIONBIO)`). `ioctl` says nothing is a
terminal. A `socketpair` (Unix, stream) is two pipes, one each way: an end
(a `Stream`) reads one buffer and writes the other, where a pipe's read
end has only the first and its write end only the second. Some answers are fixed: `flock` and `fcntl`'s record
locks always succeed (one environment, few contenders; `F_GETLK` finds
nothing in the way), `statfs` describes a tmpfs, `fallocate` is
unsupported (callers fall back), and `utimensat` only checks that the file
exists (a file's time is its creation's). `chown` and `chmod` change the
node as for root, with no permission checks (none are made anywhere,
but on changing ids). A thread has a user and a group id, each real,
effective, and saved, and supplementary groups (root at first, copied by
`clone`); the set*id calls follow Linux's rules, so a process that drops
root can switch back only while an id it kept is 0 (apt drops to `_apt`
and checks that it can't). Files are still created as root. `/proc/self/exe` is a symlink to the running
program's file, the only file in `/proc` so far.

`poll.rs` has readiness: a pipe's or socketpair's end is readable with
data or no writers left and writable with readers left, an eventfd (a
counter) readable with a count, an internet socket as the network section
says, everything else always. `ppoll`, `poll` (x86-64's, with a timeout
in ms), `pselect6`, `select` (x86-64's, with a timeval; neither writes back
the time left), and `epoll_pwait` report it, and wait (blocking, with a timeout in
virtual time) when nothing is ready; epoll's `EPOLLET` entries report only
what became ready since their last report, and `EPOLLONESHOT` ones report
once.

## Programs (`exec.rs`)

`exec` finds the program (on `PATH` for the boot command), follows a `#!`
line to its interpreter, and loads the ELF file: each segment is mapped
from the file with its protections, like `mmap` (pages load on first touch,
in place when they are whole image pages), with the rest of its last file
page zeroed when `.bss` starts there; segments sharing a page are not
supported. If it names an interpreter (`PT_INTERP`, the image's own
`ld.so`), that is loaded too and runs first, doing the dynamic linking with
ordinary syscalls. The initial stack has argv, envp, and an
auxv (`AT_PHDR`, `AT_BASE`, `AT_ENTRY`, `AT_RANDOM`, ...).

## Syscalls (`main.rs`, `sys.rs`)

`handle_syscall` dispatches on the number; x86-64's older calls (`open`,
`stat`, `fork`, `pipe`, ...) are rows of the same table, calling the newer
calls' handlers. A syscall returns a value or an errno, or `BLOCK`.
Each one is real, a fixed answer (`uname`, `prlimit64`), a no-op
(`madvise`, `fsync`), or the error Linux would give in our situation
(`rseq`; `socket` without the network; the `*xattr` calls, as on a file
system without extended attributes) when programs cope with it.
Anything else returns `ENOSYS` and logs it, once per syscall (programs
often try one and fall back, as glibc does from `clone3` to `clone`).
Numbers, errno values, and structs come from `linux-raw-sys`.

## Time and randomness (`time.rs`, `sys.rs`)

Time inside the VM is virtual, so runs repeat; real time enters only
through the network, the one place it matters.

Time since boot (`CLOCK_MONOTONIC` and the other boot clocks) is a
counter that advances 1 µs per read (`clock_gettime`, `gettimeofday`,
`time`, emulated `rdtsc`, a new file's mtime), so loops waiting for time
to pass still end. Sleeping (`nanosleep`, `clock_nanosleep`) and every
wait with a timeout let other threads run, and when none can, the
counter jumps to the earliest deadline: waits take no real time.

The wall clock (`CLOCK_REALTIME`) is that counter plus an offset. It
starts at the image's creation (its config's `created`, but not before
2026-01-01; the boot block carries it), so no file in the image is from
the future and a run with no network repeats exactly. Every network
answer carries the host's time, and the offset moves forward (never
back) to it. What comes from outside has real dates (TLS certificates'
validity, signed package lists, tokens, servers checking our clock), and
by the time any of it is checked, the first DNS answer has set the clock.
Those answers are journaled, so a replay sees the same times. Only the
wall clock steps; the boot clocks don't, so timeouts and durations in
progress are untouched (as when NTP sets a Linux clock at boot).

CPU time is not counted: a loop that never reads the clock or makes a
syscall takes no time. There is no vDSO, so libc asks the kernel.
`getrandom` and `AT_RANDOM` give the same bytes every run.

## Running (`crates/wl/src/main.rs`)

`wl run` starts an image as `docker run` would: its config (read from
`data/oci` by `store::config`; the kernel never sees it) gives the
entrypoint and command, which `--entrypoint` and the command line
override, the environment (with Docker's default `PATH` and `HOME` when
missing), and the working directory, which the boot block passes to the
kernel (created if missing). Destroying a VM takes about 10 ms (KVM waits
for RCU grace periods), so `wl run` exits first: a child inherits the VM
and tears it down once `wl` is gone (`busybox echo` takes 5 ms end to
end).

## Images (`crates/image`, `crates/wl/src/{store,import}.rs`)

`wl pull` fetches an image with skopeo into one shared OCI layout in
`data/oci`, and flattens it into our read-only format in `data/images`:
a file tree whose directories' children are sorted (lookup is a binary
search) and whose larger files' data is page-aligned (so it can be mapped
in place). The format is described in `crates/image/src/lib.rs`.

## Network (`net.rs`, `crates/vmm/src/net.rs`)

Internet sockets go to the VMM at the socket level, as gVisor's host
network and libkrun's TSI do: the VMM makes the calls on host sockets, so
the host's TCP/IP does the protocol, and there is no network stack in the
guest and no network card. `wl` gives every run the network, as Docker
gives a container by default; each guest socket has a host socket; the VMM's connect blocks (the whole VM waits), and its sends and
receives don't. A send can name an address and a receive reports the
sender, so UDP works connected or not; `sendmmsg` and `recvmsg` (the
resolvers' calls) are `sendto` and `recvfrom` over iovecs. The kernel
keeps what programs see: the fd, the addresses, and readiness: poll and
epoll ask the VMM (a wait with no time to wait), and what a program found
not ready (a poll, or a receive or send that would block) is what the VMM
waits for when no thread can run. Options are accepted and ignored.
A VMM without the network (`Net::default()`, in tests and replays)
opens no host socket, whatever the kernel asks (a program could take over
the kernel, so the kernel can't be what decides), and the kernel's socket
then reaches only the guest's own loopback.

Loopback stays in the guest, as a container's
own localhost does: binding is to a loopback address or any address (port
0 picks one from 32768), `listen` makes a queue, and a connect to that
port at 127.0.0.1, ::1, or any address puts a connection in it: two
pipes, one each way (`Stream`), the same as a socketpair. With nothing
listening there, the connect goes to the VMM, which refuses it
(`ECONNREFUSED`); a VMM without the network refuses it too, and other
addresses are `ENETUNREACH`. The kernel puts an `/etc/hosts` naming localhost in place
of the image's at boot, as Docker does, so `localhost` resolves.

The VMM is the boundary, so it decides where the guest may go: the
internet only. Loopback and unspecified addresses answer
`ECONNREFUSED`, as a container's own localhost does with nothing
listening, and link-local (cloud metadata at 169.254.169.254), private,
and shared (CGNAT) addresses `ENETUNREACH`. Every connect and every send
naming an address is checked.
(`Net::new`'s `host` lets a test's guest reach a server on the host's
loopback.)

DNS is the program's own (libc reads `/etc/resolv.conf` and asks over
UDP), so it needs only that file: the kernel puts one in place of the
image's at boot, naming Docker's fallback resolvers, Google's 8.8.8.8 and
8.8.4.4. Docker copies the host's instead, but those are often private
addresses (a cloud network's resolver), which the policy would have to
let through; public ones need no exception, and every run, wherever
recorded, has the same file.

Open connections are host state, outside the VM: they won't survive a
fork of the VM, and a replay never opens them (the journal answers).

## Journals (`crates/wl/src/journal.rs`)

A journal holds what a run took in, no more: `wl run --record FILE`
writes a JSON header line with what ran (the image's manifest digest, the
command, environment, and directory as resolved from its config, whether
it had stdin, and the wall clock at boot), then a record per read of
stdin (`I`) and per network answer (`N`), each a tag, a u32 length, and
the bytes, and at the end `E`, the exit (u16; 256 for a kernel panic),
and a hash (u64, FNV-1a) of all the run sent out: its output and network
requests, each tagged with its length. It wraps the `Host`, so it sees
exactly what crosses the boundary, but for kernel messages (`LOG`),
which it neither keeps nor hashes. Output is not kept: the guest is
deterministic, so the replay makes it again. A run with no input records
only its header and end, some 400 bytes however much it prints.

`wl replay FILE` boots the same image and command at the same time,
answers reads and network requests from the journal in order (so it runs
offline), and checks the exit and the hash: any difference (another
kernel, a changed image, a bug) fails the replay. A different kind of
request (a read where the journal has a network answer) fails it at once;
other differences, at the end.

## Live environments (`crates/wl/src/env.rs`)

Agent harnesses start a container and run many commands in it, as
`docker run -d` and `docker exec` do, so `wl` takes the same arguments
(`run -d --name -w --rm`, `exec -w -e`, `stop`, `rm -f`). `wl run -d`
forks a process that boots the VM and listens on `data/run/<id>.sock`,
and prints the id once the VM is up; the child lets go of the terminal at
once, since harnesses read `docker run -d`'s output until it closes (with
`WL_LOG=1`, the kernel's messages go to `data/run/<id>.log`).

The kernel knows nothing of this: the VM's program is a small POSIX `sh`
script, the command server, which starts the environment's own command
in the background (its output dropped, as `docker run -d` keeps it out of
`exec`'s) and then reads commands on its stdin and runs each in a subshell
with stdin empty and stderr merged into stdout (what mini-swe-agent and
SWE-bench's evaluator read). A command comes as lines (the directory, the
argument count, the arguments, with `\` and newline escaped); after its
output the script prints a random per-environment nonce and the exit
code, which the host strips. `wl exec` sends a command over the socket
and gets its output in chunks, then its exit code, which becomes its
own; `-e` runs the command under `env`. So a command is the VM's stdin
and its output the VM's output: `--record` journals an environment like
any run, and `wl replay` replays it with no server at all.

The environment lives until `wl stop`, whatever its own command does, as
E2B's and Modal's sandboxes do: under docker a container ends with its
main process, so harnesses give it one that waits (`sleep 2h`, `tail -f
/dev/null`). We accept that and run it, but need none: `wl run -d
python:3-slim` is enough, the image's `python3` exiting at once.

Commands run one at a time, in arrival order. While the server waits for
the next one, the whole VM waits (a read of stdin is a call to the host),
so nothing in the background runs between commands, and virtual time
doesn't pass; a command a client gave up on (a harness's timeout) runs
to its end, its output dropped.

## Fork (`Vm::fork`, `wl fork`)

`wl fork <id>` copies a live environment between commands: the copy is a
new environment, with a new id and socket, in the state the original was
in, and the two go on apart. The environment pauses at the server's read
of its next command (its `Env` answers the read with `Interrupted`), and
`Vm::fork` forks the host process: the copy's guest RAM is the host's
copy-on-write copy, so forking copies nothing, and a page is copied when
either side writes it. KVM keeps a VM to the process that made it, so the
copy makes its own KVM VM over that RAM and a vCPU in the original's
state: registers, segment and control registers, the `xsave` area, XCR0,
and the syscall MSRs. They are read after one more `KVM_RUN` with
`immediate_exit`, which completes the read's MMIO write first.

What lives outside the VM is the copy's to sort out. Host sockets stay
the original's, since a connection can't be in two places: the copy's
`Net` answers `ECONNRESET` for them, and a wait finds them ready at once.
The journal (with `--record`) is copied as it stands to `<file>.<id>`,
which the copy goes on writing, so each branch's journal replays it from
the start; a journal is written a record at a time, so the copy has all
of it.

Costs (`cargo test --release --test fork -- --ignored --nocapture`):
the original's `fork` takes 0.3 ms, to 0.7 ms with 256 MB of guest memory
in use (the host copies page tables; guest RAM is in 2 MiB pages, so
they are few), and the copy is ready 0.8 ms after (a new KVM VM and
vCPU). The price comes after: the first write to a shared page copies it,
4 KiB at a time, about 6.5 µs each with the exits, in the original as in
the copy. Writing 16 MB takes 9 ms before a fork and 63 ms after, and
leaves each side with about 33 MB of its own; reading costs nothing
extra. So a copy costs what it writes, and an original that only serves
as a template, never run again, costs nothing.

