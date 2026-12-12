# Files

The file system a program sees is the image plus its own writes: a tree
that starts as the image and fills in on first use, over the image's
pages, mapped into guest memory after RAM, never written: a file from
the image is copied whole into the guest's frames on its first change.
No overlay file system at run time (the host merged the layers into the
image's index, once, at import), no host files, and since it is the VM's
memory, it branches with the VM. Pipes, sockets' readiness, and polling
live here too.

## Files (`fs.rs`, `procfs.rs`, `dev.rs`, `file.rs`, `fd.rs`, `pipe.rs`)

One in-memory tree that starts as the image and fills in lazily: a
directory's names are the image's index's (its layers merged:
`images.md`), read in place, under the program's changes; a lookup finds
its one name there by binary search (`fs::child`; below) and makes that
node alone, so running `/bin/sh` doesn't make busybox's 400 others
(startup 0.9M to 0.1M guest instructions), and a listing makes none; and
a file's data is its pages: a file from the image is its pages where
the image is mapped, read in place and never written, until its first
change copies it whole into frames of its own, as a new file's are
(`fs::Data`, the node's methods over it; mappings of the file map them:
see memory.md). The first change is a write (`write`, `pwrite`,
`writev`, a `splice` or `sendfile` into it), a truncate, which copies
only the pages it keeps (none for a shell's `> file`), or a write fault
in a `MAP_SHARED` mapping; never an open, as SQLite opens AppWorld's
129 MiB of databases `O_RDWR` and only reads them. A file's data is then
the image's pages or its frames, never a mix, and pages mapped from the
image before the copy stay as they were (a known difference from Linux, as overlayfs's
do). `read` and `write` copy a page at a time,
the node borrowed to find (or make) each page but not
while copying it (`fs::read`, `fs::write`): the program's buffer may be a
page of a mapping of the same file not touched yet, whose fault borrows
the node. A node holds its inode
number and the index's own `Inode`, an image node's copied whole when it
is made, a new node's set then: its mode, ids, link count, and time, a
file's first page in the image (`off`) and its length (`size`), a
symlink's target's length, and a directory's children in the index,
which stay as the index has them (none for a directory the program
made), so stat reads one `Inode` whatever made it. Deleting removes the
name (an image name is marked removed), so the guest writes no
whiteouts; a hard link is a second name for the same node, which counts
its names (a file whose names are all gone, though open, isn't linked
again: ENOENT, as Linux's `linkat` without O_TMPFILE), and the tree,
being guest memory, will branch with the VM.
Inode numbers are the index's inode indices plus one (a hard link's two
names in the image are one inode there, and one node), then a counter
from there, so an image's are the same whatever a run did first, and
small (git keeps 32 bits of them). A directory is an overlay
(`fs::Dir`): its children in the index, sorted by name and read where
they are mapped; and, made on the first change, what the program changed
(`Changes`: the image's names removed, by position, and a `BTreeMap` of
the names it added, to their nodes; an image name there is one removed
and named again, to another node); a directory the program made has only
the added names. An added name is kept with its first eight bytes as a
number (`index::key`), and the map compares those first, as the index
compares its dentries, so two names of up to eight bytes never compare
their bytes (a memcmp call per compare had been most of the cost of
looking up or adding a name: see the measurements); a lookup borrows the
name it looks up, copying nothing (`fs::Named`). The nodes made of the
image's inodes are one table for the whole tree, by the inode's place in
the index (`NODES`, a `Vec` as long as the index's inodes, 8 bytes
each), each kept until its last name goes (a directory, its one name):
a name not looked up yet holds no node, so a node made twice would free
its pages twice, and a hard link's names, one inode, find one node. A lookup tries the added names, then
binary-searches the index's children (the last position found first,
`hint`), comparing each dentry's first eight name bytes (`index::key`,
kept in the dentry, bbtree's inline keys) before the name, and goes from
the dentry's inode to its node in the table, made there if it isn't (an
image symlink's target borrowed from the index, not copied). A directory
lists in order of name, the same everywhere: `getdents64` merges the
index's children with the map, giving inode and type from the index's
dentry for an image name (reading no inode, making no node), and goes on
after the last name it gave (`DirCursor`; from the start, counting, at a
position sought to), so entries removed meanwhile (`rm -r` deleting as
it reads) don't make it skip others, and a name added meanwhile is
listed if it sorts after that one. A directory's link count is kept on
its node (the index's, then one more or fewer as a subdirectory is named
or not); `.` carries its directory's inode (glibc's readdir skips inode
0 as deleted). `/dev/null`, `/dev/zero`, `/dev/random`, and
`/dev/urandom` (`getrandom`'s bytes, the same every run) are added at
boot, and `/dev/shm`, where glibc keeps POSIX semaphores (Python's
`multiprocessing`; joblib falls back to serial without it); a name the
image has there keeps the image's file. Boot names the files of /dev and
of /proc a directory at once, its map of added names built from them
(`fs::name_all`): `insert`, a lookup before and a search after each name
and two clock reads, was a fifth of a busybox start. The devices
seek to 0, as Linux's do (Python's `open(os.devnull, "r+b")` checks that
it can).

