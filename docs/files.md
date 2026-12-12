# Files

The file system a program sees is the image plus the program's own
writes. The image's files are mapped into guest memory at `LAYERS` and
never written: a file from the image is copied whole into the guest's
own frames the first time it changes. There is no overlay file system at
run time, because the host merged the image's layers into its metadata
once, when it imported the image. No host files are visible. Since the
whole tree lives in the VM's memory, it is copied along when the
environment branches. Pipes, sockets' readiness, and polling are
described here too.

As two layers, the image is the lower (read in place) and RAM the upper
(each directory's delta and the files copied up); in the code, "layer"
means an OCI layer only, one of an image's merged into its metadata.

## Files (`fs.rs`, `pseudo.rs`, `file.rs`, `fd.rs`, `pipe.rs`)

### The tree
One in-memory tree that starts as the image and fills in lazily. A
directory's names are the image's metadata's (its layers merged:
[images.md](images.md)), read in place, under the program's changes. A
lookup finds its one name by binary search and makes that vnode alone, so
running `/bin/sh` doesn't make busybox's 400 others, and a listing makes
none. A `Vnode` is Linux's in-memory inode; its body (`fs::Body`) holds
what its type needs (a file's pages, a symlink's target, a directory's
names, a FIFO's pipe, a device's number, a Unix socket's name). Its stat
(`meta::Stat`) has one shape in the image and in memory, so stat reads
one `Stat` whatever made it. Mode, uid, and gid are a place in one table
of the distinct triples (`fs::Fs.perms`), the image's first, as an image
has few, which keeps the metadata small.

A file's data is its pages: a file from the image is read in place where
the image is mapped, until its first change copies it whole into frames
of its own (`fs::Pages`). The first change is a write, a truncate (which
copies only the pages it keeps), or a write fault in a `MAP_SHARED`
mapping; never an open, as SQLite opens a database `O_RDWR` it then only
reads. A file's frames are a `Vec` by page index, 8 bytes of kernel heap
a page up to the highest written, so a hole far into a file costs its
slots, and a write whose slots don't fit in the heap is `ENOSPC`.
Mappings made before the copy keep the pages they had (I1, below).

Deleting removes the name (an image name is marked removed), so the
guest writes no whiteouts. A hard link is a second name for the same
vnode, cheap, as uv links packages from its cache. `renameat2` takes
`RENAME_NOREPLACE`; no rename moves a directory under itself (`EINVAL`).
Every call that takes a path walks it with `fs::walk`, following up to
40 symlinks, as Linux, and hands its end (the directory, the last name,
its place there, and its vnode if any) to the call, so the metadata is
searched once a name. A name of ".", "..", or "/" to make is `EEXIST`,
"" is `ENOENT`. `openat2` is `openat` with its `open_how`, and of its
`resolve` flags `RESOLVE_BENEATH` alone (GNU tar extracts with it; any
other is `EINVAL`): the walk then fails with `EXDEV` where it would
leave the directory, by "..", an absolute path, or a symlink's, and
into a process's /proc directory, whose magic links lead anywhere.

Inode numbers are the metadata's inode indices (the root is 1), then a
counter, so an image's are the same every run, and small (git keeps 32
bits of them). A directory (`fs::Dir`) is its children in the metadata,
sorted by name, plus what the program changed (`Delta`: the image's
names removed, and a map of the names added). It lists in order of name,
the same everywhere, and goes on after the last name it gave, so `rm -r`
deleting as it reads skips nothing.

A vnode made from the image is found by inode number in one table
(`fs::Fs.image_vnodes`), so a hard link's names find one vnode. It lives
while something holds it (an open file, a mapping, a cwd, a directory's
added names) or it has changed from the image (`Vnode::pin`); one merely
looked up is freed and made again next time. The last 16 image
directories made are kept a while (`fs::Fs.recent`), as fts opens each
directory twice. A vnode holds its parent (`fs::Name`); parents freed
with it go in a loop, not recursively, so 20,000 nested directories
don't overflow the kernel's stack.

