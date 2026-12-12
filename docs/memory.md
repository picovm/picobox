# Memory

Guest physical memory is one pool of frames, RAM and then the image,
which the kernel splits between its heap, programs, and files: the
image's files start as its frames, never written, and files' copies and
new pages are RAM's. Each process gets an address space whose pages
arrive on first touch: zeroed, copied, or, for a file's pages, mapped in
place. `fork` shares
everything copy-on-write. Allocation is in a fixed order, so the same
run gets the same addresses.

## Physical memory (`frame.rs`)

The host backs guest RAM with 2 MiB pages and zeroes each the first time
it is touched, so the layout keeps a run's memory together. Two ends use
4 KiB pages instead: below `small_pages_end` (10 MiB with 2 GiB), where the
kernel, the frame lists, the inode table, and the start of the heap touch little, and the
top 2 MiB, where programs' frames start (an idle shell's few hundred KB
would take a whole 2 MiB page). The 2 MiB pages make memory-heavy
programs 10-20% faster, for about 15 MiB more host memory per VM.

The first 2 MiB hold the boot page tables, the kernel and its stack, the
boot block, and `HYPERCALL_BUF`. The kernel gets 512 KiB, which the host checks
as it builds (an assert on `KERNEL`; an unoptimized kernel would outgrow it,
so debug builds compile it with `opt-level = 1`). The rest is one pool.
First come each frame's count and the list of free frames, each with
room for all of RAM, and the table of the image's inodes (`fs::INODES`),
then the kernel heap's frames, growing up; page frames for programs and page tables are
handed out from the top of RAM down (RAM's size comes in the boot block:
2 GiB, or `nook run -m`). The kernel heap holds the file tree (but not
files' data, which is in frames). Every allocation comes from a free list
for its size class (powers of two from 16 bytes), so its cost doesn't
move with the order of earlier ones, as first fit's did
(`linked_list_allocator`, gone). With none free, one of up to 4 KiB is
cut from a page of its class's own, a frame reached through the direct
map, one block at a time (threading a whole page into the list at once
cost startup 3.3% of its guest instructions). A larger one is whole
pages mapped at the heap's own place in the kernel's half, as many as
its class, and they stay mapped when it is freed, so a block reused needs
no mapping (unmapping them at each free cost rm conda 0.8%: a
directory's listing copies its names past 4 KiB). Either way a page of
it can be any frame: freed ones first, as programs' are, else the next
from the bottom (grown straight from physical memory, the heap could take
only frames never handed out, and after a program of 110 MiB ended in 128
MiB the kernel ran out with most of RAM free). It keeps what it was
given: a class's pages, and a large block's, never go back (a known gap).

Hot paths don't allocate: a syscall a program makes over and over (a
read or write of a file, a pipe, or `/dev/null`, `newfstatat` and
`statx`, a futex wait, `select`, a poll of a host socket, `mprotect`),
and a page fault (but a shared file mapping's,
which may add the file's page to its map), take their memory from what
is already there: tables sized at start, fixed buffers or the stack, or
what they borrow in place. A debug build counts the heap's allocations
(`frame::HEAP_ALLOCS`), and the trace's line for each syscall says how many
were made since the previous line: the syscall's, and the page faults'
before it. The syscalls tier's `hot_paths_allocate_nothing` runs a
program doing each of them many times (`hot.rs`, which touches a fresh
page before a round's syscalls), failing on any allocation once warm.

The counts and the free list are outside the heap, since the heap counts
the frames it takes and takes freed ones; they are reached through the
direct map, so boot maps nothing for them (on the heap, mapping the
list's pages cost startup 4% in guest instructions). They have room for
all of RAM (`FRAME_LIST_BYTES`, 12 bytes a frame, which `small_pages_end`
counts on; the host backs only what they fill), so the list never grows:
a doubling would need a new buffer while the old is held, when a process
frees GBs at once. The inode table (`fs::INODES`) is outside too: 8
bytes (`INODE_SLOT_BYTES`) for each of the metadata's dinodes, whose count
the VMM reads from the metadata's header for `small_pages_end`. Left as the
host zeroed it, every slot reads empty, and only pages of slots an inode
was made in are backed; on the heap, written at boot, it had been all of
an idle shell's heap (552 KB on a SWE-bench django image).

When RAM is all used, by a program's page or the kernel's, the run ends,
killed (137, as Docker's OOM killer: `frame::out_of_memory`), not a
panic. The limit is the VM's: a harness that needs more raises `-m`.
Guest RAM is `MAP_NORESERVE`, so `-m` can exceed what the host backs,
and if the host runs out first, its OOM killer ends a process chosen by
the whole host's load (not the same every run, and maybe another
environment), where the guest running out ends this VM at the same
instruction every run. Nothing yet makes `-m` the limit hit first (the
question, 2026-11-06; left for later): a conservative default (to
decide now that files count against `-m`: ruff's build); a warning when
`-m` exceeds physical memory and the host has no swap or zswap
(`/proc/meminfo`); each environment in its own cgroup, `memory.max` at
`-m` plus the kernel's and VMM's own and `memory.high` lower so the host
reclaims and swaps this VM's cold pages first (e.g. `systemd-run --user
--scope -p MemoryMax=...` where the user's cgroups are delegated, else
left to the harness, as Docker's `--memory` is). Data larger than
memory: an image's files are clean file pages the host can drop and
reread (no swap needed, and a read takes no guest frames); files a run
writes are anonymous host memory, like tmpfs, so past the host's RAM
they need the host's swap or zswap. To measure: a Python pass over an
image file twice `-m`, and writing more than the host's free memory
under zswap.

Never used frames need no zeroing, and freed ones are reused first, so
the same run gets the same addresses. They carry a reference count,
since fork shares them (its holders less one: "The image's frames"
says why): 32 bits, as one page mapped 65,536 times wrapped a
16-bit one, which then freed it while mapped.

## The image's frames

The image sits in physical memory right after RAM (`vmm.md`): its
layers, then its metadata, one after another (the VMM maps each file
private and read-only, so its pages stay shared with other VMs in the
host's page cache, and a write to one ends the run: `vmm.md`). The kernel never writes them (`files.md`'s I1):
conversion gives every file pages of its own, which a file from the
image is until its first change copies it whole into RAM's frames
(`fs::Pages`: a write, a write to a shared mapping, or a truncate, which
copies only what it keeps, so `> file` copies nothing), and they are
never freed, so the free list holds RAM's frames alone. They are counted
as RAM's are, holders less one, the image one holder of each of its
pages for good (its file's, until copied): so no count is written, at
boot or when its inode is made (the host gave every count zero). A write
to one that is mapped copies the page (a private mapping's) or, in a
shared mapping, copies its file up if it isn't yet and maps the copy's
page; `frame::in_image` tells which. A file's copy, its pages
past it, or a new file's, are RAM's (`fs::Inode::page_for_write`), so `-m` bounds
programs and files together, as Docker's memory cgroup counts tmpfs and
the page cache: what a run wrote counts, a file from the image whole
once written, and a deleted one gives nothing back (see the measurements,
Image files changed in place). When RAM is all used, a write is
`ENOSPC` (also a write's or truncate's copy that doesn't fit), where a
program's page ends the run (and a shared mapping's write fault that
can't copy). No RAM is kept back for the steps after an `ENOSPC` (a pipe
buffer, the kernel's heap), so one may end the run: no task has needed
such a step. An image file's inode (`fs::INODES`, by dinode, above)
lives while something holds it or it differs from the image's, a
directory's until its name goes (`files.md`): a walk that stats every
name (`find -ls`) leaves the directories' nodes alone, 1.3 MB on a
SWE-bench django image, where keeping all of them held 8.6 MB.

A shell waiting for its first command holds about 470 KiB of guest RAM
with busybox's image, 556 KiB with python's or a SWE-bench django
image's: the few 4 KiB pages it touches at the bottom and at the top
(whole 2 MiB pages there made it 6 MB), however many files the image has
(`an_idle_shell_is_small` boots one with 300,000).

Memory goes back to the host when the program waits for input (a live
environment, between commands, where the VM waits anyway): before the
RECV of stdin, the kernel sends the frames freed since then (RELEASE, a
call of its own, `vmm::give_back`: a list of frames' addresses,
straight from its free list, since a copy of GBs' worth could run out),
and the VMM frees
them lazily (`madvise(MADV_FREE)`): the host takes them when it is short
of memory, and until then a step reusing them costs no fault-in (a
repeated 256 MiB step: 270 ms, against 350 with `MADV_DONTNEED`). They
may read as the old data or as zero, so the kernel zeroes every frame it
reuses (but copy-on-write's copy, which overwrites it whole:
`frame::alloc_to_overwrite`), which keeps runs the same either way. The 32 MiB freed last stay,
since they are reused first: giving all back
cost the next Python step 9%, and a step writing and deleting a 32 MiB
file 33 ms against 15. So an environment holds what it uses plus 32
MiB, not the most it ever used (the tests' `resident` counts what the host can't take back:
resident less `LazyFree`). Asking for memory needs no request: the host gives a
page the first time the guest touches it.

## Virtual memory (`mm.rs`, `paging.rs`)

A process's address space (`Mm`) is its page table plus a sorted
`Vec` of VMAs: a range, its protection, and optionally a file and offset
(for `mmap` of a file), shared by its threads and by a vfork child; the
last process to let go of it frees it, off its page tables first
(`proc::end_process`). A range's VMAs are found by binary search
(`overlapping`), and an unmap drains them from the list in place. Mappings of a file map its pages, as
Linux's page cache does: a `MAP_SHARED` mapping maps them writable, in
any process and across `fork`, so the mappings, `read`, and `write` see
each other at once (mvnd's client and its daemon meet in a shared file;
Go's linker writes its output so). Shared anonymous memory is such a
file too, one no directory holds (as Linux's shmem; `/dev/zero
(deleted)` in `/proc/self/maps`), so a process and its forks share it
(Python's `mmap.mmap(-1, n)` before `os.fork`); its pages are RAM's, as every file's new
pages are. Pages are allocated on first touch, in
the page fault handler, which walks the page tables once, to its page's
leaf table, and reads and sets the entries there (its page's, and
fault-around's beside it):

- anonymous: a zeroed frame;
- a shared file mapping's: the file's page, made then (zeroed) if the
  file has none, but a read's of a page in the image, which maps it
  read-only, as a private mapping's read does (a write then copies the
  file, and maps the copy's page);
- a private file mapping's, read: the file's page, mapped read-only (a
  write copies it);
- either, on a read: with it, those of the aligned 32 KiB around it that
  the file has and that aren't mapped yet, read-only (a write to one
  copies it, or in a shared mapping makes it writable) (`FAULT_AROUND`,
  as Linux's fault-around: a file is read near where it was last read);
- any other file page: a copy of the data (zeros past the end of the
  file).

A fault the handler refuses is the program's SIGSEGV (`processes.md`),
or, the kernel's in a syscall, absorbed: the syscall fails `EFAULT`
(`kernel.md`).

Truncating a file frees its frames past the end, but a mapped one stays,
zeroed, so that its mappings see the file if it grows again; a file
from the image, copied first, leaves the pages mapped before as they
were (a known difference from Linux).

`fork` shares every mapped page, read-only in both processes (but a
shared mapping's, which stay writable), with one TLB flush, in one walk
of the parent's tables that fills the child's a leaf table at a time; a write
fault on a shared page copies it, or just makes it writable if no one
else maps it any more (copy-on-write). `mmap` places mappings top-down
below an 8 MiB stack that ends at `0x7fff_ffff_f000`, or at a fixed
address (`MAP_FIXED`; `MAP_FIXED_NOREPLACE` is unsupported, `EINVAL`, as
no program in the study asks it; an address without `MAP_FIXED` is not
taken, a known difference from Linux); `munmap`, `mprotect`,
and `brk` split VMAs, and private anonymous memory mapped next to
private anonymous memory alike joins its VMA, but the stack's, as on
Linux (malloc maps each big block: 12,000 of them took Python 1.5 s, now
0.1 s); `PROT_NONE` keeps a page's frame in an entry not present (as
Linux's `_PAGE_PROTNONE`), so the kernel faults on it as the program
does; `mremap` shrinks a mapping, grows it in place, or moves its page
table entries to a new range, in the walk that unmaps them, filling the
new range's a leaf table at a time (one walk of its tables a 2 MiB run,
as fork's). Walks of
the page tables (fork's, unmapping, `mprotect`, `mremap`) visit only the entries in their range, skip missing
tables, and in a leaf table pass over each cache line of eight empty
entries with one OR of them; the space's pages and page tables go, in one walk, when the last
process holding it exits or execs. That walk does the same at every
level, not only in leaf tables, and leaves the entries
as they are (every table is freed, and a freed frame is zeroed, or
written whole, before it is read again). A page table entry is flushed from the
TLB only if it was present, and an unmap or `mprotect` of more than 32 pages flushes
the whole TLB once (`FLUSH_ALL_PAST`; the kernel's entries are global
and stay) rather than page by page. Entries are made with their
Accessed and Dirty bits set, which nothing reads, so the CPU never
stops to set them. `madvise(MADV_DONTNEED)` (and `MADV_FREE`)
drops a private mapping's pages, so they read as zeros, or the file,
again, as allocators expect (jemalloc checks); `mincore` says which
pages are present, and `ENOMEM` past a mapping (GNU grep finds the
stack's end so).

Layout: a program linked at a fixed address lives there; a
position-independent one at `0x5555_5555_4000`, as Linux does without
address randomization, with its brk heap after it; its ELF interpreter
wherever `mmap` puts it.