The tree is `fs.rs`, `/proc`'s files `procfs.rs`, and devices `dev.rs`;
pipes, and in-guest sockets' streams, `pipe.rs`;
open files and their syscalls, and syscalls on a file itself (its names
and metadata), `file.rs`; and each process's file table (fds, at most
1024, else `EMFILE`; working directory; root, `/` until `chroot`, where
absolute paths start and `..` stops, as Terminal-Bench's path-tracing
tasks jail their program; umask; a process's, shared by its threads,
copied by `fork`) `fd.rs`. An open file's operations (`OpenFile`'s
reading, writing, readiness, `FIONREAD`'s count, room for a write) each
match once on its node's kind, and call that kind's own code, beside its
type: a regular file's `Node` methods over its `Data` in `fs.rs`, a
device's `Dev` in `dev.rs`, a pipe's `Stream` in `pipe.rs`, a socket's in
`socket.rs`, an eventfd's `EventFd` in `poll.rs`; what a kind can't do
fails as Linux's (a directory's read, /proc's too, and an open to write
are `EISDIR`; an epoll fd's read and write `EINVAL`), never a silent end
of file or a write taken. Open files are shared by
`dup` and `fork`, offset included, as in Linux; each fd also has a
close-on-exec flag (`dup2` onto the same fd keeps it; `dup3` so is
`EINVAL`). An open fd a call names is an int: its register's upper half
is ignored (`fd::slot`, `fd::close`; Chromium's shared memory `mmap`
leaves garbage there).