Our layer over every image (`import::ours`, [images.md](images.md))
names /dev's devices (`/dev/null`, `/dev/zero`, `/dev/random`,
`/dev/urandom`, `/dev/ptmx`, `/dev/tty`, `/dev/pts`, `/dev/shm`, and
links into /proc/self/fd), /proc's constant files (below), sysfs's lists
of CPUs, and Picobox's init, `/pbox-init` ([environments.md](environments.md)),
32,768 bytes so no image's metadata changes with init's bytes. Its /dev
and /proc are opaque, hiding an image's own names there, as docker's
mounts do. A device's reads are chosen by its number (`pseudo::dev_read`);
`/dev/urandom` gives `getrandom`'s bytes, the same every run
([time.md](time.md)).

### Open files and fds

Each process has a file table (`fd.rs`), shared by its threads and
copied by `fork`, with its working directory, root (`/` until
`chroot`), and umask. Its fds grow as they open, up to its soft
RLIMIT_NOFILE, else `EMFILE` (`dup2` to one past it `EBADF`): Docker's
1,024 at first, raised by `prlimit64` up to the hard 524,288.
Pseudo-terminals (`pty.rs`: /dev/ptmx and /dev/pts/N) are two pipes and
a line discipline: a typed `\r` reads as `\n`, what is typed echoes,
^C is a SIGINT to the foreground group, and `\n` shows as `\r\n`.
There is no canonical mode (what is typed is readable at once) and one
session: termios (`TCGETS2`'s too, which glibc's `isatty` asks for,
its two speeds 38,400 always) and the 24x80 window size are kept only to be read
back, and a resize signals no one. `/dev/tty` opens the controlling
terminal (`ENXIO` with none). The terminal closed, the master reads
`EIO`; the master closed, the terminal reads the end and writes `EIO`.

