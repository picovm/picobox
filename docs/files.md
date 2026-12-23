# Files

The guest filesystem consists of the container image plus the guest's own writes
in RAM. Image files are mapped read-only into guest memory at `LAYERS` and
never modified in place. RAM pages override individual image pages.

Because the host merges all OCI layers into a single metadata table at import
time ([images.md](images.md)), there is no runtime overlay filesystem. No host
files are visible to the guest. Since all modifications live in VM memory,
filesystem state is automatically preserved when an environment checkpoints or
branches.

In the codebase, "layer" refers strictly to an OCI image layer merged at import
time. At runtime, the filesystem has two halves: the read-only image and the
in-RAM directory and file deltas.

## Files (`fs.rs`, `pseudo.rs`, `file.rs`, `fd.rs`, `pipe.rs`)

### The tree

The filesystem is a single in-memory tree backed lazily by the image metadata.
A directory lookup binary-searches the merged image metadata and materializes
only the requested `Vnode` (a directory listing creates none).

Each `Vnode` holds:
- Its `picobox_abi::image::Stat`, which shares the same layout in the image and in RAM.
  Distinct `(mode, uid, gid)` triples are deduplicated in `fs::Fs.perms` to keep
  metadata compact.
- Its type-specific `fs::Body`: file pages, symlink target, directory entries,
  FIFO pipe, device number, or Unix socket name.

#### Copy-up and file storage

A read uses the RAM frame if present, otherwise the original image page
within the retained extent, otherwise zeros. A partial write preserves the
other bytes. A full-page write skips reading the old page. Truncation caps
the image extent and clears the tail of a retained partial page so regrowth
cannot reveal discarded image bytes.

Each regular file has `FileData` with a retained `ImageExtent` and a
vector of RAM frames. A shared read can cache a frame while the file
is still pristine. A private mapping made then keeps its own copy of the extent, even if the file
changes before the first fault. Shared mappings consult the current file
on each fault. Both paths use the selected extent or the current file
size to find the last page. New files and files truncated to zero have
an empty image extent.

The vector has one slot per page through the last page
cached or written. An empty slot costs 8 bytes. Truncation keeps the slots, drops
unmapped frames past the new end and zeroes those still mapped.
A write so far past the data that
its slots could use up the kernel heap's room (past about 50 GiB with the
heap mostly unused, sooner as it fills) is `ENOSPC`. Rewriting a page
reuses its frame.

A page of zeros written by a program still has a RAM frame and hides
any underlying image bytes.

#### Directories, paths, and vnode lifetime

- **Inode numbers**: Image inodes use their metadata index (root is `1`);
  newly created files allocate sequentially after that, keeping inode numbers
  small and deterministic across runs.
- **Directory deltas**: A `fs::DirData` combines its sorted image entries with an
  in-RAM `DirDelta` (removed image names plus a map of added names). Directory
  listings iterate in deterministic name order and resume strictly after the
  last returned name, so deleting entries during iteration skips nothing.
- **Hard links and renames**: Hard links add a second name pointing to the same
  `Vnode`. `renameat2` supports `RENAME_NOREPLACE` and rejects moving a
  directory under itself (`EINVAL`).
- **Path lookup** (`fs::walk`): Follows up to 40 symlinks and hands the parent
  directory, final component, and resolved `Vnode` (if any) to the caller so
  metadata is searched once per component. Creating `.`, `..`, or `/` returns
  `EEXIST`; an empty path returns `ENOENT`.
- **`openat2`**: Supports `RESOLVE_BENEATH` (other `resolve` flags return
  `EINVAL`), failing with `EXDEV` on any attempt to escape the starting
  directory via `..`, absolute paths, symlinks, or `/proc` magic links.
- **Vnode lifetime**: Image vnodes are indexed by inode number in
  `fs::Fs.image_vnodes` so hard links resolve to one `Vnode`. A vnode stays
  alive while referenced (open file, mapping, `cwd`, child delta) or pinned
  after mutation (`Vnode::pin`); unreferenced lookup-only vnodes are freed,
  except for a 16-entry cache of recent image directories (`fs::Fs.recent`).
  Parent chains (`fs::Name`) are dropped iteratively so deeply nested
  directories cannot overflow the kernel stack.

#### Devices

