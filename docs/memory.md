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
programs 10-20% faster, for about 15 MiB more host memory per VM. The
guest sees them as 2 MiB pages only if RAM starts on a 2 MiB boundary in
the VMM (KVM maps a host page whole only where guest and host addresses
agree within it), so guest memory is mapped whole 2 MiB pages long,
which Linux places so, and the tail past the image unmapped after
(`Memory::new`): left, it merged with writable memory mapped next (another
VM's RAM, in a test process), and smaps counted that as this VM's. The
head below `small_pages_end` is marked `MADV_NOHUGEPAGE` for the same
reason: the next VM's memory, placed just below and one writable mapping
until its image goes in, merged with it otherwise. On a host whose THP
mode is "always", it also keeps the head off huge pages, as intended.

The first 2 MiB are the layout table in picobox-abi's
[memory.rs](../picobox-abi/src/memory.rs) ((start, end) pairs whose
order a const assert checks), the one source
of truth for them: the boot page tables (`BOOT_PAGE_TABLES`), the
kernel's stack (`KERNEL_STACK`, all the room below the kernel), the
kernel's 512 KiB slot (`KERNEL_SLOT`), and the 512 KiB call area
(`HYPERCALL_AREA`: `Shared`, which holds the boot block at boot). The
host checks the kernel fits its slot as it builds (an assert on
`KERNEL`; an unoptimized kernel would outgrow it, so debug builds
compile it with `opt-level = 1`). At 2 MiB, a page of what the kernel
publishes for the host (`PUBLISHED`: its clock, `CLOCK`, which a
watchdog reads while the guest runs). The rest, from `FRAME_LISTS`, is one pool.
First come each frame's count and the free lists, each with room for
all of RAM, and the table of the image's inodes (`fs::Fs.inodes`), then
files' pages and the kernel heap's frames (and the kernel's own page
tables), growing up; programs' pages and their page tables are handed
out from the top of RAM down (RAM's size comes in the boot block: 2 GiB,
or `pbox run -m`). The caller says which (`frame::Pool`). Files' pages,
not the heap, are what kept 2 MiB pages from going back: the files a
step writes outlive the programs that wrote them, and from the same end
they sat among the programs' freed pages (an allocation trace, since
removed, showed it). Held after give-back, then the peak,
before and now: SWE-bench django-16493's patch and tests 94 MB to 23
(peak 102 to 105, +2%), pip installing numpy and requests twice 229 to
192 (peak 250 to 268, +7%); the soak, whose steps never idle long
enough to give back, peaks 75 to 79 (+6%): two ends touch more 2 MiB
pages before either's freed frames are reused. Each end has
its free list, reused last freed first (two stacks in one buffer, the
bottom's from its start, the top's from its end, so neither runs out of
room); a freed frame goes to its end's (one compare, with the lowest
frame handed out from the top), and an end takes the other's freed
frames only once the two ends meet. The kernel heap holds the file tree (but not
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
it is a frame of the bottom's: freed ones first, else the next
from the bottom (grown straight from physical memory, the heap could take
only frames never handed out, and after a program of 110 MiB ended in 128
MiB the kernel ran out with most of RAM free). It keeps what it was
given: a class's pages, and a large block's, never go back (not fixed).

Hot paths don't allocate: a syscall a program makes over and over (a
read or write of a file, a pipe, or `/dev/null`, `newfstatat` and
`statx`, a futex wait, `select`, a poll of a host socket, `mprotect`),
and a page fault (but a shared file mapping's, or a private one's read
of a hole, which may add the file's page to its map), take their memory from what
is already there: tables sized at start, fixed buffers or the stack, or
what they borrow in place. A debug build counts the heap's allocations
(`frame::HEAP_ALLOCS`), and the trace's line for each syscall says how many
were made since the previous line: the syscall's, and the page faults'
before it. The syscalls tier's `hot_paths_allocate_nothing` runs a
program doing each of them many times (`hot.rs`, which touches a fresh
page before a round's syscalls), failing on any allocation once warm.

The counts and the free lists are outside the heap, since the heap counts
the frames it takes and takes freed ones; they are reached through the
direct map, so boot maps nothing for them (on the heap, mapping the
list's pages cost startup 4% in guest instructions). They have room for
all of RAM (`FRAME_LIST_BYTES`, 12 bytes a frame, which `small_pages_end`
counts on; the host backs only what they fill), so the list never grows:
a doubling would need a new buffer while the old is held, when a process
frees GBs at once. The inode table (`fs::Fs.inodes`) is outside too: 8
bytes (`INODE_SLOT_BYTES`) for each of the metadata's dinodes, whose count
the host reads from the metadata's header for `small_pages_end`
(`picobox_host::image`), which it hands the VMM. Left as the
host zeroed it, every slot reads empty, and only pages of slots an inode
was made in are backed; on the heap, written at boot, it had been all of
an idle shell's heap (552 KB on a SWE-bench django image).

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
heap, pipe buffers too; page tables made outside a fault: fork's and
exec's top tables, and `entry_cursor`'s for fork's shared pages and
mremap), and pid 1's fault, whose end is the run's anyway (the console
says so; ended as another process is, the run would end with 137 and no
reason). The limit is the VM's: a
harness that needs more raises `-m`.
A shared mapping's page the file can't be given (RAM full, or a page
too far past the file's end for its page map) is the process's SIGBUS,
as Linux's past a file's end, not the run's end.
Guest RAM is `MAP_NORESERVE`, so `-m` can exceed what the host backs,
and if the host runs out first, its OOM killer ends a process chosen by
the whole host's load (not the same every run, and maybe another
environment), where the guest running out ends this VM at the same
instruction every run. Nothing yet makes `-m` the limit hit first (an open question): a conservative default (to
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

RAM's size costs nothing measurable until it is used (Linux
7.0; busybox, pinned on node 1, core 31, nine
alternated pairs of each size against 2 GiB after nine of 2 GiB against
itself, host load 18-25):

| `-m` | `run true` | `run -d` | idle resident | snapshot | branch | branch of the snapshot | RAM's slot (strace) |
|---|---|---|---|---|---|---|---|
| 2g (A/A) | 3.65 ms, +0.02 (-1.08..+0.39) | 2.49, -0.15 (-1.79..+1.55) | 1,308 kB, ±4 | 1.70, +0.01 | 2.10, +0.00 | 2.02, -0.07 | 38 µs |
| 4g | 3.22, +0.11 (-0.75..+0.41) | 3.83, +0.25 (-1.58..+1.39) | 1,308, ±4 | 1.64, -0.07 | 2.03, -0.06 | 2.01, +0.09 | 48 |
| 8g | 3.58, -0.05 (-0.56..+0.51) | 3.58, +0.09 (-2.25..+1.48) | 1,312, ±4 | 1.76, +0.08 | 2.12, +0.01 | 2.00, -0.01 | 44 |
| 16g | 3.48, +0.21 (-0.77..+3.24) | 3.88, +0.03 (-2.53..+1.60) | 1,308, ±4 | 1.69, -0.00 | 2.20, +0.12 | 2.06, +0.05 | 48 |

Each cell is the size's median, then the median of the pairs'
differences against 2 GiB (their range for the starts); resident is
anonymous less `LazyFree` of the serving process after its first `exec`
(its `VmPTE` 84-88 kB at every size); the slot is the median of ten
`KVM_SET_USER_MEMORY_REGION` calls for RAM under strace. At this load
wall time can't resolve 0.1 ms (the A/A pairs differ by up to 1.8 ms),
so the host's own work decides it: a start's guest instructions are
350,573 at every size, its host kernel instructions 5.34-5.45 million at
each (perf stat, 15 runs, alternated: the 2 GiB runs' spread covers the
16 GiB's), and RAM's slot takes about 10 µs more at 4 GiB and up, not
growing past it (KVMGT, 6.8's cost of 0.19 ms a GiB, isn't loaded:
`vmm.md`). An idle environment's checkpoint is 1,005,440 bytes at both 2
and 16 GiB, and a branch of it 2.2-2.4 ms at both, with the same host
kernel instructions. KVM's own memory with 20 idle environments moved
`VmallocUsed` by -590 to +860 kB at 2 GiB and +480 to +990 at 16 GiB,
the host's noise: under 50 kB an environment. What grows with `-m` is
virtual only: the frame lists (12 bytes a frame, 48 MiB at 16 GiB,
backed as filled) and so `small_pages_end` (52 MiB at 16 GiB, 10 at 2).
What a larger `-m` does cost is the limit: past the host's memory over
the environments running at once (62 GB here, four 16 GiB ones), the
host's OOM killer, not the guest's, ends a run that grows.

Never used frames need no zeroing, and each end's freed ones are reused
first, so the same run gets the same addresses. They carry a reference count,
since fork shares them (its holders less one: "The image's frames"
says why): 32 bits, as one page mapped 65,536 times wrapped a
16-bit one, which then freed it while mapped.

## The image's frames

The image sits in physical memory right after RAM (`vmm.md`): its
layers, then its metadata, each from a 2 MiB boundary (the VMM maps each file
private and read-only, so its pages stay shared with other VMs in the
host's page cache, and a write to one ends the run: `vmm.md`). The
boundaries, with `MADV_HUGEPAGE`, let the host map the page cache's 2 MiB
pieces of every layer whole, and KVM then map them 2 MiB at a time (a 1.7 GB copy
from the image 1.78 to 1.03 s, its EPT faults -74%). They cost host
memory and address space: one cold SWE-bench trial left
424 MB of its image's layers in the page cache where 4 KiB pieces left
105 MB (about 4 times as much; shared by every VM that maps the layer,
and evictable as any clean page cache); and the gaps between files
(under 2 MiB a file: 1.39 GiB over the 129 images in the old host's store,
56 MiB at most for one) are guest address space the host never backs,
but for their frames' 12 bytes each in the kernel's frame lists (168 KiB
at most), untouched. The kernel never writes them (`files.md`'s I1):
conversion gives every file pages of its own, which a file from the
image is until its first change copies it whole into RAM's frames
(`fs::Pages`: a write, a write to a shared mapping, or a truncate, which
copies only what it keeps, so `> file` copies nothing), and they are
never freed, so the free lists hold RAM's frames alone. They are counted
as RAM's are, holders less one, the image one holder of each of its
pages for good (its file's, until copied): so no count is written, at
boot or when its inode is made (the host gave every count zero). A write
to one that is mapped copies the page (a private mapping's) or, in a
shared mapping, copies its file up if it isn't yet and maps the copy's
page; `frame::in_image` tells which. A file's copy, its pages
past it, or a new file's, are RAM's (`fs::Inode::page_for_write`), so `-m` bounds
programs and files together, as Docker's memory cgroup counts tmpfs and
the page cache: what a run wrote counts, a file from the image whole
once written, and a deleted one gives nothing back. When RAM is all used, a write is
`ENOSPC` (also a write's or truncate's copy that doesn't fit), where a
program's page ends the run (and a shared mapping's write fault that
can't copy). No RAM is kept back for the steps after an `ENOSPC` (a pipe
buffer, the kernel's heap), so one may end the run: no task has needed
such a step. An image file's inode (`fs::Fs.inodes`, by inode number, above)
lives while something holds it or it differs from the image's, a
directory's until its name goes (`files.md`): a walk that stats every
name (`find -ls`) leaves the directories' nodes alone, 1.3 MB on a
SWE-bench django image, where keeping all of them held 8.6 MB. An
inode in the heap, its `Rc` counts with it, is 112 bytes, in the 128-byte
class: it holds its `Stat` (24 bytes), not its whole dinode (32), and a
body holds what of the rest it needs (`files.md`).

A shell waiting for its first command holds about 470 KiB of guest RAM
with busybox's image, 556 KiB with python's or a SWE-bench django
image's: the few 4 KiB pages it touches at the bottom and at the top
(whole 2 MiB pages there made it 6 MB), however many files the image has
(`an_idle_shell_is_small` boots one with 300,000).

Memory goes back to the host when the VM has been idle a while (a live
environment between commands), when the guest decides (as
free page reporting in Linux's virtio-balloon): its own state says when,
so a replay gives back where the run did with nothing journaled for it;
after a branch, when the host says (below).
When no thread can run, the scheduler POLLs for the host channels its
threads await, stdin among them, until its soonest timer
(`net::wait`). With at least 32 MiB (`frame::KEEP`) freed since the last
give-back, less those taken again since (only the kernel sees a frame
reused between two POLLs: `frame::enough_freed`), and no timer sooner
than 10 s (`net::GIVE_BACK_AFTER`), that POLL waits 10 s at most; if
nothing is ready by then, the kernel sends the 2 MiB pages whose frames
are all free and POLLs again for the time left. So a timer sooner, or a
yielding thread's 1 ms, never gives back. The delay is the guest's
time, which the POLL's response brings (its timeout passed, nothing
ready): a journal records only its channel count (the guest's own:
`journals.md`), and a replay makes it again and gives back at the same point; the host answers that POLL as any, after
its timeout (a signal to the host, its poll interrupted, is no early
answer: it polls again for the time left). Ten seconds outlasts an agent's
wait between commands: a model's turn is seconds (Crab's median 3.34 s), so the
next command finds its pages whole (a 300 MiB toucher after 3 s idle
took 275 ms, 147 with none), and memory still goes back soonest.
Whole pages only: a 4 KiB frame given back splits the host's 2 MiB page
it is in, and the next step pays an EPT fault for each 4 KiB of it (a
300 MiB toucher's second run 70,000 of them, 352 ms against 167); a page given back whole costs one. A run whose stdin
is a terminal or a file
(`pbox run -i`, a one-shot run) waits for its input in the host, not
in a POLL, so it never gives back: left idle it keeps its memory
(`pbox run -d` for a long-lived one). The kernel sends the pages (RELEASE, a
call of its own, `hypercall::give_back`: a list of 2 MiB pages' addresses,
found by counting each page's free frames in the room between the two
free lists; the lists themselves, and what is allocated from them, stay as they
were, and nothing comes from the heap, since which frames the heap gets
moves its blocks' addresses, on which a journal must not depend (the
kernel showed them, in wait keys and pipes' numbers, until both were
counted)), and the VMM frees
them lazily (`madvise(MADV_FREE)`): the host takes them when it is short
of memory, and until then a step reusing them costs no fault-in (a
repeated 256 MiB step: 270 ms, against 350 with `MADV_DONTNEED`). They
may read as the old data or as zero, so the kernel zeroes every frame it
reuses (but copy-on-write's copy, which overwrites it whole:
`frame::alloc`'s `zero` false), which keeps runs the same either way. So
an environment holds what it uses and the rest of the 2 MiB pages that
holds, not the most it ever used (the tests' `resident` counts what the
host can't take back: resident less `LazyFree`; their host answers the
capped POLL at once as timed out, the guest's time passing in no real
time). Files' pages are at the
other end from programs', so a long-lived file keeps no program's 2 MiB
page partial (`resident.rs`'s `a_file_written_beside_a_program_keeps_none_of_its_memory`;
pip's did). Asking for memory needs no request: the host gives a
page the first time the guest touches it.

A branch gives back at once, in each copy: fork shares the free
frames, and a lazily freed page another process maps stays (MADV_FREE
skips it), so each copy's first write to one copied it, 4 KiB at a time,
splitting the host's 2 MiB page, and a give-back later freed none of them.
The guest can't see a branch, so the host says: `env::serve` marks it
(`respond::AfterBranch`) before it forks for a branch or a snapshot
(not a checkpoint, whose child exits); in each copy, the original too,
the next POLL with a timeout is answered at once, unpolled, with nothing
ready and no time passed. An answer before its timeout with nothing
ready is the kernel's other cue (`net::wait`): it gives back every whole
free 2 MiB page, however few were freed, before its next command unless
a thread still runs (it reads stdin only after a POLL says so; a busy
guest's polls, timeout 0, aren't cut), and until the next call the VMM
drops them (`Host::drop_released`: `MADV_DONTNEED`), so the copy's next
touch is a fresh page, one fault, not a copy. The answer is a response
like any, so a journal records it and a replay gives back at the same
point; a replay's host never drops (the kernel gives back, lazily). A
snapshot and a checkpoint still hold the free frames: the drop is after
the fork.

## Virtual memory (`mm.rs`, `paging.rs`)

A process's address space (`Mm`) is its page table plus a sorted
`Vec` of VMAs: a range, its protection, and what it maps (`Map`):
anonymous memory, or a file at an offset, privately or shared, one enum
so that a mapping's flags can't disagree (a VMA is at most 56 bytes: the private
variant's fields leave the enum's tag no spare value). The address space is shared
by its threads and by a vfork child; the last process to let go of it
frees it, off its page tables first
(`process::end_process`). A range's VMAs are found by binary search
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
`EOVERFLOW`. Pages are allocated on first touch, in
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
file's inode, and
keep finding the image's pages if the file changes later (a known difference from Linux).

A fault the handler refuses is the program's SIGSEGV (`processes.md`),
or, the kernel's in a syscall, absorbed: the syscall fails `EFAULT`
(`kernel.md`).

Truncating a file frees its frames past the end, but a mapped one stays,
zeroed, so that its mappings see the file if it grows again; a file
from the image, copied first, leaves a shared mapping's pages mapped
before as they were, and a private mapping made before on the image's
pages, all of them (a known difference from Linux).

`fork` shares every mapped page, read-only in both processes (but a
shared mapping's, which stay writable), with one TLB flush, in one walk
of the parent's tables that fills the child's a leaf table at a time; a write
fault on a shared page copies it, or just makes it writable if no one
else maps it any more (copy-on-write). `mmap` places mappings top-down
below an 8 MiB stack that ends at `0x7fff_ffff_f000`, or at a fixed
address (`MAP_FIXED`, or `MAP_FIXED_NOREPLACE`, `EEXIST` over a
mapping: Wine's; an address without either is not taken, a known difference from Linux); `munmap`, `mprotect`,
and `brk` split VMAs, and private anonymous memory mapped next to
private anonymous memory alike joins its VMA, but the stack's, as on
Linux (malloc maps each big block: 12,000 of them took Python 1.5 s, now
0.1 s). An `mprotect` that makes VMAs alike joins them again
(`mm::joins`): glibc's arenas grow a `PROT_NONE` reservation a chunk at
a time, and eight Python threads allocating left 73 mappings more, now
9; `PROT_NONE` keeps a page's frame in an entry not present (as
Linux's `_PAGE_PROTNONE`), so the kernel faults on it as the program
does; `mremap` (no flag but `MREMAP_MAYMOVE`: the others `EINVAL`, logged)
shrinks a mapping, grows it in place, or moves its page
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
stack's end so), the range checked a mapping at a time and the vector
writable throughout first (`EFAULT`), so a huge range costs no more
than its mappings.

Layout: a program linked at a fixed address lives there; a
position-independent one at `0x5555_5555_4000`, as Linux does without
address randomization, with its brk heap after it; its ELF interpreter
wherever `mmap` puts it.