An open file is its status flags (`F_GETFL`'s,
the one thing every kind has) and a `Backing` (BSD's `struct file` and its `f_type`, beside the vnode): a file of the tree (its
vnode and position, `Backing::File`), a directory
(its vnode, position, and listing's last name, `Backing::Dir`; the kind
fixed at the open), or an anon file no path names, which has no vnode, no
image inode, and no inode number of the tree's: a pipe's end, a socket, a pseudo-terminal's end, an eventfd, an
epoll, or an inotify fd, each kind's state its own. An anon file's fstat is made from its kind, as
Linux's anonymous inode answers (`OpenFile::anon_stat`): a pipe's end its
pipe's (`S_IFIFO` 0600, one number for both its ends, as Linux's: given
as the pipe is made by the counter that numbers the tree's new files too,
`fs::new_ino`, not its address, so a run's numbers don't depend on the heap's
layout and no kernel address shows), a socket its own (`S_IFSOCK` 0777,
counted too, its link `socket:[N]`; init's fds 0 to 2, the VMM's channels, too), a terminal's master the pipe it
reads's, an eventfd,
an epoll, or an inotify fd `S_IFREG` 0600, one name, no size, time 0, and one number for them all
(Linux's one inode), past any tree file's. A change of its mode, ids,
or time (`fchmod`, `fchown`, `futimens`, or the same through its
/proc/self/fd/N) succeeds and keeps nothing (logged; GNU
`touch -` sets stdout's time), where Linux's pipefs, sockfs, and devpts
change theirs and its anonymous inode, an eventfd's or an epoll's, is
`EOPNOTSUPP`.
What a kind of file can't do fails as Linux's (a directory's read, /proc's too, and an open to write
are `EISDIR`; an epoll fd's read and write `EINVAL`), never a silent end
of file or a write taken. An open file keeps the flags `F_GETFL` gives,
as Linux's: the access mode and status flags, not open's own (`O_CREAT`,
`O_EXCL`, `O_TRUNC`, `O_NOCTTY`, `O_CLOEXEC`), and `O_LARGEFILE`. Open
files are shared by
`dup` and `fork`, offset included, as in Linux; each fd also has a
close-on-exec flag (`dup2` onto the same fd keeps it; `dup3` so is
`EINVAL`). An open fd a call names is an int: its register's upper half
is ignored (`fd::number`, and `close_range`'s bounds and flags; Chromium's shared memory `mmap` leaves garbage there). A closed
fd is out of its slot before its file drops (`close`, `close_range`, at
exec and at the process's end, and `dup2` or `dup3` over it, which puts
the new file in first): the drop
may walk `/proc/self/fd/N` to it (a terminal's last close removes its
`/dev/pts/N`), and finds it closed or the new file, never the one
dropping.

### Copy calls

`sendfile`, `splice`, and `copy_file_range` (cp tries it first) copy
between fds as a read and a write a page at a time: from a regular
file on to the count, a short read or write, or Linux's most a call
(`MAX_RW_COUNT`, 2 GiB less a page, which ends a sparse file's huge
count), so cp copies a file in one call; one page from anything else
(GNU grep drains its input into `/dev/null` with `splice`). An error
once some bytes moved is the next call's, as a `writev`'s. A copy of
a file into itself is `EINVAL`, whatever the ranges (Linux's
`copy_file_range` refuses only ranges that overlap): else
the copy would read what it wrote. A file's
position moves by what was written, and a pipe in, to a stream out
(a file or `/dev/null` takes all), is peeked at (MSG_PEEK) and gives
up only what was written, the rest left there, as
Linux's (a terminal that takes half its room: `splicepart.rs`; a socket
or terminal in is read, its bytes past a short write lost); a read takes
no more than a pipe or socket out has room for (with none, it waits as
a write would, for its reader). One into a pipe with
no reader, or a stream shut for writing or whose peer closed, is
`EPIPE` and SIGPIPE before the read, its input left as it was, as
Linux's (here before even an empty input is waited for). `readv`
and `writev` take the buffers in turn and stop at a short transfer, as
Linux does: a socket takes what it can, and the program writes the rest.
More buffers than UIO_MAXIOV (1,024) are `EINVAL` before any is read (a
msghdr's, `EMSGSIZE`), as Linux's.

### FIFOs

A named pipe (`mknod`, `mkfifo`: valgrind's vgdb) is a vnode holding a
pipe, whose opening gives one of its ends (`pipe::open_fifo`), an anon file
with no vnode of its own, as a pipe2 end. Opening
doesn't wait for the other end as Linux's does, but until a writer has
opened a read waits rather than ending, and until a reader has a write
goes in rather than failing. A new pipe starts once both ends have
opened and all have closed, as on Linux, and not before: a writer done
before the reader opens (`echo hi > p & cat p`) leaves what it wrote,
then the end, as Linux's waiting open would. `mknod` makes an empty
regular file too, of type `S_IFREG` or 0 (Python's `os.mknod(path)`), and
nothing else (a device or a socket is `EPERM`, logged as missing).

### Pipes

A pipe (`pipe.rs`) holds 64 KiB, as Linux's (`pipe::CAPACITY`): a
write of up to 4 KiB goes in whole or waits for room (`EAGAIN` with
`O_NONBLOCK` or `MSG_DONTWAIT`), a larger one takes what fits if it may
not block or is over 1 MiB (`pipe::WHOLE_WRITE`), and all of it, past
the 64 KiB, if it may and there is room (a syscall can't
wait halfway, and Wine's client fails on a short write to its
server). A buffer such a write grew past 256 KiB shrinks back to 64 KiB
once a read leaves it under that, its room back to the heap; past 256 KiB only, so a pipeline's
writes don't grow and shrink it each time it fills. With no bound on
what waits for room, a writer running ahead of its reader would fill memory, and
`yes | head` would never let `head` run (the scheduler switches only when a thread
blocks). Writing with no readers left is `EPIPE` and SIGPIPE to the
writer (`signal::sigpipe`; a `send` with `MSG_NOSIGNAL` gets none); a
read blocks while the
pipe is empty and has writers (or fails with `EAGAIN` with `O_NONBLOCK`,
set at open, by `fcntl`, or by `ioctl(FIONBIO)`), but one of 0 bytes is
0 at once; `ioctl(FIONREAD)` says
how much a read would get from a pipe or a socket connected in the guest
(the JDK's `available()` asks a pipe), and is `ENOTTY` for anything else
(glibc's resolver asks a UDP socket, and copes; an answer of 0 broke
it). `ioctl(FIOASYNC)` and
`fcntl(F_SETOWN)` succeed, though no SIGIO ever comes (nginx's master
spawns no worker without them). A terminal ioctl is `ENOTTY` on
anything but a pseudo-terminal (every `isatty` asks one: not logged).
A socket's own ioctls are network devices', those the JDK asks
([network.md](network.md)); the rest (`SIOCGIFHWADDR`, which Wine's `ipconfig`
asks) are `ENOTTY` too, logged as missing.

### Socketpairs

A `socketpair` (Unix, stream or seqpacket; `socket::socketpair`) is two
connected sockets, as [network.md](network.md) has them, over two pipes, one each
way: an end (its `PipeEnds`) reads one buffer and writes the other, where a
pipe's read end has only the first and its write end only the second. A
Unix socket's pipe also keeps each write as a message, its shape
(`pipe::Shape`) saying how a read takes them: a pipe's, a FIFO's, a
pty's, or a loopback connection's has none (`Bytes`), a Unix stream's
reads on through them (`MessageStream`), and a seqpacket, datagram, or netlink
socket's takes one (`Packets`). A message keeps its length, the files it passed (`SCM_RIGHTS`,
from `sendmsg`'s control messages, at most 253 a send as Linux's, one
more `EINVAL`), and the sender's pid, uid, and gid.
A pipe's drop drops its messages' files; one dropped inside another's
(a socket passed in a message of a socket passed in turn, as deep as a
program chains them) leaves its files to the outermost, which drops them
in a loop, not each inside the other (`pipe::PASSED`: a chain of 20,000
overflowed the kernel's stack).
`recvmsg` gives a message's files with its first byte, each a new fd, as
control messages, and the sender's credentials (`SCM_CREDENTIALS`) if
the reading end set `SO_PASSCRED`; what doesn't fit in the control
buffer is dropped, `MSG_CTRUNC`. A stream read goes on through messages
up to one with files and through it, as Linux's, and stops before
another sender's if credentials are asked for; a peek copies as far and
passes nothing (Linux's passes the next message's as new fds); a packet read takes one message and drops the rest of it,
and a packet write goes in whole. Python's multiprocessing, PyTorch's
DataLoader, and headless Chrome's processes pass fds so (Chrome finds a
zygote child's pid in its credentials). The rest (`getsockname`,
`getpeername`, `getsockopt`, `shutdown`, which Python's asyncio asks of
its self-pipe's ends) is as for any socket.

### Times

A vnode keeps one time, in nanoseconds (stat's atime and ctime say the
same): set when it is made, written, or truncated, or for a directory
when a name is created, linked, renamed, or unlinked. Without it, `git
status` missed a same-size edit (its index trusts the times) and `make`
rebuilt nothing; nanoseconds because virtual time moves slowly (a
session can sit within one second), and build tools compare to the
nanosecond. A file's blocks are counted from its size, in 4 KiB as a disk
allocates them, holes too (a symlink, none), so `ls -l`'s total is as docker's. `statx` is
`stat` in its form, and marks an image file's vnode not changed (`Vnode::is_as_image`)
with `STATX_ATTR_NODUMP`, the mark init's `dump --changed` reads
for a RUN's layer ([running.md](running.md)). `fchdir` is as Linux's, and `close_range` closes
(its flags aren't there). `chown` and `chmod` (and `fchmodat2`, which
glibc tries first, and which takes `AT_EMPTY_PATH` for an fd itself,
as `fchownat` and `utimensat` do, each then as `fchmod`, `fchown`, or
`futimens` of it; a
symlink's mode can't change, `EOPNOTSUPP` as Linux's; an older glibc
opens the link with `O_PATH | O_NOFOLLOW` to ask, which opens it, where
without `O_PATH` a final symlink with `O_NOFOLLOW` is `ELOOP`) change the vnode as
for root, with no permission checks (none are made anywhere, but on
changing ids, and `access(X_OK)`, which fails on a file with no execute
bit). A new file is its creator's (effective uid and gid), its group the directory's if that is set-group-ID, and a directory made there set-group-ID too (`fs::create`).
See [processes.md](processes.md).

### /proc

`/proc`'s files are made by the kernel (`pseudo.rs`) as each is looked
up, but for the constant ones, which our layer holds as files. Values
are fixed or made up where noted. What is there:

- `/proc/self`, a link to the running process's number.
- `/proc/<pid>` for each process, running or not yet reaped: `exe`,
  `cmdline`, `comm`, `stat` (Linux's 52 fields: pid, name, state,
  parent, group, session, and thread count; the rest 0), `status`
  (Name, State, Tgid, Pid, PPid, Uid, Gid, Threads, CapBnd), `mounts`
  and `mountinfo` (links to /proc's). Its `maps`, `fd`, and `task` are
  only the running process's. This is what procps's `ps`, `pgrep`, and
  `pkill` read.
- `exe`: the program's file by the path exec found it, symlinks resolved,
  " (deleted)" once its names are gone.
- `comm`: the basename of the path exec was given (a script's, not its
  interpreter's), or what `PR_SET_NAME` set, cut to 15 bytes.
- `fd/N`: followed, it is fd N's file itself, not its path walked
  (bash's `<(...)` hands a pipe on as `/dev/fd/N`); a socket's, an
  eventfd's, or an epoll's opens as `ENXIO`. Read as a link, it is the
  file's path or `pipe:[ino]`, `socket:[ino]`, `anon_inode:[ino]`.
- `task`: a link count of 2 plus one per thread, and each live thread's
  TID as an empty directory; it lists nothing.
- `maps`: made from the address space at an open's first read.
- `meminfo` (made up: the kernel heap's room and sysinfo's RAM, swap and
  caches 0) and `uptime` (the virtual clock, idle 0), made at each lookup.
- Constant: `cpuinfo` (CPU 0, `Picobox virtual CPU`, only the `pni`
  flag), `version` (uname's), `stat` (fixed: times 0, btime 2026-01-01),
  `filesystems`, `mounts` and `mountinfo` (a tmpfs at / named overlay,
  and /proc, /dev, /dev/pts, /dev/shm, as docker mounts them),
  `net/dev` and `net/route` ([network.md](network.md)),
  `sys/kernel/pid_max` ([processes.md](processes.md)), and
  `/sys/devices/system/cpu/possible`, `present`, and `online` (each `0`).

### Polling

`poll.rs` has readiness: a pipe's end, or a socket's connected in
the guest, is readable with data; with no writer left a pipe's read end
is hung up (`POLLHUP`, readable only while data is left), a socket's
readable to its end and `POLLRDHUP`, and `POLLHUP` too once it is
shut both ways, by either side (subprocess and asyncio read to a child's
hangup), as Linux's; it is writable with 4
KiB of room, no readers left, or shut for writing (`EPIPE`; a pipe's write end then also
reports `POLLERR`, as Linux's does: asyncio learns
from it that a child closed its stdin; a socket's doesn't, as on Linux),
a stream socket never connected hung up (`POLLHUP`) and writable, as
Linux's, an eventfd (a counter) readable with a count, an inotify fd never
(its watches refused), a host socket as
[network.md](network.md) says, everything else always. As on Linux, poll and epoll
report `POLLERR` and `POLLHUP` whether asked for or not (a one-shot
epoll entry only until it reports), and select counts either as
readable.
`ppoll`, `poll` (x86-64's, with a timeout in ms), `pselect6`, `select`
(x86-64's, with a timeval; neither writes back the time left; their
sets on the stack, FD_SETSIZE's 1,024 bits each, with `n` cut to
1,024, as Linux cuts it to its table's size, so no bit past it is read;
past 1,024 with an fd past it open, `EINVAL`, logged, where Linux reads
on), and
`epoll_pwait` report it, and wait (blocking, with a timeout in virtual
time) when nothing is ready: the dispatch turns each one's timeout (ms,
timespec, or timeval) into ns and passes its mask's address, and
all wait in `poll::found_or_wait`, with a mask as `rt_sigsuspend`
([processes.md](processes.md)). poll's nfds past RLIMIT_NOFILE (its soft limit,
1,024 at first) and epoll_wait's maxevents outside 1 to INT_MAX / 12 (an int;
glibc widens -1 with its sign) are `EINVAL`, as Linux's. select walks
its sets a byte at a time (Linux's, a word), looking at each fd wanted
in any of them once, and none of the bytes' bits past `n`; the first
host socket the walk meets asks the host about all of the sets' at once
(`poll_ready`), before its own look. Epoll's
`EPOLLET` entries report what
became ready since their last look, or all that is ready if an event
came since, by the file's own count of what ever arrived
(`OpenFile::events`): a host socket's edges the VMM saw
([network.md](network.md)), a pipe's writes to what the file reads and the reads
of what it writes that made room (`Pipe`'s `writes` and `reads` counts: an
in-guest socket's and a terminal's pipes too; two counts, so a reader's
own reads are no edge of its), an eventfd's writes, a listener's
connections. On Linux each new event is an edge, even on a file already
ready (mio's waker writes an eventfd it never reads, and tokio programs
slept through it to their timeouts), so an eventfd, and a pipe's or an
in-guest socket's read side, is waited on even while readable; another
file's event is no edge of this one's, as on Linux, nor is a write of
nothing to a pipe or a stream socket, which returns 0 before it looks
for a reader (`pipe::write`, Linux's `pipe_write`). A writer told it is
writable, then filled to `EAGAIN` before it looked again, is told again
once a read makes room (Go's netpoller and tokio write so). (A pipe's write side has a
key of its own, `pipe::write_side`, apart from its read side's:
always waited on, it is woken by its last reader's close (asyncio
watches a child's stdin for `EPOLLIN` alone, beside its self-pipe, to
see the `POLLERR` of the child closing it) and by a read only where a
writer may lack room, under `PIPE_BUF` free or a seqpacket's message, so
a read gives a writable pipe no edge, as on Linux; a Unix stream's
writer is not woken when its reader takes a whole message, where
Linux's is.) An
epoll is itself waited on: its waiters name its key (`Key::Ino`,
by its number), and every `epoll_ctl` that changes the set
wakes them (`wait::wake`, no file's count moved, so no `EPOLLET`
entry takes it for an edge), so a thread blocked in `epoll_wait` looks
again at a file another thread added, changed, or removed, and waits on
what the set holds now, a host socket's channel too (tokio registers a
connection from a worker while its driver waits).

An epoll is readable (`POLLIN`, never `POLLOUT`, as Linux's) while any
of its live entries is ready for what it asks (`Epoll::ready`): an epoll
in an epoll, or in a poll, looks at its entries so, waiting on what they
wait on and on its set's key, so an idle outer wait stays idle and an
inner file's event wakes it (Electron's embed thread waits so on
libuv's epoll). An epoll can't watch itself (`EINVAL`). A loop or a deep
chain is accepted, where Linux's `epoll_ctl` is `ELOOP`: the look goes 4
epolls deep at most (`MAX_NESTS`), past that never ready (logged as
missing), and one that comes back to the epoll whose wait is looking
(its set held) finds it not ready, so a loop never recurses past the
cap.

`EPOLLONESHOT` entries report once (Chromium fails without them). An
entry holds its file weakly: once the file is closed for good it is
gone, so its fd, reused, can be added again. The dead entry is removed
by an `epoll_pwait` that comes to it in its one pass (then with every
other dead one; one that finds none sweeps nothing), or at an
`epoll_ctl` naming its fd (another file's now), which then sweeps every
dead entry out, so a set never waited on doesn't keep them; any other
`epoll_ctl` sweeps nothing, as one sweeping the set on every call would
be quadratic in the registrations.

## In the image and in RAM

Where each part of a file lives: in the image, read in place, until a
change copies it to RAM.

### Vnodes

Every vnode is what the image has of it plus what the run changed,
whatever its kind:

| Kind | In the image | What copies it | In RAM |
|---|---|---|---|
| a file's data | its extent, by the `meta::Inode`'s `off` and `size` (`Pages::Image`) | its first change, a write, a truncate, or a write to a shared mapping (`Vnode::copy_to_ram`) | its pages, copied at once (a truncate's, those it keeps: `Pages::Ram`) |
| a directory's names | its range of dirents | a name added or removed | a flag byte per image name removed, and a map of the names added |
| a symlink's target | its target in the names | never: a new target is a new symlink | a new symlink's target |
| its `Stat` | the image inode's, copied whole into the `Vnode` as it is made | its first change: a chmod, chown, time, or count of names (`fs::pin_mut`), a write's or truncate's size and time (`copy_to_ram`); both pin it | the `Vnode`'s, kept from then on |

A vnode the run made has nothing in the image. A vnode is one
`Vnode`, and names are only entries: a hard link is two entries naming
one vnode, a rename moves an entry. The image keeps two invariants the
kernel's speed rests on, and one that the copy to RAM and checkpoints
rest on:

- **L1. A file in the image is one extent** (`off` and a length): page i is
  arithmetic, no lookup.
- **L2. An image page is a mapping page** (each file from a page
  boundary): mmap maps it in place, and reading it copies nothing.
- **I1. The image is never written** (built): the guest copies a
  file whole to RAM on its first change (as overlayfs's copy-up does, but
  at the change, not the open: an `O_RDWR` open that never writes
  copies nothing), and the host maps the image
  read-only, so all a run changed is in RAM, none of it hidden in
  the host's copies, and a stray write ends the run ([vmm.md](vmm.md)). A file's
  data is its extent in the image or its pages in RAM, never a mix: no
  truncation floor (a truncate to 0 is an empty file in RAM), and a
  mapping made before the copy keeps the old pages (a `MAP_SHARED`
  one those it mapped, a private one all of them), as overlayfs's does.

### Three kinds of state

Three kinds of state, by where they live:

| | What | In a commit | In a checkpoint |
|---|---|---|---|
| **In the image** | never changed: an image inode's number and type (chmod can't change `S_IFMT`, so the type an image dirent keeps beside the number holds while it is visible), a file's extent, a symlink's target (a new target is a new symlink, so symlinks are never copied), an image directory's first parent | no | no |
| **In RAM** | the run's file-system content, copied from the image or created: an image inode's `Stat` (a 32-byte record: the `Stat`, where its data is, a directory's parent) copied once, whole (its perm, nlink, mtime, size), a file's contents copied whole, a directory's names as a delta (a flag byte per image name removed, and a map of the names added), new vnodes and their data | yes | yes |
| **Runtime** | running processes' state: a vnode's count of holders (which decides its life), opens, mappings, cwd and root, deleted-but-open; open files (position, flags, cursor); fd tables; pipes, sockets, eventfd, epoll, special files' objects; frames and mappings; caches (`/proc`, `fs::Fs.recent` and `image_vnodes`) | no | yes |
