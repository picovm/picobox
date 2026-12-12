# Memory

Guest physical memory starts with the kernel's first GiB, where its heap
is. After it comes one pool of frames, each part at a fixed base: RAM
from `RAM_START` (1 GiB), and the image, its metadata at `META` and its
layers at `LAYERS`. The kernel splits RAM between programs and files.
An image's files start out as the image's own frames, which are never
written; a file's copies and new pages are RAM's. Each process gets an
address space whose pages arrive when first touched: zeroed, copied, or,
for a file's pages, mapped in place. `fork` shares everything
copy-on-write. Frames are allocated in a fixed order, so the same run
gets the same addresses.

The words this document uses:

- **frame**: a 4 KiB page of guest-physical memory, the kernel's unit of allocation and (RAM's) of `FRAMES`.
- **2 MiB page**: 2 MiB of RAM on a 2 MiB boundary, the host's unit: one transparent huge page backs it (but RAM's first and last), and `HUGE_PAGES`' `allocated` counts its frames allocated so give-back can return it whole once none is. The guest never maps one; the kernel's own window and direct map are 1 GiB pages.
- **extent**: a range of consecutive pages: a checkpoint's, in its file as guest address, page count and bytes; an unchanged image file's ([files.md](files.md)'s L1).
- **run**: a VM's, from boot to its end, and nothing else.
- **give-back** (`give_back`): free 2 MiB pages returned to the host while the guest runs on, also called reclamation.

## Physical memory (`frame.rs`, `heap.rs`)

The host backs guest RAM with 2 MiB pages and zeroes each the first time
it is touched, so the layout keeps a run's memory together. The rule:
4 KiB pages where an idle environment's few pages live, 2 MiB pages
where data grows. So the first GiB, the kernel's (its tables, written
sparsely, and its heap, below), RAM's top 2 MiB, where programs' frames
start, and its first 2 MiB, where files' frames start, are 4 KiB pages
(an idle shell's few hundred KB, or the 24 KB of .pyc files a python
start writes, would take a whole 2 MiB page); the rest of RAM, the
files' past their first 2 MiB among it, is 2 MiB pages. The 2 MiB pages
make memory-heavy programs faster, for some more host memory per VM. The
guest sees them as 2 MiB pages only if RAM starts on a 2 MiB boundary in
the VMM (KVM maps a host page whole only where guest and host addresses
agree within it), so guest memory is mapped whole 2 MiB pages long,
which Linux places on a 2 MiB boundary. The 4 KiB parts
are marked `MADV_NOHUGEPAGE`, not only left out of `MADV_HUGEPAGE`,
so a host whose THP mode is "always" keeps them off 2 MiB pages too.

