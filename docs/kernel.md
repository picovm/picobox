# The kernel

`picobox-kernel` is a small `no_std` Rust kernel that runs unmodified Linux programs. It implements only the system calls real programs use, in the ways they use them. Because the host enforces the security boundary ([vmm.md](vmm.md)), the kernel trusts user programs, which keeps its internals simple.

## Module layout

All kernel source files live in `picobox-kernel/src`, organized into five layers:

| File | Responsibility | Details |
|---|---|---|
| `main.rs` | `kmain`, syscall dispatch (`handle_syscall`), exception dispatch (`handle_exception`: page faults, `rdtsc` emulation, program faults as signals), and shared core types (`OneCpu`, `Unchecked`, `Result`, `Errno`). Declares `hypercall.rs` first so `log!` and `missing!` are available everywhere. | here |
| **The machine** | *Depends only on `main.rs`'s core types (plus clocks and `main.rs` entry points).* | |
| `arch.rs` | x86-64 CPU setup (GDT, TSS, IDT, `syscall`, FPU/AVX state), kernel entry/exit, direct-map access (`phys`), `memcpy`/`memset`. Leaf module calling only `main.rs` entry points. | here, [processes.md](processes.md) |
| `paging.rs` | Page tables. | [memory.md](memory.md) |
| `frame.rs` | Physical frame allocation and reference counts. | [memory.md](memory.md) |
| `heap.rs` | Kernel heap in the kernel's first GiB. | [memory.md](memory.md) |
| `hypercall.rs` | VMM interface: hypercalls, output, exit, and logging (`log!`, `missing!`). Boot channels are exposed as sockets (`socket::boot_channel`, `inet::read_control`). | here, [vmm.md](vmm.md) |
| **Memory** | *Depends on the machine and image files (`fs.rs`); queries `file::mappable` and `task::process`.* | |
| `mm.rs` | Process address spaces: VMAs, `mmap`, page faults, `brk`, and System V shared memory. | [memory.md](memory.md) |
| `uaccess.rs` | In-place access to user memory, probed first: a bad address is `EFAULT` before the syscall acts. | here |
| **Processes** | *Depends on memory, the machine, and files (for `exec` and fd tables).* | |
| `task.rs` | Threads and processes: `clone`, `exec`, `exit`, `wait`, PIDs/PGIDs, limits, usage, `prctl`, `arch_prctl`, UIDs/GIDs. | [processes.md](processes.md) |
| `wait.rs` | Thread wait state (`Run`), wait keys (`Key`, `Waits`), blocking/waking (`BLOCK`, `would_block`, `wait_on`, `wait_until`, `wake`, `wake_some`), hashed wait lists, and futexes. | [processes.md](processes.md) |
| `sched.rs` | Run queue (`enqueue`), scheduling and context switching, sleeps, `SIGALRM` delivery, single-CPU affinity/info, and virtual-time advancement when idle. | [processes.md](processes.md), [time.md](time.md) |
| `time.rs` | Virtual and wall clocks (`clock_gettime`, `gettimeofday`, `time`, `tsc`), PRNG primitives (`xorshift`, `GOLDEN`), timeouts/deadlines, and interval timers (`setitimer`, `alarm`). | [time.md](time.md), [processes.md](processes.md) |
| `exec.rs` | ELF loading, `#!` interpreters, set-user-ID handling, initial stack setup, and `execve`. | here |
| `signal.rs` | Signal delivery, frames, and `rt_sigreturn`. | [processes.md](processes.md) |
| **Files** | *Depends on processes (fds, cwd), memory (user buffers), and the machine.* | |
| `fs.rs` | File tree over the read-only image, path lookup, `readlink`, and namespace/metadata mutations (`mkdir`, `link`, `rename`, `chmod`, `chown`, `utimensat`). | [files.md](files.md) |
| `pseudo.rs` | Synthetic files and system info: `/dev` devices, PRNG (`/dev/urandom`, `getrandom`, `AT_RANDOM`), dynamic `/proc` entries (including `/proc/self/maps`), `uname` (`data/uname.bin`), and `sysinfo`. | [files.md](files.md), [network.md](network.md) |
| `file.rs` | Open-file syscalls (`open`, `read`, `write`, `lseek`, `getdents64`, `splice`) and metadata queries (`stat`, `access`, `statfs`). | [files.md](files.md) |
| `fd.rs` | Process fd table, working/root directories, `ioctl`, and `fcntl`. | [files.md](files.md) |
| `pipe.rs` | Pipes, in-guest socket streams, and `copy_front`. | [files.md](files.md) |
| `pty.rs` | Pseudo-terminals (two pipes plus a line discipline, e.g., for `tmux`). | [files.md](files.md) |
| `poll.rs` | `poll`, `select`, `epoll`, `eventfd`, and `inotify`. | [files.md](files.md) |
| **The network** | *Depends on files (sockets are files) and hypercalls.* | |
| `socket.rs` | Socket syscalls, in-guest connections (loopback, Unix stream/datagram, socketpairs), route-netlink, `sendmsg`/`recvmsg` control messages, and `sockaddr` translation. | [network.md](network.md) |
| `inet.rs` | External sockets (`Inet`) backed by VMM channels, and host polling. | [network.md](network.md) |
| `netdev.rs` | Canned route-netlink responses (`route`, dumps in `data/`) and network device ioctls (`device_ioctl`). | [network.md](network.md) |

