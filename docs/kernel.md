# The kernel

`picobox-kernel` is a small Linux-compatible kernel, `no_std` Rust, that
runs unmodified Linux programs: it implements the syscalls real programs
use, as they use them, and nothing else. It trusts the program (it is not
the boundary: see `vmm.md`), which keeps it simple. Its files, in
`picobox-kernel/src`, each with its job and the document that explains it:

| File | Job | Document |
|---|---|---|
| `main.rs` | `kmain`, and the syscall dispatch: a table of contents by subsystem (the machine and time, memory, processes, files, the network, as below), each group naming its files; the CPU's exceptions as they come (`handle_exception`: a page fault, rdtsc's emulation, a program's fault as a signal); what every file shares (`OneCpu`, `Unchecked`, `Result` and its `Errno`); `hypercall.rs` first among its modules, so that every file has that file's macros, `log!` and `missing!` | here |
| **The machine** | depends on nothing above it but `main.rs`'s `OneCpu`, `Unchecked`, `Result` and `Errno`, but the clocks and where the CPU enters the kernel, `main.rs`'s entry points (below) | |
| `arch.rs` | the x86-64 CPU: its setup (GDT, TSS, IDT with Linux's selectors, `syscall`, FPU and AVX state), entering and leaving the kernel (syscalls, faults, the saved registers), the kernel's direct map (`phys`), and its `memcpy` and `memset`; a leaf, calling nothing of the kernel's but `main.rs`'s entry points | here, `processes.md` |
| `paging.rs` | page tables | `memory.md` |
| `frame.rs` | physical frames | `memory.md` |
| `heap.rs` | the kernel heap, in the kernel's first GiB | `memory.md` |
| `hypercall.rs` | the VMM as the kernel reaches it: the calls, output, the end, the log (`log!`, `missing!`; the VMM's channels from boot are sockets: `socket::boot_channel`, CONTROL's reads `inet::read_control`) | here, `vmm.md` |
| **Memory** | depends on the machine: frames, page tables, and the image's files (`fs.rs`) it maps; and reaches up for the current process's space (`process::mm_slot`) and an fd's file to map (`file::mappable`) | |
| `mm.rs` | a process's address space: VMAs, `mmap`, page faults, `brk` | `memory.md` |
| `user.rs` | the kernel's access to the program's memory (Linux's uaccess): what syscalls read and write at the addresses it passes, in place, a copy's fault at a bad address absorbed into the syscall's EFAULT | here |
| **Processes** | depends on memory and the machine, and on files for exec, a process's fds | |
| `task.rs` | threads and processes: clone, exec's part, exit, wait, ids of process and group, limits, usage, `prctl`, `arch_prctl`; whom a process acts as, its user and group ids | `processes.md` |
| `wait.rs` | where a thread is in its wait (`Run`, which only it reads or writes: whether a thread can run, a wait begun, ended, switched to, ended for a signal or by an exit), what it waits on (`Key`, `Waits`), blocking and waking (`BLOCK`, `would_block`, `wait_on`, `wait_until`, `wake`, `wake_some`), the waiters' hashed lists, futexes | `processes.md` |
| `sched.rs` | the run queue (`enqueue`), the scheduler and switching, sleeps, a due alarm's SIGALRM; the one CPU (`sched_getaffinity`, `sched_getparam`, `getcpu`); virtual time advanced when every thread waits | `processes.md`, `time.md` |
| `time.rs` | the clocks (virtual time since boot and the boot time; `clock_gettime`, `gettimeofday`, `time`; rdtsc's reading, `tsc`), `xorshift` and `GOLDEN` (the random generator's and the scheduler's hash's too), timeouts and deadlines read from the program, and the interval timers (`setitimer`, `alarm`: each process's alarm by pid, its caller passing the pid) | `time.md`, `processes.md` |
| `exec.rs` | starting a program: its ELF file and first stack, a set-user-ID program's ids; `execve` | here |
| `signal.rs` | signals | `processes.md` |
| **Files** | depends on processes (whose fds and cwd), memory (the program's buffers), and the machine | |
| `fs.rs` | the file tree over the image, and path lookup; the syscalls that change a file's names (`mkdir`, `link`, `rename`, ...) or metadata (`chmod`, `chown`, `utimensat`), and `readlink` | `files.md` |
| `pseudo.rs` | the kernel's own answers, with no storage behind them: the devices (`/dev`'s, named by our layer over the image's) and the random generator behind /dev/urandom, getrandom, and AT_RANDOM (Linux's random.c, on time.rs's `xorshift` and `GOLDEN`); `/proc`'s, every name made by the kernel at its lookup, /proc/self/maps' text from the address space (our layer has only /proc, /proc/self, and their constant files: cpuinfo, version, stat, net/dev and net/route, filesystems, and the mount table); and the system's, `uname` (canned bytes, `data/uname.bin`: its release and version are /proc/version's too, as a test checks) and `sysinfo` | `files.md`, `network.md` |
| `file.rs` | files' syscalls: open files (open, read, write, seek, `getdents64`, `splice`), and a file's metadata read (`stat`, `access`, `statfs`) | `files.md` |
| `fd.rs` | a process's fd table and working directory, `ioctl`, `fcntl` | `files.md` |
| `pipe.rs` | pipes, and the streams of sockets connected in the guest; `copy_front`, a read's copy out of a pipe's or stdin's bytes | `files.md` |
| `pty.rs` | pseudo-terminals: two pipes and a line discipline (tmux) | `files.md` |
| `poll.rs` | `poll`, `select`, `epoll`, `eventfd`, `inotify` | `files.md` |
| **The network** | depends on files (a socket is one, its streams pipes) and the hypercalls | |
| `socket.rs` | sockets: the socket syscalls, and sockets as files (send, receive, readiness), each by the socket's `State`; connections inside the guest (loopback, Unix stream and datagram sockets, socketpairs), and the route-netlink socket; `sendmsg` and `recvmsg` with control messages; socket addresses read and written back | `network.md` |
| `inet.rs` | sockets whose peer is outside, reached by connecting out through the VMM (`Inet`), and waiting for them | `network.md` |
| `netdev.rs` | the guest's network devices as programs ask about them: the route-netlink socket's canned answers (`route`, the dumps in `data/`), and the device ioctls (`device_ioctl`) | `network.md` |

The files are flat; a call into another file names it (`wait::wake`).
Imports, across the kernel, the VMM, the abi, the image, the CLI, and
Style: a type is imported by name (`use crate::fs::Vnode`); a function
is called through its module (`fs::lookup`), except a few small helpers
(`would_block`, `copy_front`, `xorshift`), a crate root's own
functions (abi's `read_head`), and the state
accessors (`process()`, `current()`, `files()`, `mm()`), which come in
by name; a glob brings a crate's constants, and its types with them
(`use picobox_abi::*`); and an inline path (`crate::fs::Vnode` written
in the code) only breaks a clash of two names. The code doesn't follow
it everywhere yet.

The lowest files (`arch.rs`, `paging.rs`, `frame.rs`, `heap.rs`, `hypercall.rs`)
call nothing above them but `main.rs`'s `OneCpu`, `Unchecked`, `Result` and `Errno`, except the clocks
(`time.rs`'s: a response's time moves them on, `hypercall::call`).
`arch.rs` calls none of the others: where the CPU enters the kernel it
hands a syscall to `main.rs`'s `handle_syscall` and an exception to its
`handle_exception`, which gives a page fault to `mm::page_fault` and a
program's fault to `signal::fault`, reads the faulting instruction
through `user.rs`, and answers rdtsc from the clocks. Threads
and processes (`TASKS`) are touched only in `task.rs`, `wait.rs`,
`sched.rs`, and `signal.rs`, the scheduler's (`SCHED`) only in `sched.rs`,
the waits' (`WAIT`) only in `wait.rs`;
the rest go through their functions.

Shared kernel state is a table and a number where a thing's identity
outlives its holders and something finds it by that identity (vnodes,
processes, channels), and a counted reference (`Rc`) where its life is
its holders (pipes, sockets, open file descriptions): there the count is
the meaning, and `Rc` already keeps it (an object table counting holds
by hand cost +181 lines). Existing types
move to the right side when their code is next rewritten, not for their
own sake.

Looked at from scratch and kept, so not
reopened without a new reason: blocking by rewinding and retrying the
syscall (SA_RESTART needs the rewind anyway; a kernel stack or a state
machine per blocked call adds an allocation or a second code shape to
every syscall); VMAs beside the page tables (Go's and V8's reservations
of hundreds of GB can't be pre-marked in page tables); Linux's signal
frame and ucontext (the layout is the interface, Go reads it); and a
program's memory borrowed in place by a syscall rather than copied in and
out (why hot paths don't allocate; its rule follows).

`Unchecked::get` hands out `&'static mut`, and `user::bytes` `&'static`
slices of the program's memory, on one rule the compiler doesn't check:
no such reference is held across a call that can reach the same state,
or across a copy to or from the program's memory (a fault there enters
the kernel again, at a good address or a bad one, and reads the
process's space: `mincore`, a read into the program's own mapping).
Two live `&mut` to the same state are undefined behavior even when
nothing goes wrong today; the places known to break it are in "Where state lives".
The program's slices may cover memory no mapping allows (below), though
Rust takes a reference to be readable: a load the compiler hoists faults
and is absorbed like any, so at worst a syscall is `EFAULT` where its
own code wouldn't have touched the bad bytes; NULL makes no slice. What
an absorbed fault changes, the compiler doesn't see (no call reaches
it), so the record of it is read behind a compiler barrier (`user::fenced_record`):
without one, clone3 read it before its arguments, and made a child from
zeros. The same barrier follows the store that starts absorbing
(`in_syscall`), so that no access moves before it and faults unabsorbed.

A second rule, for waiting: a file's readiness (`ready`, a pipe's
`room`, a host socket's `await_channel`) names its keys whatever it finds
(`processes.md`'s wait lists; named before it tests, so a change
between the test and the wait isn't lost), and which changes wake a key is the anon file's choice: a key named
only while the thing was not ready lost a wake-up each time (four such were found). A listener names its own key, which a connect wakes; an
unconnected socket names none, and is always ready (`POLLHUP`).

## The kernel's words

One word for one idea, across the modules:

- A function that ends something is `end_*` (`exit` only for exit(2) and a
  thread's or process's exit); a hook after an event is `after_*`.
- The scheduler's: "runnable", a thread that may be picked (`can_run`);
  "queued", in the run queue (`enqueue`); "yield", giving way (`yield_now`);
  "ready" only for poll-style readiness and `Run::Ready`; "woken" only
  `Woke::Woken`.
- "poll" is the POLL hypercall and what makes one; "wait" is only a thread
  blocking, or wait4.
- `hold`/`release` take and drop a reference; a getter is a noun, and
  `get_mut` when it returns `&mut`.

## Where state lives

The kernel's state is its statics, each file's in one place (a struct a
part where a file has several: `Frames`, `Fs`, `Clock`), and what they
hold; "boot" is set at boot and never reset, only changed as the run
goes. The statics are of two kinds, each meaning one thing. `OneCpu`
holds `Cell`s, state read and written through `&` alone, safe with no
rule to keep: the scalars (the random generator, the counters, the
debug ones too, and /proc's numbers) and the structs of `Cell`s
(`CLOCK`, `HEAP`), or of `Cell`s and `Unchecked`s (`SCHED`, `ABSORBED`, `CALLS`),
whose `Unchecked` fields keep `Unchecked`'s rule. `Unchecked` holds the
containers, whose `get` hands out `&mut` on the rule above: `TASKS`,
`FS`, `RAM`, `LOCKS`, `WHOLE_LOCKS`, `PASSED`, the network's and the
sockets' tables. A `Cell` field in a container (`Tasks.current`) is still reached
through its `get`. The CPU's
tables (arch.rs) and the boot page tables (paging.rs) are `static mut`s.

A state struct's fields carry their starting values (the unstable
`default_field_values`: rust-toolchain.toml), so its static is
`Unchecked::new(Tasks { .. })`; so do the fields of any struct whose start is
constants (`AltStack`, its `Default` derived). What boot makes
from the boot block and the image starts empty, a state the code
handles as any other: `RAM` none (an allocation is out of memory),
`FS` the empty tree (`Meta::EMPTY`) and an empty `image_vnodes`, /proc's numbers
0 (no inode); boot replaces each whole (their empty slices given at the
static: rustc refuses `&mut []` as a field's default). The root is no
field: boot makes its vnode and holds it for good, so its slot in
`Fs.image_vnodes` always has it (`tree_root`):

| State | File | Holds | Reset |
|---|---|---|---|
| Threads and processes (`TASKS`) | `task.rs` | each thread's registers, FPU, signals (`signal::ThreadSignals`), and what its syscall waits on (`wait::Waits`: `channels`, `keys`); each process's ids, handlers, pending signals and last child's exit (`signal::ProcessSignals`), space, and fds (`fd::Files`, with the fd limit); the running thread | pid 1 at boot; a thread's waits at each try of its syscall; at exec, the handlers, the other threads, the thread's tid (the pid), the FPU, the alternate stack; at exit, the threads, a zombie until waited for |
| The scheduler (`SCHED`) | `sched.rs` | the run queue (`Sched.candidates`), an `Unchecked` of its own, and as `Cell`s the soonest deadline, a thread's giving way, and the virtual time the slice began | boot; the slice's start at each look at the host channels (`poll_blocked`, which at a reschedule once 10 ms of virtual time passed since the last asks the VMM, timeout 0, for the host channels blocked threads await, and makes no POLL when nothing is awaited) and after each idle |
| The waits (`WAIT`) | `wait.rs` | the waiters' lists, each an `Unchecked` of its own (a walk of them queues those it wakes, `sched::enqueue`), and as `Cell`s the wakes' count and the last wait's number | boot |
| Address spaces (`Mm`, a process's `Rc` of one) | `mm.rs` | VMAs and page tables | replaced at exec; freed by the last process or thread holding it |
| Fd tables (`Files`, the process's) | `fd.rs` | each fd's open file and close-on-exec, the working and root directories, the umask | close-on-exec fds at exec; dropped at exit |
| Record locks (`LOCKS`) | `fd.rs` | each lock's file (by inode number, the list sorted by it), process, byte range, and kind | boot; a lock goes at its unlock, or as its process closes any fd of the file (an exit closes them all) |
| flock's locks (`WHOLE_LOCKS`) | `fd.rs` | each lock's file (by inode number), open file (by its address), and kind | boot; a lock goes at its unlock, a conversion, or its open file's last close (`OpenFile`'s `Drop`) |
| Absorbed faults (`ABSORBED`) | `user.rs` | whether a syscall runs, the pages it absorbed with the entries they replaced, the scratch frame | as each syscall returns, and as a process ends |
| Frames and the kernel heap (`RAM`, `HEAP`) | `frame.rs`, `heap.rs` | `Frames`: the untouched frames (`untouched`), RAM's size, the freed frames, each 2 MiB page's frames allocated and its freed frames' list (`pages`, abi's `HUGE_PAGES`), each end's list of those pages (`lists`), each RAM frame's holders less one (`frames`, abi's `FRAMES`; the image's frames have none); the heap's free lists, pages being cut, and its room's first byte never handed out (`top`) | boot |
| The file tree (`FS`) | `fs.rs` | `Fs`: the image's metadata (`image`), the next inode number (a new file's or an anon file's: `new_ino`), the distinct modes and owners (`perms`), a pointer to the vnode of each image inode while one lives (`image_vnodes`, a table off the heap, at abi's `IMAGE_VNODES`; the vnodes are on it); a cache, the last image directories made (`recent`) | boot; a vnode goes with its last holder unless it changed (a directory's names or time too), a changed one's with its last name and holder |
| `/proc` | `pseudo.rs` | its inode numbers and its own names | boot |
| Pseudo-terminals | `pty.rs` | the next one's number | boot |
| Sockets inside the guest | `socket.rs` | the sockets bound to a name (`NAMES`: a port, by family, type, and port, or an abstract name; a Unix one's path name holds it), the next ephemeral port | boot; a name's entry goes with its socket (`Drop`) |
| Host channels (`CHANNELS`, `EDGES`, `AHEAD`) | `inet.rs` | each channel's `Readiness`: what the next POLL asks of it, what the last POLL that asked of it found, its last edge, whether the host lost it (a stream's receive error is its `HostChannel`'s); the edges so far, numbered across channels; what came on CONTROL and isn't read yet (stdin read ahead) | a channel at its hangup; its `asked` at each POLL; the edges only move on |
| Clocks (`CLOCK`) | `time.rs` | `Clock`: time since boot (first, `repr(C)`: the trace's time column, which `picobox-host/src/profile.rs` reads at the symbol build.rs finds), the boot time, rdtsc's noise's generator; each process's alarm by pid (`Clock.alarms`, an `Unchecked`) and the earliest | boot; the clocks only move on; an alarm at its process's exit |
| The random generator (`RANDOM`) | `pseudo.rs` | its state | boot; it only moves on |
| The hypercall's side (`CALLS`) | `hypercall.rs` | `Calls`: a POLL's pairs (kept for their room), whether it logs, the hashes of what `missing` has logged | boot |
| The CPU's tables | `arch.rs` | GDT, TSS, IDT | boot |

**unsafe.** Each unsafe operation is its own block with a `// SAFETY:`
comment naming what it relies on; `main.rs` denies `unsafe_op_in_unsafe_fn`
and clippy's `undocumented_unsafe_blocks`, so a new one without its comment
fails the lints. A comment is a claim, not a proof: nothing checks it. 39
blocks, by what they touch:

- System registers and instructions, 11: `arch.rs` 7 (the boot setup of
  GDT, TSS, IDT, and LSTAR in one; `wrmsr` and its two calls for FS and
  GS, xsave, xrstor, `enter_user`'s jump), `main.rs`'s cr2 in
  `handle_exception`, `paging.rs` 2 (cr3, invlpg in `flush`), and
  `user.rs`'s compiler barrier `fenced_record`.
- The program's memory, 7: `user.rs` 5 (slices, a struct's or an
  iovec's read, a C string's words, the touch that faults a page in, all
  in a range `check` passed: in the program's half, where a bad access is
  absorbed) and `poll.rs` 2 (a program's pollfds by `read_head`).
- The hypercall port, 2 (`hypercall.rs`: the call area as `CallArea`, and the
  port's `out`; the response's head is read by abi's safe `Response::read`).
- The statics, 1: `Unchecked::get`.
- Raw pointers and plain data, 18: guest memory through the direct map, 7
  (`frame.rs`'s pages' records and frames' counts and `fs.rs`'s vnode table,
  each at its fixed base in the kernel's first GiB, and a frame's bytes; `paging.rs`'s
  page table; `hypercall.rs`'s boot block and `main.rs`'s image
  metadata); a 2 MiB page's record's index, unchecked, 1 (`frame.rs`'s
  `Frames::record`, on the paths that allocate and free every frame); the
  heap's free lists, 2 (`heap.rs`), and the scratch page's allocation, 1
  (`user.rs`); `Fs.image_vnodes`'s raw `Rc` counts, 3 (`fs.rs`); C
  structs zeroed or read as bytes, 4 (`file.rs` 2, `exec.rs` 1, `user.rs`'s `write_struct`).

Besides: `unsafe impl Sync for OneCpu` (`Unchecked` is `Sync` through the
`OneCpu` it holds) and `GlobalAlloc for OneCpu<KernelHeap>`
(its two `unsafe fn`s), `wrmsr` (unsafe: an MSR or value the CPU refuses
faults in the kernel), and arch.rs's five `#[unsafe(naked)]` entry stubs
(asm alone, typed as functions) and `_start`'s `no_mangle` and
`link_section`.

What nothing checks, stated plainly:

- `Unchecked`'s rule: one CPU, no preemption, no interrupts, and no `&mut`
  from `get` held across a call that may `get` the same state again (a
  page fault counts as such a call, as it takes the space, `mm()`, so no
  syscall holds the space across an access to the program's memory:
  `mincore` lets it go for each byte it writes). Every `Unchecked::get` and
  every accessor built on one (`process()`, `files()`, `mm()`,
  `current()`) relies on it, and rustc marks a `&mut` argument `noalias`
  for LLVM, so a break is undefined behaviour the optimizer may act on.
- The program's memory: a slice `user` hands out may cover memory no
  mapping allows, and two of one syscall may overlap (the rules above).

Where the code breaks the rules, each found by reading, none by a
failure. Those that stand work as compiled because nothing the optimizer
did with the pinned nightly happened to depend on the rule: luck, which a
compiler update or an inlining change could end, not a guarantee.

- An `Fd`'s `Drop` (its record locks' release) calls `process()`, a new
  `&mut` to the process and its thread. `end_process` dropped the
  process's state (its `Files`) in place, inside the process that
  `process()` then borrowed again, and used its own `&mut` after;
  `begin_new_exec` closed the close-on-exec fds between taking its
  thread and process and writing through both. Fixed: `end_process`
  closes its fds first, while it is still live, and takes the process
  again after; `begin_new_exec` closes them before taking either. (An
  fd closed from the table itself, by `close`, `close_range`,
  `close_on_exec`, or `install_at`, lives in the table's heap buffer,
  outside the process, is out of its slot before it drops, and no
  reference into the process or the table is used after: each fd's
  close takes the table afresh, so no break.)
- `paging::move_pages` (mremap) holds `unmap`'s walk's `&mut` to a leaf
  table while `entry_cursor` writes through another to the same table
  when the source and destination share it; the entries written are
  others than those read, so no value cached is stale. Stands: one `&mut` at a time needs the moved entries buffered, an
  allocation or a stack array per mremap on the path that moves a
  program's heap.
- The space held across the VMA list's own changes: `brk`, `mremap`,
  and `mprotect` held `mm()` while `insert`, `split`, `unmap`,
  `find_gap`, or `is_free` took it again, and an insert may move the
  list's buffer. Fixed: those are `Mm`'s methods, on the space the
  syscall holds (`mmap` and `map_fixed` take it once too).
- The scheduler's waiters held across a wake: `wake_some`'s retain held a
  list of `Waiters.waiters` while a wake queued threads
  through `enqueue`, which took `SCHED` again for the run queue; and
  `send` and `next_runnable` held the task table across `enqueue`,
  which takes it. Fixed: the run queue is an `Unchecked` of its own
  (`Sched.candidates`), and those loops take the table afresh for each thread.
- `after_syscall` held `SCHED` and its thread across `enlist`, which
  took `SCHED` again and, sweeping a full list, read the table. Fixed:
  `SCHED` is a `OneCpu`, its scalars `Cell`s and its lists `Unchecked`s
  of their own, so a `&mut` reaches one list at a time, never the whole
  of it; `enlist` works on
  the table its caller holds (`live` reads the table it is given), and
  `wait::begin` takes its thread again after it.
- Two live `&mut` to the task table, `SCHED`, or a process at once:
  clone held the table while `current()` took it again; switch held its
  thread across `enqueue`; reschedule held the table and `SCHED` across
  `fire_alarms`, `poll_blocked`, `next_runnable`, `switch`, and `idle_until_event`;
  `fire_alarms` held the process list across `signal::send`; and
  `end_process` held its process across `set_alarm` and across
  `processes()`, which yields it too. Fixed: clone takes its thread from the table it
  holds; `fire_alarms` takes each due pid from time.rs, holding nothing; the others use
  what they hold before the call (reschedule reads `SCHED`'s cells
  before them, `end_process` a copy of its pid and its own exit,
  switch its thread, enqueued last) and take the state again after it.
- Overlapping buffers of one syscall alias as `&'static mut` slices.
  Stands: sound only while each syscall reads its inputs
  before it writes its outputs, a habit, not a check.

Pipes, sockets, and open file descriptions are no static's: their
holders' `Rc`s keep them. A checkpoint or a branch carries all of it,
being guest RAM; the one thing outside is the host's side of the
channels, the VMM's sockets, which a branch's copy starts without
(`vmm.md`).

## Syscalls (`main.rs`, `user.rs`, `hypercall.rs`)

`handle_syscall` dispatches on the number, in groups that each name the
file handling them; x86-64's older calls (`open`, `creat`, `stat`,
`fork`, `pipe`, ...) sit beside the calls that replaced them, calling
their handlers (`epoll_create`, glibc's nginx's, is `epoll_create1`
with a positive size), but those no program in use calls (`eventfd`:
glibc and musl call `eventfd2`; `setrlimit`: they call `prlimit64`), which are missing. A syscall returns a value or an errno, or `BLOCK`. Each is real,
or else:

- a fixed answer, each beside its subject's calls (a list of known differences from Linux lists
  them; among them the dispatch's one-liners, `getpriority`,
  `sched_getscheduler`): `uname`, `prlimit64` (and `getrlimit`),
  `sysinfo` with the RAM and what is free, `getrusage` with nothing
  counted, `prctl`'s settings accepted (EINVAL for an option not there),
  `capget` a container's root's set, Docker's but `CAP_NET_RAW` (libcap's,
  iputils' `ping`),
  `sched_getparam` priority 0, `sched_getaffinity` one CPU, `getcpu` CPU
  0, node 0 (without it the JVM calls the vsyscall page, which isn't
  mapped), `statfs` a tmpfs's;
- a no-op: `fsync`, `sync`, `syncfs`, `msync`, `fadvise64`, `capset` (Chromium's);
- the error Linux would give in our situation, when programs cope with
  it: `rseq`; `socket` in a family the host lacks; the `*xattr` calls but
  `removexattr` (which `shutil.copy2` never calls), as on a file system
  without extended attributes.

A bad pointer is `EFAULT` (below; when it fails differs from Linux): Rust's standard library
probes `statx` and `fstatat` with a NULL path, Chromium checks its
protected memory is read-only by asking `prlimit64` for a limit into it,
and numpy 1.16's OpenBLAS asks `sched_getaffinity` for its mask into
NULL. Any other syscall returns
`ENOSYS` (programs often
try one and fall back: solved tasks survived `pidfd_open`'s and
`io_uring_setup`'s).

What a program asks for that isn't there fails as Linux would fail it
(`ENOSYS`, `EINVAL`), or, where the program may well work without it, is
ignored; either way it is logged once (`hypercall::missing`), so a run's console
says what to add next. The line names only what isn't there (`missing
fcntl 9999`): the error the program gets is said once, in the code beside
it (`missing!(EINVAL, ...)` logs and gives the errno); where nothing fails, a note says how the behavior differs
(`(ignored)`, `(shares them)`). Logged, among others (each `missing!` in the code is one): a syscall not there (`ENOSYS`), and `rseq` and `set_robust_list`, which glibc does without (`ENOSYS`); a path
under `/proc`, `/sys`, or `/dev` not there (`ENOENT`); `kill(-1)` (`ESRCH`);
`arch_prctl` but setting fs's or gs's base or reading gs's (`EINVAL`, at any address); `faccessat2`'s flags but `AT_EACCESS` (ignored); `preadv2` and `pwritev2` with flags or at the file's position, offset -1 (`ENOSYS`); a `prctl` option, `fcntl`
command, `lseek` whence, or `renameat2` flag not there (`EINVAL`); an
`ioctl` request of none of fd.rs's on an fd not a terminal or socket
(`ENOTTY`: isatty's `TCGETS` of a pipe too, which Linux refuses
alike); a
`futex` op but for wait and wake (`ENOSYS`); `mknod` but of a FIFO
(`EPERM`); a thread (`CLONE_THREAD`)
without `CLONE_VM` or `CLONE_FILES` (it shares them), and `CLONE_FILES`
for a new process, a namespace's `CLONE_NEW*`, and `CLONE_PIDFD`
(`EINVAL`); a child's exit signal but SIGCHLD (SIGCHLD sent); `clone3`'s `set_tid`, a flag past 32 bits
but `CLONE_CLEAR_SIGHAND` (`CLONE_INTO_CGROUP`), and a struct of any
size but glibc's 88 bytes (`EINVAL`); root's supplementary groups (not kept); `SA_NODEFER` and `SA_RESETHAND`
(ignored); a repeating `setitimer` (fires once); `EFD_SEMAPHORE` (a plain
counter); `close_range`'s flags (`EINVAL`); `waitid` but for `P_PID` and `P_ALL`
(`EINVAL`); `mremap`'s flags but `MREMAP_MAYMOVE` (`EINVAL`); a socket's
`SO_RCVTIMEO` and `SO_SNDTIMEO` (kept, no timeout taken), and its other options
but those harmless to leave (kept, not taken: `network.md`); a socket of a
family, type, or
protocol not there (`EAFNOSUPPORT`; netlink's other protocols and types
`EPROTONOSUPPORT`: `network.md`). What is approximated on
purpose, without a log, is a known difference from Linux. The kernel writes its console only
when the boot block's `console` (a bool, kept in `hypercall::Calls.logging`) says so: true
for `pbox run --console`, the benchmark runners, and the tests; otherwise
`log!` and `missing` do nothing, not even format their message. The console
takes nothing from the heap (`missing` keeps 256 hashes, not strings,
and past them logs each line every time it comes), so
it is no part of a run: a journal recorded without it replays the same
with it (`memory.rs`'s `the_console_is_no_part_of_a_run`). A line per syscall
is not the kernel's: `pbox run --trace` (and `pbox replay --trace`) has
the VMM stop the guest at `handle_syscall` and where it returns and
reads the line from guest memory (`picobox-host/src/profile.rs`, `vmm.md`), so the
kernel runs and allocates the same traced or not (`debugging.md`).


Numbers, errno values, and structs come from `linux-raw-sys`. A syscall
reads and writes the program's memory only through `user.rs`
(`user::bytes`, `read_struct`, `write_struct`, `cstr`, and the like),
which use it in place, with no copy and no look at the mappings: only
NULL (Rust has no reference there) and a range past the program's half
(the kernel's own memory, which wouldn't fault) are `EFAULT` at once. A
bad address faults when the kernel touches it (a `PROT_NONE` page too:
its entry isn't present, `memory.md`), and in a syscall the fault is
absorbed (`user::absorb`): one the page fault handler refuses (it
runs first, so copy-on-write and first touches are as before), in the
program's half, maps a frame of the kernel's there for the kernel alone,
the entry it replaced kept, and the copy goes on, reading zeros (or what
the syscall wrote there). As it returns, a syscall's first page absorbed
is logged (its number and the page), so a kernel bug's wild access shows
in the run's console (not at the fault, which may come in the middle of a
copy into the hypercall buffer, a write to stdout's), and
the syscall tests fail on one but in the programs that probe on purpose. As
the syscall returns (`user::absorbing`, around every syscall: a result or
a wait), and as a process ends (`task::end_process`, before its space
is let go or handed back to a vfork parent), the entries are put back
and the frame is zeroed (`user::put_back`); as it returns, the syscall
fails, `EFAULT`, however many pages
it faulted on: the record is a list of 16 bytes a page (a 1 GiB bad
buffer's 4 MiB, back to the kernel heap as the pages are put back), and nothing is left
mapped (a known difference from Linux). An absorbed page is tolerated within one bounded
copy, never iterated over: a syscall that copies from or to the program
in a loop over a length the program chose checks `user::absorbed` a page
(or a chunk) at a time and stops at the first absorbed fault, or a huge
buffer over a gap would grow the record until RAM ran out, or go out
as zeros without end. So do `/dev/zero`'s read and `getrandom`'s (a
page at a time), a file's read (`fs::read_pages`, a page; a hole of a
TiB too) and write (`fs::write`, a page), and a write to stdout or
stderr (a SEND on STDOUT or STDERR, `MAX_SEND`); a pipe's or a socket's write, and every read
but those, copy at most a buffer's or a SEND's worth, bounded already.
A syscall about to act for good on what it read fails first:
`read_struct`, `read_bytes`, and `cstr` are `EFAULT` once a fault was
absorbed (a signal mask, an action, an address, clone3's arguments, a
sockaddr, exec's argv, a path cut short), and a file's write, its page
holding zeros from the first bad byte, stops there; the rest may have acted before it fails
(a known difference from Linux). A fault in the kernel outside a syscall, or at a kernel
address, is a kernel bug, and panics, but for the accesses below that
absorb their own. A signal frame the program's stack
has no room for (`signal.rs`), or a `rt_sigreturn` from one that can't
be read, kills the process with SIGSEGV (Linux would run a SIGSEGV handler
first), and the tid writes
of `set_tid_address` (at exit), `CLONE_CHILD_SETTID`, and
`CLONE_PARENT_SETTID` at a bad address are skipped, as Linux skips them
(the child made all the same). These absorb their own faults, outside a
syscall too (`user::write_if_mapped`, `read_if_mapped`): each fault is
put back at once and the access fails, so no syscall around them fails
for it. A page no mapping gives (a shared mapping's far past its
file's end, SIGBUS's) so kills the process or is skipped, not a panic. It reaches the
VMM through `hypercall.rs`: a guest makes hypercalls, of seven kinds,
each written by abi's `encode`,
one per VM exit, a request and its response
(`hypercall::call`), and over them output, the kernel's console,
and waits (`hypercall::poll`); the run's end is a halt (`hypercall::exit`); CONTROL's reads,
kept ahead of the reader (`inet::read_control`), and the network's calls are `inet.rs`'s (`network.md`).

`write_struct` copies a value's bytes, padding too, which Rust leaves
unspecified (a zeroed struct's as well), so a program could read bytes
that differ between builds: a struct with padding is written a field at
a time instead (`offset_of!`). sysinfo's buffer is zeroed first, as
Linux's memset; F_GETLK's fields go over the caller's flock, its padding
left as the caller's bytes, as Linux's.

## Programs (`exec.rs`)

`exec` runs the program at the path it is given (at boot, our init's, `/pbox-init`),
follows a `#!`
line to its interpreter (4 deep at most, then `ELOOP`), checks the ELF
file and its interpreter can be loaded (`ENOEXEC` if not, before the old
program is gone; another machine's too, and an interpreter's path past
PATH_MAX, as Linux's), places them (`exec::place`: each
segment's end in user space, as the file gives it, a shared object's too,
as Linux checks it, and as loaded, its file part no longer than it nor
ending past the largest file (i64::MAX), its offset
its address's in a page; the interpreter in the room under the stack),
where Linux's failing map past its point of no return kills the process
with SIGSEGV, and so does ours (a crafted file was a kernel panic), and
loads it: each segment is mapped
from the file with its protections, like `mmap` (pages load on first touch,
in place: the file's page on the disk), with the rest of its last file
page zeroed when `.bss` starts there, but in a read-only segment (Linux's
zeroing faults there, and it ignores the fault); a page two segments
share is the later's, mapped over the earlier, as Linux's `MAP_FIXED`
leaves it. If it names an interpreter (`PT_INTERP`, the image's own
`ld.so`), that is loaded too and runs first, doing the dynamic linking with
ordinary syscalls. The initial stack has argv, envp, and an auxv
(`AT_PHDR`, `AT_BASE`, `AT_ENTRY`, `AT_RANDOM`, `AT_EXECFN`, ...), with
`AT_MINSIGSTKSZ`, the most a signal's frame takes of an alternate
stack (`signal::MAX_FRAME_SIZE`, 1,362 bytes), which without it glibc's
ld.so estimates from a CPUID exit (1,348, short of the frame). An
argument or variable may be 128 KiB, as in Linux (paths stop at 4 KiB): an agent's
command can be a whole file written with a heredoc. All of them
together, with a pointer each, may be 2 MiB, a quarter of the 8 MiB stack
rlimit (`E2BIG` past it, as in Linux, before the old program is gone):
glibc's `ARG_MAX`, by which xargs sizes its batches.