The first GiB is the kernel's, laid out by the table in picobox-abi's
[memory.rs](../picobox-abi/src/memory.rs), the one source of truth for
it. In its first 2 MiB: the kernel's stack, the kernel's slot
(`KERNEL_SLOT`, the boot page tables among it), and the call area
(`HYPERCALL_AREA`). From 2 MiB, the kernel's tables, each with room for
its limit (RAM 63 GiB; 4 million inodes, past which an image is refused
as it is imported): each 2 MiB page's count of frames allocated
(`HUGE_PAGES`), each frame's reference count less one (`FRAMES`), and a
pointer to the vnode of each image inode while one lives
(`IMAGE_VNODES`). They are reached through the direct map and left as
the host zeroed them, so boot writes none of them and the host backs
only what they fill. Then the kernel heap, to RAM's start (`HEAP`). The
two pieces that grow are at the ends: the stack down toward page 0 (an
overflow runs into it and past the kernel's mapping, a fault that ends
the VM) and the heap up toward RAM.
RAM starts at 1 GiB (`RAM_START`), past all the boot page tables map at
`KERNEL_VIRT`: files' pages grow up from its bottom; programs' pages
and their page tables (every page table: the kernel's half is the
boot tables', which nothing extends) are
allocated from its top down (RAM's size comes in the boot block: 2 GiB,
or `pbox run -m`). The caller says which (`frame::Lifetime`). A frame is in
one of three states: untouched (never allocated since boot, so still
the zero the host gave; `Frames::untouched`, the range between the two
ends), allocated, or freed (on its end's lists, and zeroed when it is
allocated again if the caller needs it zero). Files' pages
have an end of their own because the files a step writes outlive the
programs that wrote them: among the programs' freed pages they would
keep 2 MiB pages from going back. The cost is a slightly higher peak,
as two ends touch more 2 MiB pages before either's freed frames are
reused. Freed frames are listed by their 2 MiB page, linked through the
reference counts a freed frame doesn't use (so the lists take no room of
their own), and an end allocates from a page already backed while there
is one, so its freed 2 MiB pages stay whole to give back
(`a_copys_first_frames_are_from_pages_it_holds`). An end takes the
other's freed frames only once the two ends meet. The kernel heap holds
the file tree (but not files' data, which is in frames). It is outside
RAM, so `-m` doesn't bound it: RAM is programs' and files'. Every
allocation comes from a free list for its size class (powers of two
from 16 bytes); a freed block stays on its class's list, never given
back, and the room used up ends the run, as RAM used up does
(`frame::out_of_memory`). The host backs the heap a 4 KiB page at a
time, as it is touched, and no 2 MiB page of RAM holds a heap page, so
files deleted leave theirs whole to give back. /proc/meminfo's `Slab` is the room handed out,
which the tests that catch the heap keeping what it frees subtract
from `MemFree` (sysinfo's free RAM doesn't count the heap). The
scratch frame an absorbed fault maps is a page of the heap's.

Hot paths don't allocate: a syscall a program makes over and over (a
read or write of a file, a pipe, or `/dev/null`, `newfstatat` and
`statx` of a file something holds (one none holds is made for the call
and freed after: [files.md](files.md)), a futex wait, `select`, a poll of a host socket, `mprotect`),
and a page fault (but a shared file mapping's, or a private one's read
of a hole, which may add the file's page to its map), take their memory from what
is already there: tables sized at start, fixed buffers or the stack, or
what they borrow in place. An allocation on one shows as more
guest instructions.

When RAM is all used, a program's page fault from user mode that can't
get a frame (an anonymous page, a copy-on-write copy, a private
mapping's copy of a file's page, or a page table for one) ends the
faulting process, as SIGKILL does (wait status 9, a shell's 137:
`mm::page_frame`), and the run goes on. The faulter dies, not
the largest process as Linux's OOM killer picks: nothing is counted or
searched, so a hog asleep lives and a newcomer touching a page dies.
Where the kernel needs the frame, the run ends, killed (137, as Docker's
OOM killer: `frame::out_of_memory`), not a panic: a fault in kernel
mode (a syscall's copy, a `read` into fresh memory, which can't be
abandoned half done; a signal's frame), the kernel's own memory (the
heap's room used up, pipe buffers on it too; page tables made outside a fault: fork's and
exec's top tables, and `entry_cursor`'s for fork's shared pages and
mremap). Every kill at a page fault is logged on the console (`--console`:
"out of memory: pid N killed"), so pid 1's, ended as any process is, says why the run ended
with 137. RAM's limit is the VM's: a
harness that needs more raises `-m`; the heap's room is fixed, and `-m`
doesn't raise it.
A shared mapping's page the file can't be given (RAM full, or a page
too far past the file's end for its page map) is the process's SIGBUS,
as Linux's past a file's end, not the run's end.
Guest RAM is `MAP_NORESERVE`, so `-m` can exceed what the host backs,
and if the host runs out first, its OOM killer ends a process chosen by
the whole host's load (not the same every run, and maybe another
environment), where the guest running out ends this VM at the same
instruction every run. Nothing in Picobox makes `-m` the limit hit
first: that is the harness's, as Docker's `--memory` is (each
environment in its own cgroup, `memory.max` at `-m` plus the kernel's
and VMM's own, e.g. `systemd-run --user --scope -p MemoryMax=...`).
Data larger than memory: an image's files are clean file pages the
host can drop and reread (no swap needed, and a read takes no guest
frames); files a run writes are anonymous host memory, like tmpfs, so
past the host's RAM they need the host's swap or zswap.

RAM's size costs nothing until it is used: what grows with `-m` is
virtual only, the part of the kernel's tables RAM's frames fill. What a
larger `-m` does cost is the limit: past the host's memory over the
environments running at once, the host's OOM killer, not the guest's,
ends a run that grows.

Untouched frames need no zeroing, and each end's freed ones are reused
first, so the same run gets the same addresses. They carry a reference count,
since fork shares them (its holders less one, so a new frame's is the
zero the host gave it): 32 bits, as a page can be mapped 65,536
times, which would wrap a 16-bit count and free the page while mapped.

## The image's frames

The image sits in physical memory at fixed bases, whatever RAM's size
([vmm.md](vmm.md)): its metadata at `META`, its layers at `LAYERS`, so a
file's first page is `LAYERS` plus its page number; each layer from a
2 MiB boundary, so the host can map its page cache 2 MiB at a time. The
VMM maps them read-only, and a write to one ends the run. The kernel
never writes them ([files.md](files.md)'s I1):
conversion gives every file pages of its own, which a file from the
image is until its first change copies it whole into RAM's frames
(`fs::Pages`: a write, a write to a shared mapping, or a truncate, which
copies only what it keeps, so `> file` copies nothing), and they are
never freed, so the free lists hold RAM's frames alone. So they have no
reference counts: the image holds each for good, a mapping's hold or
release of one is nothing (`frame::hold`, `release`: an image frame is
the one special case, a compare), and it always counts as held
elsewhere (`has_other_holders`). A write
to one that is mapped copies the page (a private mapping's) or, in a
shared mapping, copies its file to RAM if it isn't yet and maps the copy's
page; `frame::is_in_image` tells which. A file's copy, its pages
past it, or a new file's, are RAM's (`fs::Vnode::page_for_write`), so `-m` bounds
programs and files together, as Docker's memory cgroup counts tmpfs and
the page cache: what a run wrote counts, a file from the image whole
once written, and a deleted one gives nothing back. When RAM is all used, a write is
`ENOSPC` (also a write's or truncate's copy that doesn't fit), where a
program's page ends the run (and a shared mapping's write fault that
can't copy). No RAM is kept back for the steps after an `ENOSPC` (a page
table), so one may end the run. An image file's vnode (`fs::Fs.image_vnodes`, by inode number, above)
lives while something holds it or it differs from the image's, a
directory's until its name goes ([files.md](files.md)): a walk that stats every
name (`find -ls`) leaves the directories' nodes alone. A
vnode in the heap, its `Rc` counts with it, is 120 bytes, in the 128-byte
class: it holds its `Stat` (24 bytes), not its whole image inode (32), and a
body holds what of the rest it needs ([files.md](files.md)).

A shell waiting for its first command holds about 470 KiB of guest RAM
with busybox's image, 556 KiB with python's or a Django
project's image's: the few 4 KiB pages it touches in the kernel's part and at
RAM's top, however many files the image has
(`an_idle_shell_is_small` boots one with 300,000).

Memory goes back to the host when the VM has been idle a while (a live
environment between commands), and before a branch or a snapshot, both the host's
doing, which the guest never sees: nothing of it is journaled, and a
replay has nothing to do for it. The kernel counts each 2 MiB page's
frames allocated as it allocates and frees them (abi's
`HUGE_PAGES`, a record a page at 2 MiB, its `allocated`, beside the page's
freed frames' list, the kernel's alone: `HugePage::head`), and a page whose
count is 0 is free whole. Counting what is allocated, not what is free, a
page that the top end reached only in part (the frames below
`untouched`'s end) is given back once its allocated frames are freed, and the boot writes no count: a page never touched
reads 0, as the host gave it. When no thread can
run, the scheduler POLLs for the host channels its threads await, stdin
among them, until its soonest timer (`inet::poll_host`); a live responder's wait
(`Net::poll`) that passes 1 s of the host's time (`GIVE_BACK_AFTER_MS`; the guest's time plays no part) with nothing
ready gives back every page counted free, once, and waits on for the
time left. So a timer sooner, or a yielding thread's 1 ms, never gives
back. The host reads the counts only with the vCPU stopped at that
POLL, on its own thread, before it answers: the guest is never inside
an allocation, so the counts are a finished state (the VMM's
`Memory::give_back` takes `&mut`, which only the run loop, through
`Responder::respond`'s `give_back`, and a host holding a stopped VM have). The counts are the guest's words: the
host makes each address from a count's index, within RAM, never the
kernel's part (the call area's among it). One second is
shorter than an agent's wait between commands, a model's turn being
seconds, so an idle environment holds only what its guest uses. A
command that touches again much of what was given back pays its faults,
but agents' commands mostly don't. A
command's own wait under a second never gives back; one longer (a
`sleep 2` within it) does, partway through.
Whole pages only: a 4 KiB frame given back splits the host's 2 MiB page
it is in, and the next step pays an EPT fault for each 4 KiB of it; a
page given back whole costs one.
But RAM's top 2 MiB, which 4 KiB host pages back, goes back a frame at
a time (`Memory::give_back_top`).
A run that reads its
stdin (`pbox run -i`) waits for its input in a POLL
too, so it gives back as an environment does. The VMM frees
the pages lazily (`madvise(MADV_FREE)`): the host takes them when it is short
of memory, and until then a step reusing them costs no fault-in. They
may read as the old data or as zero, so the kernel zeroes every frame it
reuses, which keeps runs the same either way, but one about to be
overwritten whole (`zero` false): copy-on-write's copy, a private
mapping's copy of an image page, and a file's copy of its image pages.
A restore's pages mapped from its checkpoint ([environments.md](environments.md)) go back at
once whatever the advice (MADV_FREE takes anonymous memory alone, so
`give_back` drops them with MADV_DONTNEED), and read as the file's
bytes again, which the zeroing covers as well. So
an environment holds what it uses and the rest of the 2 MiB pages that
holds, not the most it ever used (the tests' `resident` counts what the
host can't take back: resident less `LazyFree`; their host gives back at
an idle POLL at once, and `a_wait_gives_back_after_its_delay` waits the
1 s). Files' pages are at the
other end from programs', so a long-lived file keeps no program's 2 MiB
page partial (`resident.rs`'s `a_file_written_beside_a_program_keeps_none_of_its_memory`). Asking for memory needs no request: the host gives a
page the first time the guest touches it.

A branch gives back first: fork shares the freed frames, and a lazily
freed page another process maps stays (MADV_FREE skips it), so each
copy's first write to one would copy it, 4 KiB at a time, splitting the
host's 2 MiB page. So `Vm::save_cpu`, which every fork for a branch or a
snapshot follows (a checkpoint is a snapshot's; a restore's or a
replay's snapshot is saved too), drops every page counted free, and
the top page's freed frames (`MADV_DONTNEED`), first, with the VM
stopped; the next touch is a
fresh page, one fault, not a copy. The pages in use stay shared, and
while another holder shares a 2 MiB page (the environment branched, or
a held snapshot) each copy's first write to it copies 4 KiB at a time,
splitting the page in that copy (`thp_split_pmd`), several times
slower than a write to a page no one shares. A page with no other holder stays whole through a write:
`pbox branch <checkpoint>`'s branch, its snapshot gone, owns the pages
the checkpoint was read into ([environments.md](environments.md)).

## Virtual memory (`mm.rs`, `paging.rs`)

A process's address space (`Mm`) is its page table plus a sorted
`Vec` of VMAs: a range, its protection, and what it maps (`Map`):
anonymous memory, or a file at an offset, privately or shared, one enum
so that a mapping's flags can't disagree (a VMA is at most 56 bytes: the private
variant's fields leave the enum's tag no spare value). The address space is shared
by its threads and by a vfork child; the last process to let go of it
frees it, off its page tables first
(`task::end_process`). A range's VMAs are found by binary search
(`overlapping`), and an unmap drains them from the list in place. Mappings of a file map its pages, as
Linux's page cache does: a `MAP_SHARED` mapping maps them writable, in
any process and across `fork`, so the mappings, `read`, and `write` see
each other at once (mvnd's client and its daemon meet in a shared file;
Go's linker writes its output so); one of a file open only to read
can't be made writable, at `mmap` or by `mprotect` (`EACCES`, a shared
`Map`'s `may_write`). Shared anonymous memory is such a
file too, one no directory holds (as Linux's shmem; `/dev/zero
(deleted)` in `/proc/self/maps`), so a process and its forks share it
(Python's `mmap.mmap(-1, n)` before `os.fork`), its offset ignored, as
Linux's; its pages are RAM's, as every file's new pages are. A file's
mapping past the largest file's end (Linux's `MAX_LFS_FILESIZE`) is
`EOVERFLOW`.

A System V segment (`shmget`, X's MIT-SHM: Xvfb, x11vnc) is such a file
too, made with `IPC_PRIVATE` alone (a key is `ENOSYS`). Its id is the
file's inode number, and its size, owner, and mode the file's, which
`IPC_STAT` gives (Xvfb checks them before attaching a client's segment);
`IPC_STAT` and `IPC_RMID` are the only commands. `shmat` maps it whole
where `mmap` would (an address or a flag but `SHM_RDONLY` is `EINVAL`,
logged), as a shared mapping of the file. Each VMA holds the file, so
its count is the segment's `shm_nattch`, through `fork` and splits as
Linux counts VMAs; `shmdt` is `munmap` of the segment's length at its
address. A segment removed while attached stays until its last detach,
its pages then freed by the next shm call.

Pages are allocated on first touch, in
the page fault handler, which walks the page tables once, to its page's
leaf table, and reads and sets the entries there (its page's, and
fault-around's beside it):

- anonymous: a zeroed frame;
- a shared file mapping's: the file's page, made then (zeroed) if the
  file has none, but a read's of a page in the image, which maps it
  read-only, as a private mapping's read does (a write then copies the
  file, and maps the copy's page);
- a private file mapping's, read: the file's page, mapped read-only (a
  write copies it), made then (zeroed) if the file has none below its
  end, so the file's later writes show there, as on Linux (Wine 11's
  clients map the server's session memory privately, read-only, and read
  pages it writes later; `sharedmap.rs`);
- either, on a read: with it, those of the aligned 32 KiB around it that
  the file has and that aren't mapped yet, read-only (a write to one
  copies it, or in a shared mapping makes it writable) (`FAULT_AROUND`,
  as Linux's fault-around: a file is read near where it was last read);
- any other file page (a write's, or one past the end): a copy of the
  data (zeros past the end of the file).

A private mapping of a file unchanged when it was mapped keeps the
file's first page in the image and its count there (a private `Map`'s
`extent`), so its faults find each page by arithmetic, without the
file's vnode, and
keep finding the image's pages if the file changes later, where Linux's
would see the change.

A fault the handler refuses is the program's SIGSEGV ([processes.md](processes.md)),
or, the kernel's in a syscall, absorbed: the syscall fails `EFAULT`
([kernel.md](kernel.md)).

Truncating a file frees its frames past the end, but a mapped one stays,
zeroed, so that its mappings see the file if it grows again; a file
from the image, copied first, leaves a shared mapping's pages mapped
before as they were, and a private mapping made before on the image's
pages, all of them.

`fork` shares every mapped page, read-only in both processes (but a
shared mapping's, which stay writable), with one TLB flush, in one walk
of the parent's tables that fills the child's a leaf table at a time; a write
fault on a shared page copies it, or just makes it writable if no one
else maps it any more (copy-on-write). `mmap` places mappings top-down
below an 8 MiB stack that ends at `0x7fff_ffff_f000`, or at a fixed
address (`MAP_FIXED`, or `MAP_FIXED_NOREPLACE`, `EEXIST` over a
mapping: Wine's; an address without either is ignored, where Linux's tries it first;
`MAP_32BIT` is ignored, logged as missing); `munmap`, `mprotect`,
and `brk` split VMAs, and private anonymous memory mapped next to
private anonymous memory alike joins its VMA, but the stack's, as on
Linux (malloc maps each big block, which would otherwise leave a VMA
a block). An `mprotect` that makes VMAs alike joins them again
(`mm::can_join`): glibc's arenas grow a `PROT_NONE` reservation a chunk at
a time, which would otherwise leave a mapping a chunk; `PROT_NONE` keeps a page's frame in an entry not present (as
Linux's `_PAGE_PROTNONE`), so the kernel faults on it as the program
does; `mremap` (no flag but `MREMAP_MAYMOVE`: the others `EINVAL`, logged)
shrinks a mapping, grows it in place, or moves its page
table entries to a new range, in the walk that unmaps them, filling the
new range's a leaf table at a time (one walk of its tables each 2 MiB,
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
stack's end so), the range checked a mapping at a time and the vector
writable throughout first (`EFAULT`), so a huge range costs no more
than its mappings.

Layout: a program linked at a fixed address lives there; a
position-independent one at `0x5555_5555_4000`, as Linux does without
address randomization, with its brk heap after it; its ELF interpreter
wherever `mmap` puts it.