### Architecture and design choices

- **Strict layering**: Low-level modules (`arch.rs`, `paging.rs`, `frame.rs`, `heap.rs`, `hypercall.rs`) do not call upward except for `time.rs` clock updates on hypercall responses (`hypercall::call`) and `main.rs` entry points (`handle_syscall`, `handle_exception`). Global tables are encapsulated: `TASKS` is touched only by `task.rs`, `wait.rs`, `sched.rs`, and `signal.rs`; `WAIT` only by `wait.rs`.
- **Object ownership**: State whose identity outlives holders and is looked up by ID (vnodes, processes, channels) lives in tables indexed by number. State whose lifetime matches its holders (pipes, sockets, open file descriptions) uses `Rc`.
- **Deliberate trade-offs**:
  - **Rewind-and-retry blocking**: Blocked syscalls rewind `rip` and retry when woken (`SA_RESTART` requires rewinding anyway, and this avoids per-thread kernel stacks or per-syscall state machines).
  - **Separate VMAs and page tables**: Runtimes like Go and V8 reserve hundreds of GiB of virtual space that cannot be pre-populated in page tables.
  - **Linux signal frame and `ucontext`**: The layout is part of the userspace ABI (e.g., Go inspects it directly).
  - **In-place user memory borrowing**: Syscalls borrow user buffers directly rather than copying them, keeping hot paths allocation-free.

### Core kernel invariants

Two rules are enforced by convention rather than the Rust compiler:

1. **Borrowing (`Unchecked` and `uaccess`)**: `Unchecked::get` borrows its receiver. The global `current()` and `process()` still return `&'static mut`. The process lends out its address space and file table through `Process::mm` and `Process::files`. Meanwhile `uaccess::bytes` returns `&'static` slices of user memory. No such reference may be held across any call that can access the same state—including probing user memory, which can trigger a page fault and re-enter `process().mm()`.
2. **Waiting and readiness**: A file's readiness check (`ready`, a pipe's `room`, or a host socket's `await_channel`) must register its wait keys *before* testing readiness, regardless of whether it turns out to be ready ([processes.md](processes.md)). Naming keys only when not ready causes lost wake-ups. A listener registers its own key (woken by `connect`); an unconnected socket registers none and is always ready (`POLLHUP`).

## The kernel's words

Consistent naming is used across all kernel modules:

- `end_*` ends an object or lifecycle (`exit` is reserved for `exit(2)` and thread/process exit); `after_*` is a post-event hook.
- **Scheduler terms**: *runnable* means eligible to run (`can_run`); *queued* means in the run queue (`enqueue`); *yield* means giving up the CPU (`yield_now`); *ready* is reserved for poll-style readiness and `Run::Ready`; *woken* is reserved for `Woke::Woken`.
- **Poll vs. wait**: *poll* refers to the `POLL` hypercall and what constructs it; *wait* refers only to a thread blocking or `wait4`.
- **Accessors**: `hold`/`release` manage references; a getter is a noun, and `get_mut` returns `&mut`.

## Where state lives

All global kernel state lives in statics—one struct per subsystem where a module has several (`Frames`, `Fs`, `Clock`). Statics fall into three categories:

- **`OneCpu`**: wraps `Cell`s (scalars, counters, `HEAP`) or structs mixing `Cell` and `Unchecked` (`CLOCK`, `CALLS`). Safe to read and write through `&` on a single CPU; any `Unchecked` field inside still obeys `Unchecked`'s borrowing rule.
- **`Unchecked`**: wraps mutable containers (`TASKS`, `WAIT`, `FS`, `RAM`, `LOCKS`, `WHOLE_LOCKS`, `PASSED`, socket and channel tables) whose `get` hands out `&mut`.
- **`static mut`**: used only for the CPU hardware tables (`arch.rs`) and static boot page tables (`paging.rs`).

State structs use Rust's `default_field_values` so their statics initialize concisely (`Unchecked::new(Tasks { .. })`). Boot-populated tables (`RAM`, `FS`, `/proc` inode numbers) start empty in a valid state and are replaced whole during boot; boot creates and permanently holds the root vnode in `Fs.image_vnodes` (`tree_root`).

| State | File | Holds | Lifecycle / Reset |
|---|---|---|---|
| Threads & processes (`TASKS`) | `task.rs` | Per-thread registers, FPU, signals, waits; per-process IDs, handlers, `Mm`, fds; current thread | PID 1 at boot; waits cleared per syscall try; reset at `exec`; zombie at `exit` until reaped |
| Scheduler (`Tasks.sched`) | `sched.rs` | Run queue, soonest deadline, slice start | Boot; slice start refreshed on host poll and after idle |
| Wait lists (`WAIT`) | `wait.rs` | Hashed waiter lists | Boot |
| Address spaces (`Mm`) | `mm.rs` | VMAs and page tables (held via `Rc` per process) | Replaced at `exec`; freed with last holder |
| System V segments (`SEGMENTS`) | `mm.rs` | Backing file and removed flag per segment | Boot; removed segment freed on next `shm*` call once detached |
| Fd tables (`Files`) | `fd.rs` | Open fds, close-on-exec flags, cwd, root dir, umask | Close-on-exec closed at `exec`; dropped at `exit` |
| File locks (`LOCKS`, `WHOLE_LOCKS`) | `fd.rs` | Record (`fcntl`) and whole-file (`flock`) locks | Boot; cleared on unlock or owner close |
| Frames & heap (`RAM`, `HEAP`) | `frame.rs`, `heap.rs` | Physical frames and counts ([memory.md](memory.md)); heap free lists | Boot |
| File tree (`FS`) | `fs.rs` | Image metadata, next inode number, live `image_vnodes` | Boot; unmodified vnode dropped with last holder |
| `/proc` & PTYs | `pseudo.rs`, `pty.rs` | `/proc` inode numbers/names; next PTY number | Boot |
| In-guest sockets | `socket.rs` | Bound socket names (`NAMES`), next ephemeral port | Boot; name removed with socket |
| Host channels (`CHANNELS`, `EDGES`, `AHEAD`) | `inet.rs` | Channel readiness, `EPOLLET` edges, stdin read-ahead | Cleared on channel hangup |
| Clocks (`CLOCK`) | `time.rs` | Time since boot (`repr(C)` first field, read by `picobox-runtime/src/trace.rs`), boot wall time, per-process alarms | Boot; alarm cleared on process exit |
| PRNG (`RANDOM`) | `pseudo.rs` | Random generator state | Boot |
| Hypercall state (`CALLS`) | `hypercall.rs` | `POLL` pairs buffer, console flag, `missing` dedup hashes | Boot |
| CPU tables | `arch.rs` | GDT, TSS, IDT | Boot |

