# Files

The file system a program sees is the image plus its own writes: a tree
that starts as the image and fills in on first use, over the VM's own
disk, where files are written in place. No overlay, no host files, and
since it is the VM's memory, it forks with the VM. Pipes, sockets' readiness,
and polling live here too.

## Files (`fs.rs`, `fs/file.rs`, `fs/fd.rs`, `fs/pipe.rs`, `fs/pty.rs`)

One in-memory tree that starts as the image and fills in lazily: a
directory's entries are read from the image the first time it is used, and
a file's data is its pages on the disk: a file from the image is written
in its pages there, and its pages past them, or a new file's, are frames
of its own (`fs::Data`; mappings of the file map them: see memory.md). Deleting removes the node, so there is no overlay and no
whiteouts; a hard link is a second name for the same node, which counts
its names, and the tree, being guest memory, will fork with the VM. Inode
numbers are image entry indices (a hard link's are its first entry's),
then a counter; directory order is by
name, and `getdents64` resumes after the last name it returned, so
entries removed meanwhile (`rm -r` deleting as it reads) don't make it
skip others; `.` carries its directory's inode (glibc's readdir skips
inode 0 as deleted). `/dev/null`, `/dev/zero`, `/dev/random`, and
`/dev/urandom` (`getrandom`'s bytes, the same every run), `/dev/ptmx`,
`/dev/tty`, and `/dev/pts` (pseudo-terminals, below) are added at boot,
and `/dev/shm`, where glibc keeps POSIX semaphores (Python's
`multiprocessing`; joblib falls back to serial without it). The
devices seek to 0, as Linux's do (Python's `open(os.devnull, "r+b")`
checks that it can).

The tree is `fs.rs`; pipes, and in-guest sockets' streams,
`fs/pipe.rs`; pseudo-terminals `fs/pty.rs` (below); open files and their
syscalls are `fs/file.rs`, and each process's file table (fds, at
most 1024, else `EMFILE`; working directory; root, `/` until `chroot`,
where absolute paths start and `..` stops, as Terminal-Bench's
path-tracing tasks jail their program; umask; shared under
`CLONE_FILES` until exec, copied by `fork`) `fs/fd.rs`. Open files are
shared by `dup` and `fork`, offset included, as in Linux; each fd also
has a close-on-exec flag (`dup2` onto the same fd keeps it; `dup3` so is
`EINVAL`). An open fd a call names is an int: its register's upper half
is ignored (`fd::slot`, `fd::close`; Chromium's shared memory `mmap`
leaves garbage there).