fd 0 is `/dev/null`, or with `nook run -i` and in a live environment
the VMM's channel `STDIN` (`FIONREAD` on it is `ENOTTY`): a read that
finds nothing ahead is a RECV of stdin, the guest asking for its next
input, and the whole VM waits for its answer, so nothing runs meanwhile
(a background job or a daemon's timer would otherwise keep a live
environment's next command out) and the run doesn't depend on when
input comes (poll says it is always readable). The RECV brings what
the host read, up to 64 KiB, and the kernel keeps what the read didn't
take for the next (`vmm::stdin_read`): a shell's `read` takes a byte at
a time, and a call each cost a live environment's command 17 us a byte
(a 10 KB argument 67 ms without it, 9 with: the measurements). What came is all a
journal needs, the guest asking the same in replay. 1 and 2 are SENDs on the VMM's
`STDOUT` and `STDERR`, kept apart as `docker run` keeps them, each like
a pipe, as without `-t`.

`sendfile`, `splice`, and `copy_file_range` (cp tries it first) copy
between fds as a read and a write (GNU grep drains its input into
`/dev/null` with `splice`): a file's position moves by what was written,
and a read takes no more than a pipe or socket out has room for. `readv`
and `writev` take the buffers in turn and stop at a short transfer, as
Linux does: a socket takes what it can, and the program writes the rest.

A named pipe (`mknod`, `mkfifo`: valgrind's vgdb) is a node holding a
pipe, whose opening gives one of its ends (`pipe::open_fifo`). Opening
doesn't wait for the other end as Linux's does, but until a writer has
opened a read waits rather than ending, and until a reader has a write
goes in rather than failing. A new pipe starts once both ends have
opened and all have closed, as on Linux, and not before: a writer done
before the reader opens (`echo hi > p & cat p`) leaves what it wrote,
then the end, as Linux's waiting open would. `mknod` makes nothing else
but empty files (a device is `EPERM`, logged as missing).

There are no terminals: no /dev/ptmx, /dev/pts, or /dev/tty (an open
of a missing /dev path is logged, as /proc's and /sys's are), so a
program wanting one fails to open it, as in a container without devpts
(apt only warns).

A pipe (`pipe.rs`) holds 64 KiB, as Linux's (`pipe::CAPACITY`): a
write of up to 4 KiB goes in whole or waits for room (`EAGAIN` with
`O_NONBLOCK` or `MSG_DONTWAIT`), a larger one takes what fits;
unbounded, a writer running ahead of its reader filled memory, and
`yes | head` never let `head` run (the scheduler switches only when a thread
blocks). Writing with no readers left is `EPIPE` and SIGPIPE to the
writer (`signal::sigpipe`; a `send` with `MSG_NOSIGNAL` gets none); a
read blocks while the
pipe is empty and has writers (or fails with `EAGAIN` with `O_NONBLOCK`,
set at open, by `fcntl`, or by `ioctl(FIONBIO)`); `ioctl(FIONREAD)` says
how much a read would get from a pipe or a socket connected in the guest
(the JDK's `available()` asks a pipe), and is `ENOTTY` for anything else
(glibc's resolver asks a UDP socket, and copes; an answer of 0 broke
it). `ioctl(FIOASYNC)` and
`fcntl(F_SETOWN)` succeed, though no SIGIO ever comes (nginx's master
spawns no worker without them). Any terminal ioctl is `ENOTTY`, as on
a pipe (every `isatty` asks one: not logged).

A `socketpair` (Unix, stream or seqpacket; `socket::socketpair`) is two
connected sockets, as `network.md` has them, over two pipes, one each
way: an end (a `Stream`) reads one buffer and writes the other, where a
pipe's read end has only the first and its write end only the second. A
Unix socket's pipe also keeps each write as a message
(`pipe::Pipe::socket`): its length, the files it passed (`SCM_RIGHTS`,
from `sendmsg`'s control messages), and the sender's pid, uid, and gid.
`recvmsg` gives a message's files with its first byte, each a new fd, as
control messages, and the sender's credentials (`SCM_CREDENTIALS`) if
the reading end set `SO_PASSCRED`; what doesn't fit in the control
buffer is dropped, `MSG_CTRUNC`. A stream read goes on through messages
but stops before one with files, or another sender's if credentials are
asked for; a seqpacket read takes one message and drops the rest of it,
and a seqpacket write goes in whole. Python's multiprocessing, PyTorch's
DataLoader, and headless Chrome's processes pass fds so (Chrome finds a
zygote child's pid in its credentials). The rest (`getsockname`,
`getpeername`, `getsockopt`, `shutdown`, which Python's asyncio asks of
its self-pipe's ends) is as for any socket.

Some answers are fixed: `flock` and `fcntl`'s record locks (and open
file descriptions', `F_OFD_*`) always succeed (one environment, few
contenders; `F_GETLK` finds nothing in the way), but a write lock on a file open only to read, or a read lock on
one open only to write, is `EBADF`, as on Linux (SQLite, closing a
read-only connection, deletes the WAL when it gets the lock), `statfs`
describes a tmpfs, `fallocate` is unsupported (callers fall back), and
`utimensat` sets the modification time and fails on a missing file
(busybox's `touch` creates one then). `open` with `O_CREAT` through a
dangling symlink makes the file at its target, followed from the link's
directory; with `O_EXCL` too, the link's name is taken (`EEXIST`).

A node keeps one time, in nanoseconds (stat's atime and ctime say the
same): set when it is made, written, or truncated, or for a directory
when a name is created, linked, renamed, or unlinked. Without it, `git
status` missed a same-size edit (its index trusts the times) and `make`
rebuilt nothing; nanoseconds because virtual time moves slowly (a
session can sit within one second), and build tools compare to the
nanosecond. A file's blocks are counted as a disk allocates them, in 4
KiB (a symlink, none), so `ls -l`'s total is as docker's. `statx` is
`stat` in its form. `fchdir` is as Linux's, and `close_range` closes
(its flags aren't there). `chown` and `chmod` (and `fchmodat2`, which
glibc tries first, and which takes `AT_EMPTY_PATH` for an fd itself; a
symlink's mode can't change, `EOPNOTSUPP` as Linux's) change the node as
for root, with no permission checks (none are made anywhere, but on
changing ids, and `access(X_OK)`, which fails on a file with no execute
bit). Files are created as root, whatever ids a process took
(`processes.md`).

`/proc`'s files are made by the kernel (`procfs.rs`), not read from
the image. `/proc/self/exe` is a symlink to the running program's file, by the path
exec found it at, made absolute, with a symlink at its end followed to
the file ($ORIGIN in a venv's python's RPATH is the real python's
directory). The path is resolved before the old program is gone, so an
exec of `/proc/self/exe` names the old program's file (Chrome execs its
helpers so, and finds its data files beside that path).
`/proc/self/fd/N` is fd N's file, opened again (a pipe's end is the same
end: bash's `<(...)` hands a pipe on as `/dev/fd/N`), and `/dev/fd`,
`/dev/stdin`, `/dev/stdout`, and `/dev/stderr` are links into it.
`readlink` of `/proc/self/fd/N` gives the file's path (by `fs::path_of`)
or, for a nameless one, its kind and inode (`pipe:[ino]`,
`socket:[ino]`, `anon_inode:[ino]`; an opened FIFO is a pipe), as
Linux's link does (systemd finds an fd's path so), though `lstat` sees
the file; `/proc/self/fd`, read as a directory, lists the fds open as it
is read, each a link (`procfs::fd_entries`; Chromium's crash reporter lists it,
and logged an error). `/proc/self/task` is a directory with a link
count, 2 and one per thread of the process (`file.rs`'s `stat`), as
Linux's: Chrome's sandbox checks a process is single-threaded so. It
lists no entries, but a live thread's `TID` is there, an empty directory
(`procfs::child`; Chrome's sandbox waits for a stopped thread's to
go). `/proc/cpuinfo` is CPU 0 and, of its flags, only
SSE3's, `pni` (Debian's chromium launcher won't start
without it); `/proc/version` is uname's (LibreOffice's launcher takes
/proc for not mounted without it); each, opened, is a file made then of
its text (`ProcFile::Text`, as `/proc/self/maps`, below; a boot makes no
frames for them), and stat gives it no size, as Linux's. `/proc/self/maps`, opened, is a file made then from the
address space (`mm::maps`: each mapping, its permissions, offset, and
file, by `fs::path_of`, which names a file whose first name is gone
`(deleted)`, and shared anonymous memory's, which has none, `/dev/zero
(deleted)`, as Linux does; glibc finds the main thread's stack there,
GraalVM's native images their heap). Those are the only files in
`/proc`. `renameat2` takes `RENAME_NOREPLACE` (uv installs so); neither
it nor `rename` moves a directory under itself (EINVAL).

`poll.rs` has readiness: a pipe's end, or a socket's connected in
the guest, is readable with data or no writers left and writable with 4
KiB of room or no readers left (`EPIPE`; a pipe's write end then also
reports `POLLERR`, as Linux's does: asyncio learns
from it that a child closed its stdin; a socket's doesn't, as on Linux),
a stream socket never connected hung up (`POLLHUP`) and writable, as
Linux's, an eventfd (a counter) readable with a count, a host socket as
`network.md` says, everything else always. As on Linux, poll and epoll
report `POLLERR` and `POLLHUP` whether asked for or not (a one-shot
epoll entry only until it reports), and select counts either as
readable.
`ppoll`, `poll` (x86-64's, with a timeout in ms), `pselect6`, `select`
(x86-64's, with a timeval; neither writes back the time left; their
sets on the stack, with `n` cut to the fd table's 1,024, as Linux cuts
it to its table's size, so no bit past it is read), and
`epoll_pwait` report it, and wait (blocking, with a timeout in virtual
time) when nothing is ready; epoll's `EPOLLET` entries report what
became ready since their last look, or all that is ready if an event
came since: for a host socket, an edge the VMM saw on it (`network.md`);
for any other file, anything that may unblock a thread
(`sched::notify`). On Linux each new event is an edge, even on a file
already ready (mio's waker writes an eventfd it never reads, and tokio
programs slept through it to their timeouts); this reports more edges
than Linux, never fewer.

`EPOLLONESHOT` entries report once (Chromium fails without them). An
entry holds its file weakly: once the file is closed for good it is
gone, so its fd, reused, can be added again. The dead entry is removed
at the next `epoll_pwait`, which looks at every entry anyway; until then
`epoll_ctl` takes it for none, rather than sweeping the set on every
call (quadratic: Python's 500 pipes and their 1,000 registrations took
21.0M guest instructions, 9.3M after: the measurements).

## Design notes: the file system's next steps

Decided, not yet built (but I1, file-level copy-up: `Files` above, and
below):
the order the user approved (2026-11-11), each step an experiment kept
only if lines and the instruction count agree. The list of next steps says which is next; the
measurements are kept separately.

**The shape they head toward: an upper layer over the lower one** (the
user and the design review, 2026-11-11). Every inode is its lower part
plus an upper delta, whatever its kind. The lower part is what the
index's `Inode` names by `off` and `size` (a file's extent, a
directory's range of dentries, a symlink's target), empty for an inode
the run made; the delta is a file's own copy (a lower file is copied
whole on its first change: it is then all upper), a directory's changed
names, a symlink's new target. An inode is its node, and names are only
entries: a hard link is two entries naming one node, a rename moves an
entry. The lower layer keeps two invariants the kernel's speed rests
on, and one that copy-up and checkpoints rest on:

- **L1. A lower file is one extent** (`off` and a length): page i is
  arithmetic, no lookup.
- **L2. A lower page is a mapping page** (each file from a page
  boundary): mmap maps it in place, and reading it copies nothing.
- **I1. The lower layer is never written** (built): the guest copies a
  lower file whole on its first change (copy-up, as overlayfs does, but
  at the change, not the open: an `O_RDWR` open that never writes
  copies nothing), and the host maps the image
  read-only, so all a run changed is in the deltas, none of it hidden in
  the host's copies, and a stray write ends the run (`vmm.md`). A file's
  data is its lower extent or its upper pages, never a mix: no
  truncation floor (a truncate to 0 is an empty upper file), and a
  `MAP_SHARED` mapping made before the copy keeps the old pages, as
  overlayfs's does (a known difference from Linux).

Three kinds of state, by where they live (2026-11-11):

| | What | In a commit | In a checkpoint |
|---|---|---|---|
| **Lower** | in the image and never changed: an inode's number and type (chmod can't change `S_IFMT`, so a lower dentry's `ty` holds while it is visible), a file's extent, a symlink's target (a new target is a new symlink, so symlinks are never copied), a lower directory's first parent | no | no |
| **Upper** | the run's file-system content, copied up from the lower or created: the 40-byte record copied once (mode, uid, gid, nlink, mtime, size), a file's contents copied up whole, a directory's names as a delta (a flag byte per lower name removed, and a map of the names added), new inodes and their data | yes | yes |
| **Runtime** | running processes' state: an in-memory inode's count of holders (which decides its life), opens, mappings, cwd and root, deleted-but-open; open files (position, flags, cursor); fd tables; pipes, sockets, eventfd, epoll, special files' objects; frames and mappings; caches (`/proc`, hints, `NODES`) | no | yes |

An in-memory inode must exist when its file has upper state or is
held, and may exist as a cache (made by a lookup and kept) or as a
directory on a resolved path. Its parent field is exact for a directory (its one parent: `..`,
getcwd, rename's loop check); for a file it is the directory it was made
in, first looked up in (an image file's), or last renamed into
(`fs::insert`, `name_all`, `from_image`, `rename`), and link and unlink
leave it, used only to print an open or mapped file's path (a known difference from Linux:
a hard-linked file may print by another of its names, or as deleted
once that directory's name for it is gone though another names it). Keeping a name in each open file instead (Linux's
`f_path`) was considered and not taken: copied at open, it goes stale on
a rename, so a file moved while open (log rotation) would read as
deleted.

A directory is its lower range plus a delta in two parts: a flag byte
per lower name removed, and an ordered map of the names added, asked
before the lower range (an image name there is one removed and named
again). The measurement chose it (2026-11-11, the measurements,
Measured, not adopted; a branch and, judged on real
commands, on a branch, 2026-11-12): one ordered map from a
name to a node or a whiteout, a layer's directory exactly, put every
lookup in a changed lower directory through a search of its whiteouts
and cost about 95 bytes a whiteout against a byte, so `rm -rf` of a
SWE-bench image's conda package cache took 15% more guest instructions
(pip and git checkout the same), for 19 lines fewer. An opaque directory stores nothing: rmdir then mkdir names
a new inode whose lower range is empty. What is shared between the
layers is the `Inode` record (whole, since stage 2) and the meaning of a
directory and of a file's data, not the containers: the lower one is
packed and sorted, read in place; the upper takes inserts, removals, and renames. A layer written
from the upper (`nook commit`, (5)) derives what it needs at the walk:
two entries to one node are a hard link (the builder already keeps
node to inode), and an entry naming a lower-backed node elsewhere (a
lower file renamed or linked) is copied up. The costly case, written
down and not solved: a lower directory renamed is O(1) in memory, and
a commit then writes its whole subtree. A checkpoint needs none of it:
it is memory, and after I1 RAM's frames alone.

**The end state, if measurement allows** (2026-11-12, in
place of a table of 64-byte slots; a proposal, not built):

1. **The image** has a 64-byte `Dinode`, the struct the kernel uses too,
   holding a directory's parent (+24 bytes an inode: python's index +135
   KB on 442 KB). The kernel's own /dev and an empty /proc are a layer
   beneath the image's (approved, 2026-11-12): a base layer, converted
   once as `import::etc` is (which stays on top), the oldest layer, so an
   image's own /dev entries and whiteouts win. It holds /dev's null,
   zero, random, and urandom as character devices (0666, numbers 1:3,
   1:5, 1:8, 1:9), shm (01777), the fd, stdin, stdout, and stderr links
   into /proc/self/fd, and /proc, empty. A device inode is S_IFCHR with
   its number in `off` (`st_rdev`); `from_image` makes `Kind::Dev` of a
   known number, and an unknown one is ENXIO at open, logged as missing.
   `fs::init` records /proc's inode number, where step (4)'s one router
   for /proc takes over the walk. An image whose /dev is opaque
   hides ours (docker mounts over it): a known difference then. Boot names
   nothing: `dev::init`, `procfs::init`, `name_all`, and `proc::started`
   go (`mkdir_p` stays, for the run's `-w`). Expected: kernel and VMM
   about -35 lines, the host about +20.
2. **`SLOT`**: one u32 per inode number at a fixed address, host-zeroed
   (as `frame::REFS` is), one of three: 0, nothing (the image answers;
   for a number the run made, dead); the top bit set, a count of holders
   of an unchanged inode (an open, a mapping, a cwd: the image still
   answers, nothing copied); otherwise an index into `UPPER`. "Does the
   image answer" is one signed compare. Numbers the run makes follow the
   image's and are never reused.
3. **`UPPER`**: a dense array of the same `Dinode`, one per inode
   changed (its metadata or data, made by the run, or held with no names
   left): the live record, its holders, its delta's handle, a
   directory's current parent. An entry is copied from the image at the
   first change, taking the holders' count over from the slot, and given
   back once unheld and equal to the image's again, or dead: no cache,
   no sweep, no flag. Listing it is exactly what the run changed (the
   user's question, 2026-11-12: an open shouldn't copy an inode).
4. **Deltas** by kind: a file's frames; a directory's removed bits and
   its added map (by prefix key) of numbers and types, a name the run
   adds the index's own `Dentry`; a symlink's target; a special file's
   object.

`inode(ino)` loads `SLOT` and returns a reference to the image's record
or `UPPER`'s, one type, no enum, so a walk through unchanged directories
writes nothing. Three copy-ups (metadata, data, a directory's names); a
directory renamed takes a slot for its new parent; deleted-but-open is a
slot with no names; a count of names at 0 never rises (link is ENOENT,
as Linux's without O_TMPFILE), and rmdir sets it to 0. No mutable
reference to a record is held across a call that can reach another, or
across a copy to or from the program's memory (that copy can fault into
the file system, 2026-11-11). What goes: `Rc`, `RefCell`, and `Weak` for
inodes, `NODES`, `from_image`, Node's `Drop`, `has_name`, the eviction
sweep and its notes, `name_all`, dev's and procfs's naming,
`proc::started`, `fs::read` and `write`'s twins, and `in_fd_dir`. `SLOT`
over 64-byte slots: 16 times denser, and an unchanged inode touches
neither. The directory's hint, lost with the node, was measured
(2026-11-12, measured, not adopted): gone, or one
global last-lookup hint instead, git status in a SWE-bench image costs
1.5% more either way (a path's directories are what it finds); kept
off the node, in a table by the directory's inode number, `HINTS[ino %
64] = (ino, position)` (512 bytes; a hit when the number is the
directory's and the dentry there the name), within 0.25% of today's
on all of them, is the form taken. To measure before believing it: a
slot's word written per open and close (against today's node made once
and kept), the `SLOT` load on every access, resident memory and host
faults (the idle shell, `import django`, git status, the walk), and
removals and creates.

Holders are counted (2026-11-12): open file
descriptions, mappings, cwds, and roots hold an inode through a small
handle whose clone and drop move the count, in `SLOT` while the inode
is unchanged and in its `UPPER` entry after. A nameless inode's frames
go when its count reaches 0, or at the unlink if it is 0 already. Two
real commands that delete what they write (a C extension build in a
SWE-bench image; pip installing, then its cache removed) check that
memory is given back.

Where the branch needs every node a stored file, its first commit takes
objects out of the tree as a trait (the design reviewer, 2026-11-12, in
place of a flat enum, which kept every kind's name and catch-all arms in
file.rs): `trait Object` with what an open file needs (read, write, one
status query, what fstat reports), each defaulting to the right refusal
(EINVAL, ESPIPE, ENOTTY, always ready); pipe.rs, socket.rs, poll.rs
(eventfd, epoll), dev.rs (devices, the output channels, stdin), and
procfs.rs (a text, a listing) implement what they do. An OpenFile holds
an inode or an `Rc<dyn Object>`, so file.rs has two cases, not about
forty matches on `Kind`; a special file's inode becomes its object at
open (a FIFO's pipe end, a device, a bound socket), as Linux's
file_operations. Calls that need the concrete type (connect, accept,
setsockopt, epoll_ctl, splice between pipes) get it by one method per
type (`fn socket(&self) -> Option<&Socket>`), not a downcast. Its cost
is an indirect call per operation on an object (stored files don't pay
it), judged as one codegen unit on a real script that pipes and on the
five Chromes, against today; it lands only if fewer lines than today's
`Kind` matches and no slower, and per-type accessors past two or three
mean stop and keep today's code (no added
complexity unless truly necessary; every step of the
branch deletes more than it adds or fixes a named program). Then the
mis-homes: eventfd out of poll.rs,
stdin and the output channels out of `Dev`, a socket file holding its
socket in place of socket.rs's table.

Order: /proc stays boot-made nodes, the proc-pid rows over them (a
router of its own cost +142 lines and find +1.4% for startup -5.3%,
2026-11-12, the measurements: it waits for the kernel's layer); then a
branch whose first commit is that trait, with the format bump the
64-byte record, the stored parent, and the kernel's layer need together;
if it loses, only the kernel's layer and the trait (if it measures)
stay.

Considered and not taken (so not proposed again without a new reason):

- **Holders found by a sweep, not counted** (no counts or handle; unlink
  only marks a file nameless; a sweep from the roots, open files,
  mappings' files, cwds, and roots, frees what none reaches, at memory
  run out with the failed frame's operation retried once, or at the
  wait for a command, or before `sysinfo` and `statfs`): the user's
  call, 2026-11-12 ("I don't like sweep"); counts free a deleted file
  at its last close, and a frame that can't be had ends as today.

- **An `Upper` struct mirroring the lower** (a slab of upper inodes, a
  table from lower inode to slot, entries keyed by directory and name):
  the inode-number indirection that lost in step 2, and lifetimes by
  hand. A node held by the entries naming it is the lookup.
- **Upper layers flushed per step, as an LSM tree** (a step's changes
  one small layer in the lower format, a stack compacted now and then):
  the kernel would gain the builder and merge (about 450 host lines),
  every lookup searches the stack, inodes need references across layers
  for links and renames, and open or mapped files keep mutable nodes
  anyway. A branch is a fork and a replay reaches any step without it;
  a step's changes, if asked for, are a step stamp on changed nodes.
- **Copying a lower file page by page** (block-level: a write copies
  only its page, `Data` a lower extent under a map of upper pages, with
  a truncation floor): file-level was chosen:
  simpler, docker's behavior, and agents mostly write a new file and
  rename it (editors, git, pip, dpkg) or truncate first. Its cost, to
  watch: a file written in place in an image (a SQLite database, a log
  appended to) is copied whole once, and counts whole against `-m`:
  in the OS-needs study's 79 tasks 4.0 MiB in all, logs appended to
  (the measurements, Image files changed in place).
- **One extent map over lower blocks and upper frames:** nothing beats
  L1's one compare and add for an unchanged file, and `Data` already is
  that map in two kinds (an extent, or a sparse map of upper pages).
- **Content-addressed blocks shared across images:** not wanted (the
  user, 2026-11-11). A VM maps a few contiguous host files; layers are
  OCI's unit of sharing, shared already.
- **Small files packed into shared pages:** breaks L2 (an mmap of one
  needs a copy) for about 6% of an image's bytes. Reopened only if most
  of a start's page faults are first touches of small files; then files
  ordered by directory within a layer, which keeps L1 and L2.
- **A directory's parent and an inode's dentry position in the index**
  (`Inode._pad` is free): with directory nodes kept, `..` is the
  node's parent and the dentry position is the node's; the index would
  need it only for node-less directories, dropped with (3) below.

- **Done as experiments, not adopted:** step 2, directories naming
  inode numbers (a parent an inode number, every named node in a table
  sized at boot, ENOSPC when full, as tmpfs), and the node embedding the
  index's `Inode` with one meta table (measured, not
  adopted; branches on origin). An
  added name holding its node's `Rc` already is the lookup.
- **One `Inode`, the index's and the node's:** the format's `Inode`
  holds mode, uid, and gid inline, mtime in ns (the importer multiplies
  tar's whole seconds: the `tar` crate ignores PAX's fraction), and each
  dentry its inode's type (4b5e470); and the node holds it whole, no
  field dead (`Files` above), a file's `size` its length.
- **(3), stat without a node: measured, not adopted** (2026-11-11;
  branches): the node
  path stays. A node is cheap to make and then reused, while the
  plumbing that avoids it (`Found`, a lookup's result a node or an
  index inode) is paid on every lookup: startup +1.4%, find +1.0%, git
  +0.9% as one codegen unit, and 100 kernel lines, to save 5.8 MiB of
  nodes on an 84,110-name walk with `lstat`. The last-prefix cache (B4)
  was that walk's -7.8%, but alone too it costs startup, find, and git
  about 1% (its fixed cost on every lookup, and each new prefix a miss).
  Node-less directories go with it.
- **The memory goal was eviction instead: measured, not adopted**
  (2026-11-12; a branch, the measurements): between
  commands, where the kernel gives frames back (`vmm::stdin_read`), a
  sweep of `NODES` dropping each clean file or symlink node it alone
  holds, 14 lines. On a SWE-bench django image's real steps it cost
  instructions (a walk again +0.32%, `git status` again +1.0%, the nodes
  made again) for heap the next steps reuse, never memory given back to
  the host (the kernel keeps its heap), and no task runs short of memory
  from clean nodes (the coordinator). Wakes if one does, or once the
  heap returns pages to the host. Its notes, for then: changed is
  computed, never stored (a lower-backed node is clean if its `Inode`
  equals the index's, 40 bytes compared, and its delta is empty: no flag
  for a dozen mutators to set, and a chmod back to the same mode is
  clean); clean file and symlink nodes are a cache, droppable when only
  `NODES` holds them; directory nodes stay (a child holds its parent
  weakly).
- **(3b), dropped** (through the design review, 2026-11-11):
  no node for an open unchanged file either. As proposed, an open file
  is (ino, its name as parent and dentry position, position, flags), only
  changed or new inodes in memory, by inode number (the `Inode`, the
  guest's pages, a directory's changes, an open count by hand), checked
  before the index, and a directory's parent and dentry position kept in
  its index inode for `..`, getcwd, and /proc/self/fd. After (3) only
  opened files make nodes, about 1 MB per 10,000 opens (a node is about
  175 guest instructions to make), against a table by inode number that
  lost twice (step 2: startup +4.9% to +23.8%), lifetimes by hand, and an
  OpenFile by dentry position. If density shows node memory matters: once
  image pages are immutable (the guest copying an image page on its
  first write), an unchanged node is a cache to drop and remake, with no
  table.
- **(4), objects out of the tree** (step 3, widened by the user): the
  tree holds stored files only, and an open file points to a stored
  file's node or to an object. Objects are anonymous files (pipe ends,
  sockets, eventfd, epoll: no name; `fstat` makes up ino and mode as
  Linux's anon_inode does), special files (a name that opens an object:
  a FIFO, a bound Unix socket, a device; the tree's entry holds it, and
  the Unix sockets' table by inode goes; an open of a socket's name is
  ENXIO, as on Linux), and pseudo files (/proc, answered by a router at
  path resolution from the process's state, no nodes made per lookup:
  one case in `resolve`, where the path enters /proc, and no lookup
  result of a kind of its own).
  The design review's shape (2026-11-11): the tree's `Kind` is File,
  Symlink, Dir, Dev, Fifo, and the bound Socket; an OpenFile holds a node
  or an `Rc<Object>` (Pipe, Socket, EventFd, Epoll, Stdin, Out: an `Rc`,
  as /proc/self/fd/N reopens the same object), which keeps an inode
  number (programs compare st_ino); no node, inode, or clock read per
  pipe (`fs::new_node` today: two allocations and a 1 us time step per
  `a | b`); /proc's router with `self` an alias of the pid, so
  /proc/<pid> is rows, not a mechanism (branch `proc-pid` on origin has
  exe, cmdline, stat, and status in 114 kernel lines, then 63 over the
  budget, for TUA-Bench's 034, 107, and 109), each file a snapshot made
  at open as maps is; procfs and dev not one file (no shared mechanism;
  Dev sits with the objects). It removes what the reviews (2026-11-06)
  found unnatural: a file's type kept twice, in the node's mode and its
  `Kind`, read in different places and disagreeing (fd 1 and 2 are FIFOs
  of kind Dev; a Unix socket's name reads as an empty regular file;
  eventfd and epoll are S_IFREG), so the mode is asked everywhere, with
  Linux's modes; /proc/self/fd/N two ways (a magic link instead: ProcFile
  and `procfs::in_fd_dir` go); a pipe's end a node rather than the open file's
  access mode, so FIFOs need a kind of their own; a bound Unix socket
  found by a global table.
- **(5), the guest's changes as a layer** in the layer format (`nook
  commit`): a walk of the tree's nodes (resolving a path makes a node
  for each component, so a directory with no node has nothing changed
  beneath it) fed to the existing builder, only when a
  workload (RL templates) asks. Then, with counts
  in hand, nodes without `Rc` (links and opens counted by hand).
- **Inodes split as kernels split them** (xv6's dinode and inode;
  Linux's ext4_inode, struct inode, dentry, and file): runtime fields
  (open counts, a pipe's or socket's object) stay in memory and lasting
  ones in place, since writing an open count into the image's inode page
  costs a page copy (measured, not adopted).