Pipes, sockets, and open file descriptions are not stored in statics; their holders' `Rc`s keep them alive. Because all of this state lives in guest RAM, checkpoints and branches capture it automatically—the only external state is the host's sockets, which a branch starts without ([vmm.md](vmm.md)).

### Unsafe

Every `unsafe` operation is wrapped in its own block with a `// SAFETY:` comment; `main.rs` denies `unsafe_op_in_unsafe_fn` and Clippy's `undocumented_unsafe_blocks`.

Unchecked invariants the kernel relies on:

- **`Unchecked` aliasing**: single CPU, no preemption, no interrupts, and no `&mut` from `Unchecked::get` (or helpers like `process()` and `current()`) held across any call that could re-enter the same static—including user memory accesses that may fault into `process().mm()`.
- **User memory slices**: `uaccess` slices are probed first, so every page of one stays mapped for the rest of the syscall; two slices in one syscall may overlap.
- **`Fd` drop ordering**: dropping an `Fd` releases record locks via `process()`, so fds are never dropped while holding `&mut` to a process or thread (`end_process` and `begin_new_exec` close fds first).

Two known aliasing violations exist today and are kept deliberately:

- `paging::move_pages` (`mremap`) holds an `&mut` to a leaf page table while `entry_cursor` writes to disjoint entries in the same table when source and destination share a leaf table. Avoiding this would require buffering moved entries per `mremap`.
- Overlapping user buffers passed to a single syscall can alias as `&'static mut` slices; this relies on syscalls reading inputs before writing outputs.

## Syscalls (`main.rs`, `uaccess.rs`, `hypercall.rs`)

`handle_syscall` dispatches by syscall number (definitions, errnos, and structs come from `linux-raw-sys`), grouped by subsystem. Legacy x86-64 syscalls (`open`, `creat`, `stat`, `fork`, `pipe`, `epoll_create`, etc.) forward to their modern handlers when programs use them; unused legacy variants (`eventfd`, `setrlimit`) are omitted.

Every syscall returns a value, an `-errno`, or `BLOCK`. Beyond full implementations, syscalls fall into four categories:

- **Fixed answers**: `uname`, `prlimit64`/`getrlimit`, `sysinfo` (RAM and free memory), `getrusage` (zeros), `prctl` (accepted or `EINVAL`), `capget` (Docker root capabilities minus `CAP_NET_RAW`), `sched_getparam` (`0`), `sched_getaffinity` (1 CPU), `getcpu` (CPU 0, node 0—required by the JVM to avoid the unmapped vsyscall page), `statfs` (tmpfs), `getpriority`, `sched_getscheduler`.
- **No-ops**: `fsync`, `sync`, `syncfs`, `msync`, `fadvise64`, `capset`.
- **Linux-appropriate errors**: `rseq`, unsupported `socket` address families, and `*xattr` calls (returning `EOPNOTSUPP` as on a filesystem without extended attributes).
- **Unimplemented**: return `ENOSYS` (programs commonly probe and fall back, e.g., `pidfd_open`, `io_uring_setup`).

### Logging missing features

Any unsupported syscall, flag, or option returns the error Linux would (`ENOSYS`, `EINVAL`) or is ignored if programs work without it, and logs once via `hypercall::missing` (`missing!(EINVAL, ...)`).

Console output is gated on the boot block's `console` flag (`hypercall::Calls.logging`, enabled by `pbox run --console`). When disabled, `log!` and `missing!` do not even format their messages. Deduplication uses a fixed table of 256 hashes with zero heap allocation, so enabling `--console` never perturbs guest memory or replay determinism. Per-syscall tracing (`--trace`) is performed externally by the VMM ([running.md](running.md)).

### User memory access (`uaccess.rs`)

