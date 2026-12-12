# Files

The file system a program sees is the image plus its own writes: a tree
that starts as the image and fills in on first use, over the image's
pages, mapped into guest memory at `LAYERS`, never written: a file from
the image is copied whole into the guest's frames on its first change.
No overlay file system at run time (the host merged the layers into the
image's metadata, once, at import), no host files, and since it is the VM's
memory, it branches with the VM. Pipes, sockets' readiness, and polling
live here too.

## Files (`fs.rs`, `pseudo.rs`, `file.rs`, `fd.rs`, `pipe.rs`)

### The tree

One in-memory tree that starts as the image and fills in lazily: a
directory's names are the image's metadata's (its layers merged:
`images.md`), read in place, under the program's changes; a lookup finds
its one name there by binary search (`fs::lookup_one`; below) and makes that
vnode alone, so running `/bin/sh` doesn't make busybox's 400 others
(startup 0.9M to 0.1M guest instructions), and a listing makes none; and
a file's data is its pages: a file from the image is its pages where
the image is mapped, read in place and never written, until its first
change copies it whole into frames of its own, as a new file's are
(`fs::Pages`, the vnode's methods over it; mappings of the file map them:
see memory.md). Its frames are a `Vec` by page index, 0 for a page it
has none of: 8 bytes of kernel heap a page up to the highest one
written, so a one-page file's map is 8 bytes (a `BTreeMap` leaf was
192), and a hole far into a file costs its pages' slots: a write whose slots wouldn't fit in the heap's room left is ENOSPC (a known difference from Linux). The first change is a write (`write`, `pwrite`,
`writev`, `pwritev`, a `splice` or `sendfile` into it), a truncate (`ftruncate`, or
`truncate` by path, a symlink followed: stress-ng's hdd), which copies
only the pages it keeps (none for a shell's `> file`), or a write fault
in a `MAP_SHARED` mapping; never an open, as SQLite opens AppWorld's
129 MiB of databases `O_RDWR` and only reads them. A file's data is then
the image's pages or its frames, never a mix, and pages mapped from the
image before the copy stay as they were, every page of a private
mapping made before it (a known difference from Linux, as overlayfs's do). `read` and `write` copy a page at a time,
the vnode borrowed to find (or make) each page but not
while copying it (`fs::read`, `fs::write`): the program's buffer may be a
page of a mapping of the same file not touched yet, whose fault borrows
the vnode. A `Vnode` is Linux's in-memory inode, BSD's vnode (a `match` on its body where BSD has an operations table); its `meta::Inode` is the
image's on-disk record, ext2's `ext2_inode`. Its body (`fs::Body`) holds what its type needs
(a file's pages, a symlink's target, a directory's names, a FIFO's pipe,
a terminal); the mode holds the type (`from_image` takes the kind from
it). A Unix socket's name (bind's) is `Body::Socket`, holding its
socket weakly: a connect follows the name wherever it goes (renamed,
linked), a closed socket's name is a dead link (ECONNREFUSED, as
Linux's), and it opens as nothing (ENXIO, as Linux's). A vnode holds its number and its `Stat`
(`meta::Stat`, the `meta::Inode`'s first 24 bytes: one shape in the image
and in memory), an image file's vnode's copied from its image inode when it is made, a new vnode's set then: its mode and ids (`perm_index`, a place in the
table of distinct (mode, uid, gid), below), link count, time, and size (a
file's or a symlink's length, a directory's count of children in the
metadata, which stay as the metadata has them: none for a directory the
program made; the kernel never reads a directory's), so stat reads one `Stat` whatever made it (`file::stat`).
The rest of an image inode is the body's where it needs it: a file's
first page in the image while its pages are there (`Pages::Image`), a directory's children
in the metadata, as a slice made with the vnode, and the first one's place among
the dirents (`Dir`), a device's number (`Body::Dev`; a terminal's comes
from its pty, `pty::rdev`). An image inode's `parent` stays in the metadata: a
vnode's parent is its `Name` (below), and a directory nobody holds is as
the image has it, never moved (one moved is held by its new parent's
names), so its `..`, and the vnode made for it, read its image inode's
(`Found::into_dir`, `Found::parent`); a file's is 0 (no inode) in the
metadata, its parent the directory its name was found in. The `meta::Inode` is 32 bytes (its `Stat`, `off`, `parent`), 128 a page: its mode, uid, and gid
are one `u32`, a place in a table of each distinct (mode, uid, gid), as
an image has few (12 to 40 in the 64 on the test host: `images.md`; metadata -10 to
-11%). One table for the image's and the run's (`fs::Fs.perms`): the
metadata's triples first, copied at boot, then each one a chmod, chown,
or new vnode makes that isn't there, appended (`fs::intern_perm`, a scan;
`Vnode::perm`, `set_perm`), so an image inode's perm and a changed one's are one
type. A walk takes an unheld image name's type from its dirent
(`Found::Image`'s `ty`; a parent's is a directory), not through its
record and the table: that read cost startup +0.86% and rm conda
+1.80%. A
64-byte one, with the runtime fields a vnode needs (holders, a delta's
handle) in the metadata too, was not taken: 31% more metadata for zeros no
image has (python:3-slim's 441 to 580 KB), and an in-memory `Vnode` past
its 128-byte heap class (136 bytes). Deleting removes the
name (an image name is marked removed), so the guest writes no
whiteouts; a hard link is a second name for the same vnode, which counts
its names (a file whose names are all gone, though open, isn't linked
again: ENOENT, as Linux's `linkat` without O_TMPFILE; nor is a file of
/proc or an anon file, a pipe's end through /proc/self/fd/N: EXDEV, as
Linux's other file systems, where a pipe's write end named in a
directory would stay open for good), and the tree,
being guest memory, will branch with the VM. Hard links are common: a
SWE-bench task makes about 6,766 at the median, as the uv Harbor's
adapter adds links packages from its cache, so `link` must be cheap
(measured over agents' runs on Linux); a `uv venv` then `rm` makes 763.
Every call that takes a path walks it with `fs::walk`, from the cwd or
a dirfd's, or the root's for an absolute path (its dirfd ignored, open or
not, as Linux's), following the symlinks on
the way (40 in all, as Linux; the only place one is followed), and one
at its end if the call follows it (a lookup's trailing slash does, and
wants a directory; one on a name unlink, rmdir, or rename changes is
`ENOTDIR` unless it names a directory, a symlink not followed, as
Linux's), and hands where it ended to the call: the directory, the
last name, that name's place there (the metadata's child it is, there
or removed, or the added names, where a new one goes), and what it names,
if anything (`fs::Found`): a vnode, or an image file none holds, by its
image inode, its vnode made only for a call that wants one. The walk passes
through directories the same way: a directory none holds is
searched from its image inode, as the image has it, and nothing is made for
it; its vnode is made by a call that wants the directory (an open or a
chdir of it, through `WalkEnd::vnode`; a name made or removed in it,
through `WalkEnd::dir`), its parent's from its image inode, as one none holds
was never moved. No name is made in a removed directory (`ENOENT`, as
Linux's: rmdir counts its names 0), as a name there, holding it as its
parent while it held the name, would never be freed. A lookup takes the
vnode (`fs::lookup_at`); stat, statx, access, and readlink of a path take
what it names (`fs::found_at`) and read an unheld image file's image inode in
place (`fs::image_inode`), making no vnode for it (`find / -xdev -ls` in ubuntu: 8,759
kernel allocations to 2,548), and the removal of such a file's last
name only unnames it (`fs::remove`: none of it but the name changes); a call that makes or
changes a name takes the place too (`fs::create`, `link`, `remove`,
`rename`), so the metadata is searched once a name. The metadata never changes, so a place stays good
while other names come and go (rename's two, across its removal of what
was there). The walk hands its end to a closure rather than returning
it, so that a lookup builds nothing it doesn't use (returned, the walk's
end had cost every lookup about 20 instructions).
But a closure makes a copy of the walk (4 to 6 KB of text), so only the
calls on measured paths have their own: the lookups behind open, stat,
access, and readlink (`lookup_at`, `found_at`), open's create
(`find_or_create`), exec's (`program_at`), and unlinkat (rm conda +3.58%
through the shared copy). The eight others that change a name (rename's
two, mkdir, mknod, symlink, link, a Unix socket's bind, and a pty's
/dev/pts/N made and removed) share one: `fs::walk_to`
(from a dirfd) and `walk_from` (from a directory) return the end. None
of them follows a symlink at the end, so its name is the path's own
last (`fs::last_name`), and the end borrows the path; fs.rs's `walk_arg`
lends it to the call rather than moving it out of the `Result`, which
copied it whole. A
path with no last name to make is one Linux has there: ".", "..", and
"/" make `EEXIST` (`mkdir`, `symlink`, `link`, `mknod`; tar makes "."
first), and a Unix socket's `bind` `EADDRINUSE`, as Linux's; unlinking
or renaming one is `EINVAL` (Linux's `EISDIR`, `ENOTEMPTY`, or `EBUSY`); "" is `ENOENT`, and so is
following a symlink to "" (made, unlike Linux's). A process's names in /proc are none to make (`ENOENT`)
or remove (`EPERM`), as Linux's. A path in /proc, /sys, or /dev that a
call fails with `ENOENT` is logged; for the calls through `walk_to`, only
where the walk itself fails.
Inode numbers are the metadata's inode indices (a hard link's two names
in the image are one image inode there, and one vnode; its image inode 0 is empty,
as 0 is no inode, which glibc's readdir skips, so the root is 1), then a counter
from there, so an image's are the same whatever a run did first, and
small (git keeps 32 bits of them). A directory is an overlay
(`fs::Dir`): its children in the metadata, sorted by name and read where
they are mapped; and, made on the first change, what the program changed
(`Changes`: the image's names removed, by position, and a `BTreeMap` of
the names it added, to their vnodes; an image name there is one removed
and named again, to another vnode); a directory the program made has only
the added names. An added name is kept with its first eight bytes as a
number (`meta::key`), and the map compares those first, as the metadata
compares its dirents, so two names of up to eight bytes never compare
their bytes (a memcmp call per compare had been most of the cost of
looking up or adding a name); a lookup borrows the
name it looks up, copying nothing (`fs::Named`). Pointers to the vnodes made of the
image's inodes are one table for the whole tree, by the image inode's place in
the metadata, its inode number (`fs::Fs.image_vnodes`, slot 0 unused; 8 bytes for each of the metadata's image inodes, off the
heap: `memory.md`), each there while it lives, so a hard link's names,
one image inode, find one vnode, and a vnode made twice can't free its
pages twice. Only the image's vnodes are found by number: a file the run
made, past the image's numbers, is found by its path or through its
holders (a directory's added names, an open file, a mapping), never by
its number: nothing in the kernel asks for one. A slot holds no count of its own: a file merely looked up
(a call that took its vnode and let go: `lookup_at`) is freed when its last holder (an open
file, a mapping, a cwd, a directory's added names) lets go, its `Drop`
clearing the slot, and the next lookup makes it again from its image inode.
A directory none holds is freed so too, unless it has changed. A
file at its first change from the image, and a directory at its (a name
added or removed, its time: `name_it` and `unname` go through
`pin_mut`), is held by its slot too (`Vnode::pin`), until its last name goes (a directory, its
one name): a change goes through one of two places, `copy_to_ram` for its
data and `fs::pin_mut` for its stat (mode, ids, time, count of names),
and in a debug build a vnode freed unkept that differs from the image's
(its stat, pages copied to RAM, or a directory's changed names) panics, so
a path that forgot is caught. The last 16 image directories made are held
a while (`fs::Lookup.recent`): fts (rm -rf, find) opens each directory it reads
twice, closing the first fd before the second, and each was made twice
(rm conda about +4%). The ring is also why an open rarely remakes the
ancestors of the file it opens: of 28 workloads (the base images'
commands, pip, git and `import django` on a SWE-bench django image),
only git status and git checkout, which walk /testbed, remade many
(about 3,200 each). A vnode an open makes and its close drops costs
about 219 guest instructions (a directory's 43), at most 0.7% of a
workload (grep's). A vnode holds where its name is (`fs::Name`: the
root's; `In` a directory, its parent, strong, and the place among its image
names of the dirent it was found by;
or none, an anon file's, /proc's, shared anonymous memory's, which nothing
can link or name), so a directory freed is never a parent gone; the
parents a vnode alone held go as it does, in a loop, not each inside its
child's drop (20,000 nested directories removed from the bottom overflowed
the kernel's stack: `deepdirs`). A lookup tries the added names, then
binary-searches the metadata's children (the last position found first,
then the one after it, as rm -rf and find look up a directory's names in
the order they read them: a held directory's `hint`, and one none holds the slot of its image inode's
place modulo 256 in `fs::Lookup.hints`, its image inode and the position; with no
hint for those, git status was +1.8%), comparing each dirent's first eight name bytes (`meta::key`,
kept in the dirent, bbtree's inline keys) before the name, and goes from
the dirent's image inode to its vnode in the table, if one lives (made there
by the call that wants it, if not; an image symlink's target borrowed
from the metadata, not copied, and one on the way read from its image inode,
its vnode not made). A directory
lists in order of name, the same everywhere: `getdents64` merges the
metadata's children with the map (one with no changes lists the
metadata's alone, no merge: `Dir::list`), giving inode number and type from the metadata's
dirent for an image name (reading no image inode, making no vnode), and goes on
after the last name it gave (`Backing::Dir`'s `last_name`; from the start, counting, once
lseek moves it, not a read that failed), so entries removed meanwhile (`rm -r` deleting as
it reads) don't make it skip others, and a name added meanwhile is
listed if it sorts after that one. A directory's link count is kept on
its vnode (the metadata's, then one more or fewer as a subdirectory is named
or not); `.` carries its directory's inode number (glibc's readdir skips inode
0 as deleted). `/dev/null`, `/dev/zero`, `/dev/random`, and
`/dev/urandom` (`getrandom`'s bytes, the same every run; a write mixes
into the generator, `time.md`), `/dev/ptmx`,
`/dev/tty`, and an empty `/dev/pts` (pseudo-terminals, below), `/dev/shm`,
where glibc keeps POSIX semaphores (Python's `multiprocessing`; joblib
falls back to serial without it), /dev's links into /proc/self/fd, and
/proc's constant files, `cpuinfo`, `version`, `stat`, `filesystems`, and the
mount table (below), sysfs's three lists of CPUs (below), and `net/dev` and `net/route` (`network.md`), `sys/kernel/pid_max`
(the tids' ceiling, `processes.md`), and the
directories /proc, /proc/self, /proc/net, /proc/sys, and /proc/sys/kernel (in /proc and
/proc/self the kernel answers each other name as it is looked up, below) are in the metadata, from our
layer over every image's (`import::ours`, `images.md`), its /dev and
/proc opaque, so an image's own names there are hidden, as docker's
mounts hide them: boot names nothing. A device is a vnode of type
`S_IFCHR`, its number in its image inode's `off` (stat's `st_rdev`), which
`from_image` makes a device vnode (`Body::Dev`) whose reads that number chooses
(`pseudo::dev_read`). Boot only reads /proc's and /proc/self's inode
numbers from the metadata (`pseudo::init_proc`). Our init is there too,
`/pbox-init` (`environments.md`): `ls -l` shows it 32,768 bytes, its ELF
then zeros to `INIT_ROOM`, so that no image's metadata changes with init's
bytes (`images.md`); the loader reads only the ELF's segments. The devices
seek to 0, as Linux's do (Python's `open(os.devnull, "r+b")` checks that
it can).

### Pseudo files

The tree is `fs.rs`, with the syscalls that change a file's names
and metadata (and `readlink`); the files with no storage behind them,
devices and `/proc`'s (Linux's pseudo file systems), `pseudo.rs`;
pipes, and in-guest sockets' streams, `pipe.rs`;
open files and their syscalls, and stat, access, and statfs, `file.rs`;
and each process's file table (fds, growing as they open, up to its
soft RLIMIT_NOFILE, else `EMFILE` (`dup2` to
one past it `EBADF`): Docker's 1,024 at first, raised by `prlimit64` up
to the hard 524,288, the process's own and inherited at fork;
working directory; root, `/` until `chroot`, where
absolute paths start and `..` stops, as Terminal-Bench's path-tracing
tasks jail their program; umask; a process's, shared by its threads,
copied by `fork`) `fd.rs`. An open file is its status flags (`F_GETFL`'s,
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
counted too, its link `socket:[N]`; the VMM's channels too, below), a terminal's master the pipe it
reads's, an eventfd,
an epoll, or an inotify fd `S_IFREG` 0600, one name, no size, time 0, and one number for them all
(Linux's one inode), past any tree file's. A change of its mode, ids,
or time (`fchmod`, `fchown`, `futimens`, or the same through its
/proc/self/fd/N) succeeds and keeps nothing (logged, a known difference from Linux: GNU
`touch -` sets stdout's time), where Linux's pipefs, sockfs, and devpts
change theirs and its anonymous inode, an eventfd's or an epoll's, is
`EOPNOTSUPP`.
An open file's operations (`OpenFile`'s
reading, writing, readiness, `FIONREAD`'s count, room for a write) each
match once on its backing, then a tree file's on its vnode's kind, and call that kind's own code, beside its
type: a regular file's `Vnode` methods over its `Pages` in `fs.rs`, a
device's `dev_read` in `pseudo.rs`, a pipe's `PipeEnds` in `pipe.rs`, a
socket's (a VMM channel's too) in `socket.rs`, an eventfd's `EventFd` in `poll.rs`; what a kind can't do
fails as Linux's (a directory's read, /proc's too, and an open to write
are `EISDIR`; an epoll fd's read and write `EINVAL`), never a silent end
of file or a write taken. An open file keeps the flags `F_GETFL` gives,
as Linux's: the access mode and status flags, not open's own (`O_CREAT`,
`O_EXCL`, `O_TRUNC`, `O_NOCTTY`, `O_CLOEXEC`), and `O_LARGEFILE`. Open
files are shared by
`dup` and `fork`, offset included, as in Linux; each fd also has a
close-on-exec flag (`dup2` onto the same fd keeps it; `dup3` so is
`EINVAL`). An open fd a call names is an int: its register's upper half
is ignored (`fd::slot`, `fd::close`, and `close_range`'s bounds and
flags; Chromium's shared memory `mmap` leaves garbage there). A closed
fd is out of its slot before its file drops (`close`, `close_range`, at
exec and at the process's end, and `dup2` or `dup3` over it, which puts
the new file in first): the drop
may walk `/proc/self/fd/N` to it (a terminal's last close removes its
`/dev/pts/N`), and finds it closed or the new file, never the one
dropping.

### Stdin and fds

pid 1's (our init's) fds are the VMM's channels from boot, each a Unix
stream socket (`socket::boot_channel`, `S_IFSOCK`; a known difference from Linux): 0 is
CONTROL, read as a host socket's stream is (`net::read_control`), its
first message the boot block's, then what a RECV on CONTROL brings (up
to `MAX_RECV`), kept ahead of the reader: a shell's `read` takes a byte
a call, and a RECV each cost 17 us a byte; with none yet
(-EAGAIN) the reader waits on CONTROL as on a host socket, other
threads running (`environments.md`), or with O_NONBLOCK gets EAGAIN,
and a poll asks the host whether it is readable (its channel is
CONTROL), unless bytes are ahead: a RECV takes the last POLL's answer,
so stdin read whole polls readable only once the host says so again
(`stdinpoll.rs`). What came is all a journal needs, the guest asking the same
in replay. Init's writes to 0, and 1 and 2, are WRITEs on the VMM's
`CONTROL`, `STDOUT`, and `STDERR`, all taken, kept apart as `docker run` keeps stdout and stderr,
as without `-t`. A program run by `pbox run` has 0 to 2 as init left
them (0 the rest of CONTROL: its stdin); a live environment's command,
1 and 2, and 0 a pipe of its own. /proc/self/fd/1 and 2 (`/dev/stdout`,
`/dev/stderr`) and 0 (`/dev/stdin`) open as the same socket again
(`socket::is_reopenable`; another socket's is `ENXIO`, as Linux's). /proc has
no other process's fds, so nothing but init reaches its CONTROL.

### Copy calls

`sendfile`, `splice`, and `copy_file_range` (cp tries it first) copy
between fds as a read and a write a page at a time: from a regular
file on to the count, a short read or write, or Linux's most a call
(`MAX_RW_COUNT`, 2 GiB less a page, which ends a sparse file's huge
count), so cp copies a file in one call; one page from anything else
(GNU grep drains its input into `/dev/null` with `splice`). An error
once some bytes moved is the next call's, as a `writev`'s. A copy of
a file into itself is `EINVAL`, whatever the ranges (Linux's
`copy_file_range` refuses only ranges that overlap: a known difference from Linux): else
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
Linux's (before even an empty input is waited for). `readv`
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

### Pseudo-terminals

Pseudo-terminals (`pty.rs`): opening /dev/ptmx (5:2) makes one, its
terminal /dev/pts/N (136:N), named until both ends close (then
removed if that path still names it: a program may have put a file
there, or moved /dev away; with /dev/pts gone, opening /dev/ptmx is
`ENOENT`, with /dev/pts a file or a link to one (/dev/ptmx) `ENOTDIR`,
and one that finds a file at its name is `EEXIST`). A
pseudo-terminal is two pipes, what is typed and what is shown, each end
an anon file (`Backing::Pty`) holding a pipe's ends to read and poll, its
fstat a character device's (the master /dev/ptmx's number, the terminal
/dev/pts/N's number and inode number, as ttyname compares them), its link the
terminal's path, and the terminal's /proc/self/fd/N opening a terminal
end again (a master's is `ENXIO`, logged: Linux's opens a new one); a write goes through the line
discipline first: typed `\r` read as `\n`, echo (a non-blocking write to the master's pipe: none with ECHO off, so no
event, and dropped with no room in its 64 KiB, as Linux drops echo), ^C (`VINTR`; 0 is
none, a NUL typed as itself) as SIGINT to the foreground group, group 1 too (`signal::kill_group`, not kill(-1): `ptyintr.rs`) (TIOCSPGRP, a negative one `EINVAL`; TIOCSCTTY sets
it to the caller's), and
shown `\n` as `\r\n`. Termios and the window size (24x80 at first) are kept for programs
to read back; a resize signals no one (a known difference from Linux). In packet mode (TIOCPKT,
VTE's: xfce4-terminal) a master's read starts with a status byte, 0
(TIOCPKT_DATA). The terminal closed, the master reads `EIO`; the
master closed, the terminal reads the end and writes `EIO`. What is faked is in the known differences from Linux. TIOCSCTTY makes the
terminal the caller's controlling
one, inherited at fork and cleared by setsid; /dev/tty (5:0) opens it,
`ENXIO` with none.

### Pipes

A pipe (`pipe.rs`) holds 64 KiB, as Linux's (`pipe::CAPACITY`): a
write of up to 4 KiB goes in whole or waits for room (`EAGAIN` with
`O_NONBLOCK` or `MSG_DONTWAIT`), a larger one takes what fits if it may
not block or is over 1 MiB (`pipe::WHOLE_WRITE`), and all of it, past
the 64 KiB, if it may and there is room (a known difference from Linux: a syscall can't
wait halfway, and Wine's client fails on a short write to its
server). A buffer such a write grew past 256 KiB shrinks back to 64 KiB
once a read leaves it under that, its room back to the heap (a pipe
used to keep its largest buffer); past 256 KiB only, so a pipeline's
writes don't grow and shrink it each time it fills. With no bound on
what waits for room, a writer running ahead of its reader filled memory, and
`yes | head` never let `head` run (the scheduler switches only when a thread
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
(`network.md`); the rest (`SIOCGIFHWADDR`, which Wine's `ipconfig`
asks) are `ENOTTY` too, logged as missing.

### Socketpairs

A `socketpair` (Unix, stream or seqpacket; `socket::socketpair`) is two
connected sockets, as `network.md` has them, over two pipes, one each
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

### Record locks

Record locks (`fcntl`'s `F_GETLK`, `F_SETLK`, `F_SETLKW`, `fd.rs`) lock
byte ranges against other processes, as Linux's (SQLite locks a byte or a
range for each of its states): a range is from the start, the position,
or the end (`l_whence`), a length of 0 is to the end however far it
grows, a process's own locks never conflict (a new one replaces what it
held of its range; touching ones aren't joined), and an
unlock lets go of its range alone; a type other than the three is
`EINVAL`, as an unlock is to `F_GETLK`, and a lock the fd's mode can't
take (a write lock on a file open only to read, or a read lock on one
open only to write) `EBADF`, as Linux's (SQLite, closing a read-only
connection, deletes the WAL when it gets the lock). A
process's lock on a file of the tree holds until it unlocks it or
closes any fd of the file (`Fd`'s `Drop`; an exit closes them all), as
Linux's: SQLite's unix VFS defers its closes while it holds a lock, and
a fork's child holds none of its parent's. `F_GETLK` names the first lock in the way, its range, type,
and pid (`wineserver -k`
signals it; a second wineserver's `F_SETLK` is `EAGAIN` and it doesn't
start), and `F_SETLKW` waits on the file's locks (`wait::Key::Ino`, by its inode number)
until one is let go: an unlock wakes its waiters, and so does a close
or an exit's that lets one go.
Some answers are fixed: `flock` and open file descriptions' locks
(`F_OFD_SETLK`, `F_OFD_SETLKW`) always succeed (one environment, few
contenders; `F_OFD_GETLK`, which no traced program asks, is
missing; one of any type, or one the fd's mode can't take, is granted
too: a known difference from Linux), `statfs`
describes a tmpfs (of a path or fd that is there: `ENOENT` or `EBADF`
otherwise, as Linux's), `fallocate` is missing (callers fall back), and
`utimensat` sets the modification time and fails on a missing file
(busybox's `touch` creates one then); `utimes` is the same with
timevals (bullseye's apt sets each fetched file's time so:
`programs.md`). `open` with `O_CREAT` through a
dangling symlink makes the file at its target, followed from the link's
directory; with `O_EXCL` too, the link's name is taken (`EEXIST`). With
`O_CREAT`, a trailing slash, or a directory there, is `EISDIR`, as
Linux's.

### Times

A vnode keeps one time, in nanoseconds (stat's atime and ctime say the
same): set when it is made, written, or truncated, or for a directory
when a name is created, linked, renamed, or unlinked. Without it, `git
status` missed a same-size edit (its index trusts the times) and `make`
rebuilt nothing; nanoseconds because virtual time moves slowly (a
session can sit within one second), and build tools compare to the
nanosecond. A file's blocks are counted from its size, in 4 KiB as a disk
allocates them, holes too (a symlink, none), so `ls -l`'s total is as docker's. `statx` is
`stat` in its form, and marks an image file's vnode not changed (`Found::is_as_image`)
with `STATX_ATTR_NODUMP`, the mark init's `dump --changed` reads
for a RUN's layer (`running.md`). `fchdir` is as Linux's, and `close_range` closes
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
See `processes.md`.

### /proc

`/proc`'s files are made by the kernel (`pseudo.rs`), not read from the
image: but for our layer's files (`cpuinfo`, `version`, `stat`, `filesystems`,
`net`'s two, /proc/self's `mounts` and `mountinfo`: below), each name in
/proc, /proc/self, and /proc/<pid> is made as it is looked up, by a
match on the name (`pseudo::lookup_proc` for /proc's meminfo, uptime, and processes,
`pseudo::pid_file` for /proc/<pid>'s), /proc/self's as /proc/<pid>'s
for the running process, and /proc/self's listing adds to our layer's
names there the kernel's list of its own (`pseudo::SELF_NAMES`). `/proc/self/exe` is a symlink to the running program's file, by
where exec found it (`Mm::exe`, a `fs::Program`: the program's vnode, and
the directory its walk ended in with the name there, `fs::ExecName`), its path
made only when read (`fs::program_path`): the directory's path by the
tree's names and the name, symlinks resolved, as Linux's `d_path`
($ORIGIN in a venv's python's RPATH is the real python's directory), so a
hard-linked program reads by the name it was run by (busybox's applets),
" (deleted)" after it once its names are all gone. A process's name
(`comm`, `stat`, `status`) is its first thread's (`Thread.comm`; once
that thread has exited, another's): the basename of the path exec was
given, a script's and not its interpreter's, a symlink's and not its
target's, as Linux names it (`pgrep` and `killall` find a script by it),
or what `PR_SET_NAME` set (`PR_GET_NAME` reads the thread's own), cut to
15 bytes; a fork's or a new thread's is its creator's. exec's one walk finds
the program and where it is (`fs::program_at`; it had walked the path
again for the string: startup -2%, fork -0.5%). It is found before
the old program is gone, so an exec of `/proc/self/exe` names the old
program's file (Chrome execs its helpers so, and finds its data files
beside that path).
`/proc/self/fd/N` followed (an open, a stat, an exec, a name past it)
is fd N's file itself, not its path walked (bash's `<(...)` hands a pipe
on as `/dev/fd/N`), and `/dev/fd`,
`/dev/stdin`, `/dev/stdout`, and `/dev/stderr` are links into it. An
anon file's is a vnode made for the walk (`fs::anon_vnode`), whose stat
is the anon file's fstat; a channel's (`/dev/stdout`) opens the channel
again, a pipe end's a new end of its pipe as the open asks (a write end's
to read too, as Linux's); a socket's doesn't (`ENXIO`, as Linux's), nor
an eventfd's or an epoll's (`ENXIO` too, where Linux's anonymous inode
is `EACCES`: a known difference from Linux). A file a call is using (its open file or socket held:
a Unix socket's connect to its own /proc/self/fd/N)
is `ELOOP` there, not read again inside that call (`file::is_borrowable`,
a known difference from Linux).
Where a walk ends without following it (`lstat`, `readlink`), it is a
link, as Linux's, to the file's path (by `fs::path_of`) or, for a
nameless one, its kind and inode number (`pipe:[ino]`, `socket:[ino]`,
`anon_inode:[ino]`, an anon file's number its fstat's; an opened FIFO is a
pipe): systemd finds an fd's
path so, and `find /proc` (busybox's) doesn't descend into its own fd
of a directory there without end. `/proc/self/fd`, read as a directory,
lists the fds open as it is read, each such a link (`pseudo::fd_link`;
Chromium's crash reporter lists it, and logged an error).
`/proc/self/task` is a directory with a link count, 2 and one per thread of the process (`pseudo::proc_stat`), as
Linux's: Chrome's sandbox checks a process is single-threaded so. It
lists nothing (its `getdents64` is `ENOTDIR`), but a live thread's `TID` is there, an empty directory
(`pseudo::proc_child`; Chrome's sandbox waits for a stopped thread's to
go). Each process has a directory, `/proc/<pid>`, made as it is looked up
(a miss in /proc with the number of a process, running or exited but
not yet reaped) or listed (/proc's listing adds each such process's),
and in it, made as each is looked up, what procps's `ps`, `pgrep`, and
`pkill` read (TUA-Bench's 034, 107, and 109 find Chrome and Thunderbird
so): `exe`, a link to its program's file; `cmdline`, its arguments, each
ended by a NUL (`pgrep -f`); `comm`, its name and a newline;
`stat`, Linux's 52 fields with its pid,
name, state, parent, its group as group and session, tpgid -1, priority
20, and its count of threads, the rest 0; and `status`'s Name, State,
Tgid, Pid, PPid, Uid, Gid, Threads, and CapBnd, the capabilities
`capget` gives (`pseudo::pid_file`). So a fork
or an exit pays nothing for them, and no directory goes stale: a reaped
process's is gone, and its number names another only once the tids
have wrapped (`processes.md`); a file is the text of its lookup, and the directory itself
lists nothing (getdents `ENOTDIR`: a known difference from Linux). `/proc/self` is the
running process's, and lists its names (`ps` checks `/proc/self/stat`
before it lists); `maps`, `fd`, and `task` are only the running
process's (in /proc/self or its own /proc/<pid>). A process's arguments are kept with
its space (`mm::Mm`'s `argv`, shared by a fork's copy). `/proc/cpuinfo` is CPU 0 and, of its flags, only
SSE3's, `pni` (Debian's chromium launcher won't start
without it), named `Picobox virtual CPU` (xfce4-about's System tab shows it); `/proc/version` is uname's (LibreOffice's launcher takes
/proc for not mounted without it); `/proc/stat` is Linux's lines with
fixed values: CPU 0's and the total's times all 0, intr and ctxt 0, btime
1767225600 (2026-01-01, the earliest boot time: `time.md`), processes 1,
procs_running 1, procs_blocked 0 (xfce4-about's libgtop aborts without
it; a known difference from Linux); and sysfs's lists of CPUs,
`/sys/devices/system/cpu/possible`, `present`, and `online`, are each
`0` (lscpu fails without possible): all are constant, so our layer
holds them as files (`import::ETC`; version's text uname's,
`data/uname.bin`'s release and version, as a test checks), their
sizes their texts'. So is the mount table,
constant as the kernel has no mounts: `/proc/self/mountinfo` and
`/proc/self/mounts` (`/proc/mounts` a link to it, as Linux's) name one
tmpfs at / (statfs's answer, its source named overlay, as docker's;
busybox's df hides one named rootfs) and /proc, /dev, /dev/pts, and /dev/shm,
as docker mounts them, each on device 0:1 (st_dev 1), and
`/proc/filesystems` lists those file systems and docker's usual
overlay and ext4 (a container's is the host's). Without
them coreutils' df fails ("cannot read table of mounted file systems",
mountinfo), as do util-linux's mount and findmnt (mountinfo, then
mounts) and psutil's `disk_partitions` (filesystems, then mounts); a
/proc/<pid> has none of them, being the kernel's alone. `/proc/meminfo`
is the kernel's, its text made at each lookup (`pseudo::meminfo`; /proc's
listing names it without making it, as ps lists /proc often): Linux's lines (each name and colon padded to 16
columns, the kB to 8) with MemTotal, MemFree, and MemAvailable sysinfo's
total and free RAM (one function gives both, `pseudo::ram`), all of
the free available, Slab the kernel heap's room used (`heap::used`),
and Buffers, Cached, SwapCached, Shmem, SwapTotal, and SwapFree 0
(libgtop warns without Shmem).
`/proc/uptime` is made the same way (`pseudo::uptime`): the virtual
clock's time since boot to the hundredth, then an idle time of 0.00
(procps' ps exits without it). `/proc/self/maps`, looked
up, is a file of its own (`ProcNode::Maps`), its text made at an open's
first read (`pseudo::make_maps`), so an open never read makes nothing
(chromedriver's thread that forks Chrome opens it and closes it
unread); stat gives it no size before, as Linux's. Read, it is a file made then from the
address space (`pseudo.rs`'s `maps`: each mapping, its permissions, offset, and
file, by `fs::path_of`, which names a file whose name in its directory is gone
`<dir>/(deleted)`, where Linux's is `<dir>/<name> (deleted)`, and shared anonymous memory's, which has none, `/dev/zero
(deleted)`, as Linux does; glibc finds the main thread's stack there,
GraalVM's native images their heap). A file's path is found once for its
mappings in a row (a library's segments, anonymous ones between them passed
over). Those are the only files in
`/proc`; its listing is our layer's names there and each process's
directory (`pseudo::proc_entries`). `renameat2` takes `RENAME_NOREPLACE` (uv installs so); neither
it nor `rename` moves a directory under itself (EINVAL).

### Polling

`poll.rs` has readiness: a pipe's end, or a socket's connected in
the guest, is readable with data; with no writer left a pipe's read end
is hung up (`POLLHUP`, readable only while data is left), a socket's
readable to its end and `POLLRDHUP`, and `POLLHUP` too once its peer
is gone both ways (subprocess and asyncio read to a child's hangup), as
Linux's; it is writable with 4
KiB of room or no readers left (`EPIPE`; a pipe's write end then also
reports `POLLERR`, as Linux's does: asyncio learns
from it that a child closed its stdin; a socket's doesn't, as on Linux),
a stream socket never connected hung up (`POLLHUP`) and writable, as
Linux's, an eventfd (a counter) readable with a count, an inotify fd never
(its watches refused: a known difference from Linux), a host socket as
`network.md` says, everything else always. As on Linux, poll and epoll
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
(`processes.md`). poll's nfds past RLIMIT_NOFILE (its soft limit,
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
(`network.md`), a pipe's writes to what the file reads and the reads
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
cap (a known difference from Linux).

`EPOLLONESHOT` entries report once (Chromium fails without them). An
entry holds its file weakly: once the file is closed for good it is
gone, so its fd, reused, can be added again. The dead entry is removed
by an `epoll_pwait` that comes to it in its one pass (then with every
other dead one; one that finds none sweeps nothing), or at an
`epoll_ctl` naming its fd (another file's now), which then sweeps every
dead entry out, so a set never waited on doesn't keep them; any other
`epoll_ctl` sweeps nothing, as one sweeping the set on every call was
quadratic (Python's 500 pipes and their 1,000 registrations took 21.0M
guest instructions, 9.3M after).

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
  the host's copies, and a stray write ends the run (`vmm.md`). A file's
  data is its extent in the image or its pages in RAM, never a mix: no
  truncation floor (a truncate to 0 is an empty file in RAM), and a
  mapping made before the copy keeps the old pages (a `MAP_SHARED`
  one those it mapped, a private one all of them), as overlayfs's does
  (a known difference from Linux).

### Three kinds of state

Three kinds of state, by where they live:

| | What | In a commit | In a checkpoint |
|---|---|---|---|
| **In the image** | never changed: an image inode's number and type (chmod can't change `S_IFMT`, so an image dirent's `ty` holds while it is visible), a file's extent, a symlink's target (a new target is a new symlink, so symlinks are never copied), an image directory's first parent | no | no |
| **In RAM** | the run's file-system content, copied from the image or created: the 32-byte record's `Stat` copied once, whole (its perm, nlink, mtime, size), a file's contents copied whole, a directory's names as a delta (a flag byte per image name removed, and a map of the names added), new vnodes and their data | yes | yes |
| **Runtime** | running processes' state: a vnode's count of holders (which decides its life), opens, mappings, cwd and root, deleted-but-open; open files (position, flags, cursor); fd tables; pipes, sockets, eventfd, epoll, special files' objects; frames and mappings; caches (`/proc`, `fs::Lookup`, `fs::Fs.image_vnodes`) | no | yes |

### A vnode's place and name

A vnode must exist when its file has state in RAM or is
held, and may exist as a cache (one of the last 16 directories made). Its place's parent is exact for a directory (its one parent: `..`,
getcwd, rename's loop check); for a file it is the directory it was made
in, first looked up in (an image file's), or last linked or renamed
into (`fs::name_it`, which gives every name, its dirent then UNSEARCHED, and `from_image`),
and unlink leaves it, used only to print an open or mapped file's path (a known difference from Linux:
a hard-linked file may print by another of its names, or as deleted
once that directory's name for it is gone though another names it). A
path is printed (`fs::path_of`) parent by parent, in a loop up them
(the kernel's one stack has no guard page; getcwd of one past PATH_MAX
gives it, where Linux's is ENAMETOOLONG) that keeps each vnode, then each name
appended into the path once from the root down (each a `Vec` joined a
byte at a time cost maps +12%), each vnode's name in
its parent being the image name it was first found by (the place's
`dirent`, its place among the parent's image names, set as the vnode is
made) while that name is
the parent's and not removed, else whichever of the parent's names has
its inode number, found by walking them (a file named by the program, or
renamed): so an image file's own name, /proc/self/maps' commonest, costs
no walk (Chrome's libraries' 593-name directory had made it half the
kernel's instructions at Chrome's start). A vnode
found by no dirent (an image directory made as another's ancestor by
`Found::into_dir` or by a "..", or a name the program gave) has its
first print look for it among the parent's image names, by one scan for
its inode number, and keep the dirent found, or `NO_DIRENT` for none
(a `Cell`, as the walk of the parent may borrow the vnode again), read
under the same rule: so it is scanned once, and only if printed
(scanned as each ancestor was made instead, rm pycache had cost +0.23%). A rename or link gives it `UNSEARCHED` again.
Keeping where each open file was opened (Linux's `f_path`) gave a
hard-linked file the name it was opened by for 80 lines, cut back to
the program's name alone; a string made at each open instead cost grep
+10.95%.

### Directories

A directory is its range in the image plus a delta in two parts: a flag byte
per image name removed, and an ordered map of the names added, asked
before the image's range (an image name there is one removed and named
again). The measurement chose it over one ordered map from a name to a
vnode or a whiteout, a layer's directory exactly, which costs more on
real commands for fewer lines. An opaque directory stores nothing: rmdir then mkdir names
a new vnode whose range in the image is empty. What is shared between the
image and RAM is the `Stat` (the record's perm, nlink, mtime, and size) and the meaning of a
directory and of a file's data, not the containers: the image's is
packed and sorted, read in place; the one in RAM takes inserts, removals, and renames. A layer written
from what is in RAM (not built: a RUN's layer dumps the guest's files instead) would derive what it needs at the walk:
two entries to one vnode are a hard link (the builder already keeps
node to inode), and an entry naming a file still the image's elsewhere (an
image file renamed or linked) is copied to RAM. A checkpoint needs none of
it: it is memory, and after I1 RAM's frames alone.