`/dev`'s devices, constant `/proc` files, and `/pbox-init` come from the init
layer overlaid on every image ([images.md](images.md#the-init-layer)). Device
reads dispatch by device number (`pseudo::dev_read`); `/dev/urandom` draws
from the deterministic `getrandom` generator ([time.md](time.md)).

### Open files and fds

Each process owns a file descriptor table (`fd.rs`), shared by its threads and
copied on `fork`, along with its working directory, root (`/` until `chroot`),
and `umask`. Before copying, the parent trims empty slots above its last
open fd and keeps its table capacity for reuse.
`pipe2` and `socketpair` find both free slots and write the numbers to the
caller before installing either end. A failed write leaves both slots free.
The soft `RLIMIT_NOFILE` starts at `1,024` and can be raised via
`prlimit64` (for the caller or another live process) up to `524,288` (exceeding it returns `EMFILE`, or `EBADF` for
`dup2` out of range).

An open file pairs status flags (`F_GETFL`) with a `Backing`:
- `Backing::File`: a tree `Vnode` and byte offset.
- `Backing::Dir`: a directory `Vnode`, cursor position, and last listed name,
  allocated once a listing gives one.
- Anonymous files (no tree `Vnode` or path): pipe ends, boot channels, sockets, PTY ends,
  eventfds, epolls, and inotify fds.

#### Anonymous file `fstat` and metadata

`OpenFile::anon_stat` synthesizes `fstat` results for anonymous files:
- **Pipes**: `S_IFIFO` `0600`, sharing one inode number from `fs::new_ino`
  between both ends (never exposing kernel heap addresses).
- **Boot channels** (fds 0–2) report `S_IFIFO` `0600` and `pipe:[N]`.
  Data goes directly to or from the VMM. Reopening permits only reading
  CONTROL or writing stdout and stderr. Other directions fail with `ENXIO`.
- **Sockets**: `S_IFSOCK` `0777`, with
  sequential inode numbers and `/proc/self/fd` target `socket:[N]`.
- **PTY masters**: stat of the underlying read pipe.
- **Eventfd, epoll, inotify**: `S_IFREG` `0600`, size 0, timestamp 0, sharing a
  single anonymous inode number past any tree file.

Metadata updates (`fchmod`, `fchown`, `futimens`) on anonymous files succeed as
logged no-ops. Unsupported operations fail with standard errors (`EISDIR` for
reading or write-opening a directory, `EINVAL` for reading/writing an epoll fd).

#### Flags, duplication, and closing

- `F_GETFL` reports access mode, status flags, and `O_LARGEFILE`, omitting
  open-only flags (`O_CREAT`, `O_EXCL`, `O_TRUNC`, `O_NOCTTY`, `O_CLOEXEC`).
- Open files (including offsets) are shared across `dup` and `fork`. Each fd
  slot keeps its own close-on-exec flag (`dup2` onto the same fd preserves it;
  `dup3` onto the same fd returns `EINVAL`).
- Syscalls interpret fd arguments as 32-bit `int`s, ignoring upper register
  bits (`fd::number`, and `close_range` bounds/flags).
- Closing or overwriting an fd (`close`, `close_range`, `dup2`/`dup3`, `exec`,
  process exit) clears or replaces the slot before dropping the old open file,
  so any drop logic that walks `/proc/self/fd/N` (such as removing `/dev/pts/N`)
  never observes the dropping file.

#### Pseudo-terminals (`pty.rs`)

`/dev/ptmx` and `/dev/pts/N` are implemented as two pipes with a minimal line
discipline: input `\r` maps to `\n`, input echoes, `^C` sends `SIGINT` to the
foreground process group, and output `\n` expands to `\r\n`.

There is no canonical buffering (input is readable immediately) and a single
session. `termios` (including `TCGETS2`, fixed at 38,400 baud) and the 24x80
window size are stored and read back without resize signals. `/dev/tty` opens
the controlling terminal (`ENXIO` if none). Closing the slave causes master
reads to return `EIO`; closing the master causes slave reads to return EOF and
writes to return `EIO`.

### Copy calls

- **`sendfile`, `splice`, `copy_file_range`**: Copy page-by-page between fds.
  Copies from regular files continue up to the requested count, a short
  read/write, or `MAX_RW_COUNT` (2 GiB minus one page); copies from other fds
  transfer one page per call. Errors after partial progress are deferred to the
  next call. Copying a file into itself returns `EINVAL`.
- **Stream/pipe semantics**: A pipe source is peeked (`MSG_PEEK`) and only the
  bytes actually written are consumed. Reads are bounded by available room in a
  destination pipe or socket (blocking if full). Writing into a broken pipe or
  closed stream returns `EPIPE` and sends `SIGPIPE` before reading the source.
- **`readv` / `writev`**: Snapshot the descriptors before touching the buffers,
  as a read may overwrite the descriptors. Process each buffer in order and stop on a short
  transfer. More than `UIO_MAXIOV` (`1,024`) buffers returns `EINVAL`
  (`EMSGSIZE` for `msghdr`).

### FIFOs

A named pipe (`mknod`, `mkfifo`) is a `Vnode` holding a pipe; opening it returns
an anonymous pipe-end file (`pipe::open_fifo`). Opening does not block for the
peer, but reads block until a writer has opened and writes buffer until a reader
opens.

A fresh pipe is allocated only after both ends have opened and all handles have
closed, so a writer that finishes before a reader opens leaves its data followed
by EOF. `mknod` also creates empty regular files (`S_IFREG` or mode `0`);
creating devices or sockets returns `EPERM` and logs missing.

### Pipes (`pipe.rs`)

Pipes have a 64 KiB buffer (`pipe::CAPACITY`):
- Writes up to 4 KiB go in atomically or block for space (`EAGAIN` when
  non-blocking).
- Writes over 4 KiB and up to 1 MiB (`pipe::WHOLE_WRITE`) write atomically if
  blocking and room is available (even growing past 64 KiB, because a blocking
  syscall cannot suspend halfway through a write); non-blocking writes and
  writes over 1 MiB transfer what fits.
- Buffers grown past 256 KiB shrink back to 64 KiB once a read drains them
  below 64 KiB.

Writing with no readers returns `EPIPE` and sends `SIGPIPE` (`signal::sigpipe`,
suppressed by `MSG_NOSIGNAL`). Reading an empty pipe with active writers blocks
(or returns `EAGAIN` with `O_NONBLOCK`, set via `open`, `fcntl`, or
`ioctl(FIONBIO)`), while a 0-byte read immediately returns `0`.

#### Supported `ioctl` and `fcntl` calls

- `ioctl(FIONREAD)`: returns readable bytes on pipes and in-guest sockets, and
  `ENOTTY` on everything else.
- `ioctl(FIOASYNC)` and `fcntl(F_SETOWN)`: succeed as no-ops (no `SIGIO` is
  delivered).
- Terminal ioctls return `ENOTTY` on non-PTY fds (unlogged, as `isatty` probes
  them routinely).
- Network device ioctls are described in [network.md](network.md); unsupported
  socket ioctls return `ENOTTY` and log missing.

### Socketpairs

A Unix `socketpair` (stream or seqpacket, `socket::socketpair`) is a pair of
connected sockets ([network.md](network.md)) backed by two pipes, one per
direction (`PipeEnds`). Each pipe has a `pipe::Shape`:
- `Bytes`: plain pipes, FIFOs, PTYs, and TCP loopback connections.
- `MessageStream`: Unix stream sockets (reads may span messages).
- `Packets`: Unix seqpacket, Unix datagram, and netlink sockets (each read
  consumes one message and discards any unread tail; writes are atomic).

Consecutive stream writes from the same sender share one queue entry when
neither has pending file descriptors. Each write still signals readiness.

Unix socket messages carry their length, optional passed file descriptors
(`SCM_RIGHTS`, up to 253 per `sendmsg`; more returns `EINVAL`), and sender
credentials (`pid`, `uid`, `gid`). To prevent stack overflow when dropping
deeply nested chains of sockets passed inside other sockets, dropping a pipe
drains nested passed files iteratively (`pipe::PASSED`).

`recvmsg` delivers a message's `SCM_RIGHTS` fds on its first byte and
`SCM_CREDENTIALS` when `SO_PASSCRED` is set (excess control data is dropped with
`MSG_CTRUNC`). Stream reads stop after a message carrying fds or before a
message from a different sender when credentials are requested; `MSG_PEEK`
copies data without instantiating new fds.

### Times and metadata

Each `Vnode` tracks a single nanosecond timestamp (reported as `atime`, `mtime`,
and `ctime`), updated on creation, write, truncation, or directory modification.
Nanosecond resolution ensures build tools and `git status` detect same-second
edits under slow virtual time.

- **Blocks**: `st_blocks` is computed from file size in 4 KiB units (0 for
  symlinks).
- **`chmod`, `chown`, `utimensat`**: `fchmodat2`, `fchownat`, and `utimensat`
  support `AT_EMPTY_PATH` to operate on an open fd. Changing a symlink's mode
  returns `EOPNOTSUPP` (opening a symlink with `O_PATH | O_NOFOLLOW` succeeds,
  whereas `O_NOFOLLOW` alone returns `ELOOP`). No permission checks are enforced
  except `access(X_OK)` and `execve` ([processes.md](processes.md)).
- **Ownership**: New files inherit the creator's effective UID/GID, or the
  parent directory's GID if the parent is set-group-ID (new subdirectories also
  inherit set-group-ID, `fs::create`).
- **`fchdir` and `close_range`**: Supported (`close_range` flags are ignored).

### /proc

Dynamic `/proc` entries are synthesized on lookup (`pseudo.rs`), while static
files live in the init layer:

- `/proc/self`: symlink to the current process's PID.
- `/proc/<pid>` (for every live or zombie process): `exe`, `cmdline`, `comm`,
  `stat` (52 fields: PID, name, state, parent, group, session, thread count;
  rest 0), `status` (`Name`, `State`, `Tgid`, `Pid`, `PPid`, `Uid`, `Gid`,
  `Threads`, `CapBnd`), and `mounts`/`mountinfo` (links to `/proc`'s). `maps`,
  `fd`, and `task` are exposed for the running process only.
- `exe`: resolved executable path, with ` (deleted)` appended if unlinked.
- `comm`: basename of the executed path (or `PR_SET_NAME` value), truncated to
  15 bytes.
- `fd/N`: following it opens fd `N`'s underlying file directly (returning `ENXIO`
  for sockets, eventfds, or epolls). `readlink` returns the file path or
  `pipe:[ino]`, `socket:[ino]`, `anon_inode:[ino]`. Listing `fd` skips resolving
  these targets.
- `task`: link count of `2 + thread_count`, with an empty directory per live
  TID (directory listing is empty).
- `maps`: generated from the address space on first read.
- `meminfo` and `uptime`: generated on lookup (heap/sysinfo RAM with 0 swap and
  caches; virtual uptime with 0 idle).
- `diff`: generated on lookup and not listed (`fs::diff`), what the run changed
  in the image, for a `RUN`'s layer (a GET without a path): records, each
  a kind byte, an absolute path and a NUL, in no order, the kinds `docker
  diff`'s letters. The kernel finds them without a walk: only an image vnode
  that is pinned and still named can differ from the image, and each lives in
  `Fs.image_vnodes`, so a scan of that table finds them all: `C` for one whose
  data, mode, owner or time differs from its image inode's, or a directory whose
  names changed (a count of names alone is not a change: its names are), and
  for a directory with a `DirDelta`, `D` for each image name gone and `A` for each
  name added (made, linked or renamed in). Unlike `docker diff`'s, an `A` stands
  for all under it: a file made inside a new directory has no record of its own.
  A `C` record's path is `path_of`'s, the name the vnode was last given in its
  parent; if that name is gone and the file's other names are all in other
  directories, its last part is `(deleted)`, which init can't find,
  so the step fails.
- Constant files: `cpuinfo` (1 CPU, `Picobox virtual CPU`, `pni` flag),
  `version` (matches `uname`), `stat` (zeroed times, `btime` `2026-01-01`),
  `filesystems`, `mounts`/`mountinfo` (overlay root plus `/proc`, `/dev`,
  `/dev/pts`, `/dev/shm`), `net/dev` and `net/route` ([network.md](network.md)),
  `sys/kernel/pid_max` ([processes.md](processes.md)), and
  `/sys/devices/system/cpu/{possible,present,online}` (`0`).

### Polling (`poll.rs`)

#### Readiness rules

| File type | Readable | Writable | Errors / hangups |
|---|---|---|---|
| Pipe / in-guest socket | Has buffered data | >= 4 KiB free, no readers, or shut for writing | Pipe read end: `POLLHUP` when no writers; pipe write end: `POLLERR` when no readers. Socket: `POLLRDHUP` on peer close, `POLLHUP` when shut both ways. Unconnected stream socket: `POLLHUP` + writable |
| Eventfd | Counter > 0 | Always | — |
| Inotify fd | Never (watches refused) | — | — |
| Host socket | Per VMM `POLL` ([network.md](network.md)) | Per VMM `POLL` | `POLLERR` / `POLLHUP` from host |
| Regular files, devices, etc. | Always | Always | — |

A pipe, PTY or connected socket checks write space once per readiness
query. The same check registers interest in available space and detects
a broken write side.

As on Linux, `poll` and `epoll` always report `POLLERR` and `POLLHUP` regardless
of requested mask, and `select` counts both as readable.

#### Syscalls and limits

`poll`, `ppoll`, `select`, `pselect6`, and `epoll_pwait` convert their timeouts
to nanoseconds and share `poll::found_or_wait` (supporting temporary signal
masks as in [processes.md](processes.md)).

- `poll` rejects `nfds` exceeding soft `RLIMIT_NOFILE` with `EINVAL`.
- `epoll_wait` / `epoll_pwait` reject `maxevents` outside `1..=INT_MAX / 12`
  with `EINVAL`.
- `select` / `pselect6` cap bitsets at `FD_SETSIZE` (`1,024`; passing a larger
  `n` with an open fd past 1,024 returns `EINVAL` and logs missing) and do not
  write back remaining timeout. Like `poll`, `select` first batches a single
  non-blocking `poll_ready` query for all host sockets in the sets.

#### Edge-triggered epoll (`EPOLLET`)

`EPOLLET` tracks per-file event counters (`OpenFile::events`) so an entry
re-reports whenever a new event arrives, even if the file was already ready:
- Host sockets use the VMM's edge counter ([network.md](network.md)).
- Pipes, PTYs, and in-guest sockets maintain separate `writes` and `reads`
  counters (so a reader's own reads never generate a read edge; 0-byte writes
  generate no edge).
- Eventfds count writes; listeners count incoming connections.

A pipe's write side has a separate wait key (`pipe::write_side`) woken when the
last reader closes or when a read frees space below `PIPE_BUF` (or consumes a
seqpacket message), so routine reads on a already-writable pipe do not produce
spurious write edges.

An epoll instance itself is keyed by `Key::Ino`. Any `epoll_ctl` mutation wakes
threads blocked in `epoll_wait` (without advancing any file's edge counter) so
they re-evaluate the updated interest set.

#### Nested epolls, `EPOLLONESHOT`, and cleanup

- **Nested epolls**: An epoll is readable (`POLLIN`, never `POLLOUT`) whenever
  any live entry is ready (`Epoll::ready`), propagating wait keys to the outer
  waiter. Self-watching returns `EINVAL`; nesting is capped at 4 levels
  (`MAX_NESTS`), beyond which entries report not ready (logged as missing) to
  prevent cycles.
- **`EPOLLONESHOT`**: Disarms after reporting once until re-armed via
  `epoll_ctl`.
- **Weak references**: Epoll entries hold weak references to open files, so
  closing a file automatically invalidates its entry and lets the fd number be
  reused. Dead entries are swept lazily when `epoll_pwait` encounters one or
  when `epoll_ctl` reuses its fd number, avoiding quadratic scans on every
  `epoll_ctl`.

## In the image and in RAM

### Vnodes

Every `Vnode` combines immutable image data with in-RAM mutations:

| Component | In the image | Copy-up trigger | In RAM |
|---|---|---|---|
| **File data** | `ImageExtent` from the inode's offset and size | Write, truncate or shared fault | RAM overrides in `FileData::frames` and retained image extent |
| **Directory entries** | Sorted dirent range | Adding or removing a name | Removed-entry flags + map of added names |
| **Symlink target** | Target string in metadata | Never (new target is a new symlink) | Target string for newly created symlinks |
| **`Stat`** | Copied into `Vnode` on lookup | Metadata change (`fs::pin_mut`) or write/truncate (`Vnode::mark_modified`), pinning the vnode | Mutable `Vnode` stat |

Three invariants govern image access, copy-up, and checkpointing:

- **L1. Contiguous image files**: Every file in the image is a single extent
  (`off` and length), so locating page `i` is arithmetic with no lookup.
- **L2. Page-aligned image files**: Every image file starts on a page boundary,
  so a private mapping can use it in place.
- **I1. The image is never written**: The host maps the image read-only and a
  stray write terminates the VM ([vmm.md](vmm.md)). Writes target RAM frames.
  Private mappings created before the first change keep the image extent.
  Shared mappings and file writes use the same RAM frames. A clean
  frame is released when the last reference to its unpinned vnode goes
  away. A write pins the vnode even if the page was already in RAM.

### Three kinds of state

| Layer | Contents | Saved in checkpoint |
|---|---|---|
| **In the image** | Immutable inode numbers and file types, file extents, image symlink targets, initial parent pointers | No |
| **In RAM** | Mutated filesystem content: pinned `Stat` records, copied-up file pages, directory deltas, newly created vnodes and their data | Yes |
| **Runtime** | Ephemeral process state: vnode reference counts, open files and offsets, fd tables, mappings, `cwd`/`root`, deleted-but-open files, pipes, sockets, eventfds, epolls, PTYs, `/proc` and lookup caches (`fs::Fs.recent`, `image_vnodes`) | Yes |