Syscalls access user memory in place through `uaccess.rs` (`uaccess::bytes`, `read_struct`, `write_struct`, `cstr`, etc.) without looking at the mappings. Only `NULL` and addresses in the kernel half return `EFAULT` at once. Before a range is used, it is probed: `probe_read` loads a byte of each page, `probe_write` adds zero to a byte of each page (so a copy-on-write page is the process's own first), and `cstr` finds a string's NUL with `scan_user`, a word at a time. These asm routines are the only instructions that touch a program's memory before the kernel knows it is mapped.

When a probe touches an unmapped or `PROT_NONE` user page:

1. The page fault handler runs first (handling demand paging and copy-on-write normally).
2. If `mm::page_fault` refuses it and its instruction is one of the probes' (`uaccess::fixup`), the handler resumes at the probes' `probe_fault`, which returns failure, and the syscall returns `EFAULT` before it acts. Any other kernel fault panics.

A probed page stays mapped for the rest of the syscall: no syscall that holds a buffer or a path unmaps memory (`execve` copies what it keeps before the old space goes), and a page dropped meanwhile faults back in. A file's `read` probes only what is left of the file, since a program's buffer is often larger and its pages past that, which a probe would make RAM, may never be touched.

The same probes serve accesses outside a syscall's own buffers:

- Signal frame setup (`signal.rs`) or `rt_sigreturn` on an unmapped stack kills the process with `SIGSEGV`.
- Optional TID writes (`set_tid_address`, `CLONE_CHILD_SETTID`, `CLONE_PARENT_SETTID`) are silently skipped on bad addresses, matching Linux.

**Padding determinism**: Because Rust leaves struct padding bytes unspecified, `write_struct` is used only on padding-free structs. Structs with padding are written field-by-field (`offset_of!`), `sysinfo` zeroes the destination buffer first, and `F_GETLK` overwrites only its fields while preserving the caller's padding.

### Hypercall interface

The kernel talks to the VMM through `hypercall.rs`: `hypercall::call` encodes and issues one of the seven hypercalls per VM exit, `hypercall::poll` waits on channels and timers, and `hypercall::exit` executes `hlt`. Stdin read-ahead (`inet::read_control`) and external sockets live in `inet.rs` ([network.md](network.md)).

## Programs (`exec.rs`)

`exec` loads and runs the executable at a given path (at boot, `/pbox-init`):

- **Shebang (`#!`) chaining**: follows interpreter lines up to 4 levels deep (`ELOOP` beyond that).
- **Validation and placement**: checks ELF validity, architecture, and `PATH_MAX` on `PT_INTERP` before discarding the old address space (`ENOEXEC` on failure). `exec::load_range` validates segment bounds, file offsets, and alignment; a mapping failure past the point of no return kills the process with `SIGSEGV`, matching Linux.
- **Demand-paged loading**: each `PT_LOAD` segment is mapped directly from the file with its permissions (pages fault in on first touch). Tail bytes of the last file page are zeroed when `.bss` starts mid-page (skipped on read-only segments). Overlapping pages take the later segment's mapping. If `PT_INTERP` is present (typically `ld.so`), it is mapped below the stack and runs first to perform dynamic linking with normal syscalls.

Exec packs each of the argument and environment lists into a buffer of
NUL-terminated strings. It counts the strings as it reads them, copies each
buffer to the new stack and fills in the pointers. The address space keeps
the argument bytes for `/proc/<pid>/cmdline`, shared across fork.

The initial user stack contains `argv`, `envp`, and `auxv` (`AT_PHDR`, `AT_BASE`, `AT_ENTRY`, `AT_RANDOM`, `AT_EXECFN`, and `AT_MINSIGSTKSZ` set to `signal::MAX_FRAME_SIZE`, 1,362 bytes, so glibc's `ld.so` does not underestimate signal frame size from CPUID).

Size limits match Linux: up to 128 KiB per argument or environment variable (4 KiB for paths), and up to 2 MiB total for `argv` + `envp` + pointers (`ARG_MAX`, one-quarter of the 8 MiB stack rlimit; exceeding it returns `E2BIG` before replacing the process).