fd 0 is `/dev/null`, or with `wl run -i` and in a live environment a
pipe whose reads ask the VMM (`READ`; `FIONREAD` on it is `ENOTTY`); the
whole VM waits for the answer, so nothing runs meanwhile and the run
doesn't depend on when input comes (poll says it is always readable). 1
and 2 write to the VMM's `STDOUT` and `STDERR`, kept apart as `docker
run` keeps them, each like a pipe, as without `-t`.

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
but empty files.

Pseudo-terminals (`fs/pty.rs`), as little as expect, tmux, and ssh's
password prompt need (Terminal-Bench's tasks and its tmux harness):
opening /dev/ptmx makes one and gives its master, and /dev/pts/N, which
(and its number) lives while either end is open, its terminal; each open is a node of its
own, as a pipe end is (`pty::End`), the terminal's sharing /dev/pts/N's
inode so that `ttyname` finds it. What is typed at the master is readable
at once (no canonical mode), `\r` as `\n`, echoed; ^C sends SIGINT to the
foreground group; the terminal's `\n` comes out as `\r\n`; termios and
the window size are otherwise only stored. Each way holds what a pipe
does, a writer then waiting. `TIOCSCTTY` only sets the foreground group
(there are no controlling terminals; `TIOCGPGRP` is `ENOTTY` until one is
set), and /dev/tty is the terminal on fd 0 (a known difference from Linux). The fd ioctls
(`FIOCLEX`, `FIONBIO`, ...) work on either end as on any file; other
terminal ioctls are logged as missing (`ENOTTY`). With the terminal closed the master reads `EIO`; with
the master closed the terminal reads end-of-file and writes `EIO`.
/dev/null is Linux's device 1:3, which glibc's `daemon()` checks (tmux's
server).

A pipe (`fs/pipe.rs`) holds 64 KiB, as Linux's (`pipe::CAPACITY`): a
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
spawns no worker without them). Only pseudo-terminals are terminals: on
anything else a terminal ioctl is `ENOTTY`.

A `socketpair` (Unix, stream or seqpacket; `net::socketpair`) is two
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

Some answers are fixed: `flock` and `fcntl`'s record locks always
succeed (one environment, few contenders; `F_GETLK` finds nothing in the
way), but a write lock on a file open only to read, or a read lock on
one open only to write, is `EBADF`, as on Linux (SQLite, closing a
read-only connection, deletes the WAL when it gets the lock), `statfs`
describes a tmpfs, `fallocate` is unsupported (callers fall back), and
`utimensat` sets the modification time and fails on a missing file
(busybox's `touch` creates one then).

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
symlink's target changes even with `AT_SYMLINK_NOFOLLOW`) change the
node as for root, with no permission checks (none are made anywhere, but
on changing ids, and `access(X_OK)`, which fails on a file with no
execute bit). Files are created as root, whatever ids a process took
(`processes.md`).

`/proc/self/exe` is a symlink to the running program's file, by the path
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
is read, each a link (`fd::links`; Chromium's crash reporter lists it,
and logged an error). `/proc/self/task` is a directory with a link
count, 2 and one per thread of the process (`proc::threads`), as
Linux's: Chrome's sandbox checks a process is single-threaded so. It
lists no entries, but a live thread's `TID` is there, an empty directory
(`proc::is_thread`; Chrome's sandbox waits for a stopped thread's to
go). `/proc/cpuinfo`, made at boot, is CPU 0 and, of its flags, only
SSE3's, `pni` (`fs.rs`; Debian's chromium launcher won't start
without it); `/proc/version` is uname's (LibreOffice's launcher takes
/proc for not mounted without it). `/proc/self/maps`, opened, is a file made then from the
address space (`mm::maps`: each mapping, its permissions, offset, and
file, by `fs::path_of`, which names a file whose first name is gone
`(deleted)`, and shared anonymous memory's, which has none, `/dev/zero
(deleted)`, as Linux does; glibc finds the main thread's stack there,
GraalVM's native images their heap). Those are the only files in
`/proc`. `renameat2` takes `RENAME_NOREPLACE` (uv installs so); neither
it nor `rename` moves a directory under itself (EINVAL).

`fs/poll.rs` has readiness: a pipe's end, or a socket's connected in
the guest, is readable with data or no writers left and writable with 4
KiB of room or no readers left (`EPIPE`; a pipe's write end then also
reports `POLLERR`, as Linux's does, whatever was asked: asyncio learns
from it that a child closed its stdin; a socket's doesn't, as on Linux),
an eventfd (a counter) readable with a count, a host socket as
`network.md` says, everything else always.
`ppoll`, `poll` (x86-64's, with a timeout in ms), `pselect6`, `select`
(x86-64's, with a timeval; neither writes back the time left), and
`epoll_pwait` report it, and wait (blocking, with a timeout in virtual
time) when nothing is ready; epoll's `EPOLLET` entries report what
became ready since their last look, or all that is ready if anything
that may unblock a thread happened since (`proc::notify`). On Linux each
new event is an edge, even on a file already ready (mio's waker writes
an eventfd it never reads, and tokio programs slept through it to their
timeouts); this reports more edges than Linux, never fewer.

`EPOLLONESHOT` entries report once. An entry holds its file weakly: once
the file is closed for good it is gone, so its fd, reused, can be added
again.
