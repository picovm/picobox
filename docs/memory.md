# Memory

- **frame**: a 4 KiB page of guest-physical memory, the kernel's unit of allocation and (RAM's) of `FRAMES`.
- **2 MiB page**: 2 MiB of RAM on a 2 MiB boundary, the host's unit: one transparent huge page backs it (but RAM's first and last), and `HUGE_PAGES`' `allocated` counts its frames allocated so give-back can return it whole once none is. The guest never maps one; the kernel's own window and direct map are 1 GiB pages.
- **extent**: a range of consecutive pages: a checkpoint's, in its file as guest address, page count and bytes; an unchanged image file's (`files.md`'s L1).
- **run**: a VM's, from boot to its end, and nothing else.

Guest physical memory is the kernel's first GiB, then one pool of
frames, RAM and the image, each from a fixed base (`RAM_START` at 1 GiB, the
image's metadata at `META` and its layers at `LAYERS`), which the kernel
splits between programs and files (its heap is in the first GiB): the
image's files start as its frames, never written, and files' copies and
new pages are RAM's. Each process gets an address space whose pages
arrive on first touch: zeroed, copied, or, for a file's pages, mapped in
place. `fork` shares
everything copy-on-write. Allocation is in a fixed order, so the same
run gets the same addresses.

## Physical memory (`frame.rs`, `heap.rs`)

The host backs guest RAM with 2 MiB pages and zeroes each the first time
it is touched, so the layout keeps a run's memory together. The rule:
4 KiB pages where an idle environment's few pages live, 2 MiB pages
where data grows. So the kernel's tables in the first GiB (written
sparsely), the heap's first 256 KiB (`HEAP_SMALL_PAGES`), RAM's top
2 MiB, where programs' frames start, and its first 2 MiB, where files'
frames start, are 4 KiB pages (an idle shell's few hundred KB, or the
24 KB of .pyc files a python start writes, would take a whole 2 MiB
page); the heap past its first 256 KiB and the rest of RAM, the files'
past their first 2 MiB among it, are 2 MiB pages. The cost: the first
2 MiB of files take 4 KiB at a time, an EPT fault each, where one
page's fault was all of them. The 2 MiB pages make memory-heavy
programs 10-20% faster, for about 15 MiB more host memory per VM. The
guest sees them as 2 MiB pages only if RAM starts on a 2 MiB boundary in
the VMM (KVM maps a host page whole only where guest and host addresses
agree within it), so guest memory is mapped whole 2 MiB pages long,
which Linux places on a 2 MiB boundary. The 4 KiB parts
are marked `MADV_NOHUGEPAGE`, not only left out of `MADV_HUGEPAGE`,
so a host whose THP mode is "always" keeps them off 2 MiB pages too. In a
process with several VMs (tests, benchmarks), RAM's top and the head of the VM
placed just above, of like flags, may merge into one mapping, which
smaps counts whole: what measures a VM's memory by smaps
(tests/features/resident.rs) runs with one VM in the process.

The first GiB is the kernel's, laid out by the table in picobox-abi's
[memory.rs](../picobox-abi/src/memory.rs) ((start, end) pairs whose
order a const assert checks), the one source
of truth for it. In its first 2 MiB: the
kernel's stack (`KERNEL_STACK`, all the room below the kernel down to
the second page: an overflow runs into page 0, which holds nothing, then
past the kernel's mapping, a fault that ends the VM, where it once
overwrote the boot page tables below the stack), the
kernel's 512 KiB slot (`KERNEL_SLOT`, the boot page tables, `BOOT_PAGE_TABLES`, among its file's pages), and the 512 KiB call area
(`HYPERCALL_AREA`: `CallArea`, which holds the boot block at boot). The
host checks the kernel fits its slot as it builds (an assert on
`KERNEL`; an unoptimized kernel would outgrow it, so debug builds
compile it with `opt-level = 1`). From 2 MiB, the kernel's tables of RAM's
frames, one after another, each from a page of its own (so none shares
one) with room for the limits (RAM 63 GiB, which the host checks
before a boot with the image's layers, 128 GiB, and its metadata, 1 GiB,
the room the address space has for them, `picobox_host::boot`; and 4
million inodes, which an
image is refused past as it is imported, picobox-image's `write_meta`): the counts
of frames allocated of RAM's 2 MiB pages at 2 MiB (`HUGE_PAGES`, a record
of 8 bytes a page: the count, which the host reads, and the head of
the page's freed frames and its place on its list of pages, the
kernel's alone; one record, as allocating and freeing a frame use both),
each frame's reference count less one (`FRAMES`, through which each
page's freed frames are linked), and a
pointer to the vnode of each image inode while one lives
(`IMAGE_VNODES`, ending at 97.25 MiB). Then
the kernel heap, to RAM's start (`HEAP`, its 2 MiB host pages from
98 MiB, `HEAP_HUGE_PAGES`):
the two pieces that grow are at the ends, the stack down toward page 0
and the heap up toward RAM.
RAM starts at 1 GiB (`RAM_START`), past all the boot page tables map at
`KERNEL_VIRT`: files' pages grow up from its bottom; programs' pages
and their page tables (every page table now: the kernel's half is the
boot tables', which nothing extends) are
allocated from its top down (RAM's size comes in the boot block: 2 GiB,
or `pbox run -m`). The caller says which (`frame::Pool`). A frame is in
one of three states: untouched (never allocated since boot, so still
the zero the host gave; `Frames::untouched`, the range between the two
ends), allocated, or freed (on its end's lists, and zeroed when it is
allocated again if the caller needs it zero). Files' pages
are what kept 2 MiB pages from going back: the files a
step writes outlive the programs that wrote them, and from the same end
they sat among the programs' freed pages (an allocation trace, since
removed, showed it). Held after give-back, then the peak,
before and now: SWE-bench django-16493's patch and tests 94 MB to 23
(peak 102 to 105, +2%), pip installing numpy and requests twice 229 to
192 (peak 250 to 268, +7%); the soak, whose steps never idle long
enough to give back, peaks 75 to 79 (+6%): two ends touch more 2 MiB
pages before either's freed frames are reused. Freed frames
are listed by their 2 MiB page, each page's reused last freed first
(linked through the reference counts, which a freed frame doesn't use:
each freed frame's holds the next's place in the page, so the lists take
no room of their own and never run out of it; not through the freed
frames themselves, which give-back zeroes). Each end has a list of the
pages with a frame listed, doubly linked and circular through a record
of its own (so a page leaves it by its neighbours alone; in `Frames`,
not past RAM's pages' records, where it would back a host page of its
own): those with frames allocated first, then those with none, which the
host may have taken back. An end allocates from its list's first page, so a
frame comes from a page already backed while there is one (a branch's
copy, whose give-back took back the pages its original's last step
freed, then backs no new 2 MiB page for its first command:
`a_copys_first_frames_are_from_pages_it_holds`). A page moves only as
it changes class, never a frame at a time: it joins its list with its
first frame listed (first, or last with none allocated), goes last as its
count of frames allocated falls to 0, and leaves as its last listed frame
is allocated. One with none allocated that an end allocates from stays first, as
every page after it has none allocated too. A freed frame's page goes on
its end's list (one compare, with the lowest frame allocated from the
top); a page partly untouched joins one only once a frame of it
is freed. An end takes the other's freed frames only once the two ends
meet. The kernel heap holds the file tree (but not
files' data, which is in frames). It is the first GiB's last piece
(`HEAP`, from past the tables to RAM's start, 926 MiB), reached
through the direct map, so nothing is mapped for it, and
outside RAM, so `-m` doesn't bound it: RAM is programs' and files'.
Every allocation comes from a free list for its size class (powers of
two from 16 bytes), so its cost doesn't move with the order of earlier
ones, as first fit's did (`linked_list_allocator`, gone). With none
free, one of up to 4 KiB is cut from a page of its class's own, one
block at a time (threading a whole page into the list at once cost
startup 3.3% of its guest instructions); a larger one is whole pages,
aligned to its size. Both come from one bump pointer up the room
(`KernelHeap.top`): a freed block stays on its class's list, never
given back (not fixed), and the room used up ends the run, as RAM used
up does (`frame::out_of_memory`). The host backs the heap's first
256 KiB a 4 KiB page at a time, as it is touched, and the rest a 2 MiB
page at a time, so the heap holds the pages it touched (an alignment's
gap costs room, not host memory). Why 256 KiB: the heap's high-water
mark (its room handed out at the end) is 36 KB for an idle shell, 88
for `import django`, 36-904 KB for the benchmarks' commands but rm conda's
2,272, and 748-1,440 KB for the sessions below; a 4 KiB page's first
touch costs an EPT fault, about 3 µs, and a 2 MiB page's about 350 µs
(the host zeroing it). The cost of the heap's faults, by how much of it
is 4 KiB pages:

| Heap's 4 KiB part | rm conda | untar | a session's heap held (pip, sympy, venv) |
|---|---|---|---|
| 256 KiB | 0.54 ms | 0.54 | 2.3 MB each |
| 512 KiB | 0.73 | 0.73 | 2.6 each |
| 1 MiB | 1.12 | 0.68 | 3.1, 3.1, 0.7 |
| 2 MiB (all 4 KiB here) | 1.89 | 0.68 | 1.3, 1.4, 0.7 |

256 KiB keeps every idle environment and small command on 4 KiB pages,
and costs a grown heap one 2 MiB page.
And no 2 MiB page of
RAM holds a heap page, so files deleted leave theirs whole to give
back: in RAM, the heap's frames, never freed, had kept the 2 MiB pages
they were in, whether taken among files' (a few of them kept each
2 MiB page a step's files had) or from runs of their own (the run's
page, never all free). Held after give-back (`pbox run -d -m 4g`, the
steps through `pbox exec`, 12 s idle, the serving process's anonymous
memory less LazyFree), the heap in RAM against the heap here: `pip
install` of numpy and requests then `pip uninstall` 53.0 to 49.1 MB;
django-16493's `pip install sympy` then its `rm -rf` 32.2 to 32.5; a
venv made, `pip install requests` in it, and removed 21.5 to 19.6 (all
4 KiB pages, the heap all on 4 KiB pages: 48.0, 31.5, 18.0). An idle
shell 764 to 760 KB (busybox), 760 to 762 (python). /proc/meminfo's `Slab` is the room handed out,
which the tests that catch the heap keeping what it frees subtract
from `MemFree` (sysinfo's free RAM no longer sees the heap). The
scratch frame an absorbed fault maps is a page of the heap's.

Hot paths don't allocate: a syscall a program makes over and over (a
read or write of a file, a pipe, or `/dev/null`, `newfstatat` and
`statx`, a futex wait, `select`, a poll of a host socket, `mprotect`),
and a page fault (but a shared file mapping's, or a private one's read
of a hole, which may add the file's page to its map), take their memory from what
is already there: tables sized at start, fixed buffers or the stack, or
what they borrow in place. A debug build counts the heap's allocations
(`heap::HEAP_ALLOCS`), and the trace's line for each syscall says how many
were made since the previous line: the syscall's, and the page faults'
before it. The syscalls tier's `hot_paths_allocate_nothing` runs a
program doing each of them many times (`hot.rs`, which touches a fresh
page before a round's syscalls), failing on any allocation once warm.

The counts (and so the free lists) are outside the heap, at fixed
places with room for their limits; they are reached through
the direct map, so boot maps nothing for them (on the heap, mapping the
lists' pages, when they had a table of their own, cost startup 4% in
guest instructions). Each has room for
its limit at a fixed base (8 bytes for each 2 MiB page of RAM, its count and its freed frames'
list; 4, a reference count less one, for each of RAM's frames, by its
place past RAM's start, `frame::refs`, a freed frame's the next freed
one's place in its page: 252 KiB and 63 MiB at RAM's most), and the
host backs only what they fill; the freed frames' lists take no room of their own, so
nothing grows when a process frees GBs at once (a doubling would need a
new buffer while the old is held). The vnode table (`fs::Fs.image_vnodes`) is outside too: 8
bytes (`IMAGE_VNODES_BYTES`) for each of the metadata's inodes. Left as the
host zeroed it, every slot reads empty, and only pages of slots a vnode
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
virtual only: the part of the kernel's tables RAM's frames fill (4 bytes
a frame and 8 a 2 MiB page, 16 MiB at 16 GiB, backed as filled).
What a larger `-m` does cost is the limit: past the host's memory over
the environments running at once (62 GB here, four 16 GiB ones), the
host's OOM killer, not the guest's, ends a run that grows.

Untouched frames need no zeroing, and each end's freed ones are reused
first, so the same run gets the same addresses. They carry a reference count,
since fork shares them (its holders less one, so a new frame's is the
zero the host gave it): 32 bits, as one page mapped 65,536 times wrapped a
16-bit one, which then freed it while mapped.

## The image's frames

The image sits in physical memory at fixed bases, whatever RAM's size
(`vmm.md`): its metadata at `META` (64 GiB, past RAM's most), its layers
at `LAYERS` (65 GiB, past the metadata's most), so a file's first page is `LAYERS` plus its page number;
each layer from a 2 MiB boundary (the VMM maps each file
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
reserved `PROT_NONE`, so a guest's access there ends its VM (`vmm.md`). The kernel never writes them (`files.md`'s I1):
conversion gives every file pages of its own, which a file from the
image is until its first change copies it whole into RAM's frames
(`fs::Pages`: a write, a write to a shared mapping, or a truncate, which
copies only what it keeps, so `> file` copies nothing), and they are
never freed, so the free lists hold RAM's frames alone. So they have no
reference counts: the image holds each for good, a mapping's hold or
release of one is nothing (`frame::hold`, `release`: an image frame is
the one special case, a compare), and it always counts as held
elsewhere (`has_other_holders`). Counted as RAM's were, they were only ever
written, the counts' pages for the layers' frames an environment maps
(an idle python environment held 44 KB more, with their page tables,
and fork took 2.4% more guest instructions, than with the compare). A write
to one that is mapped copies the page (a private mapping's) or, in a
shared mapping, copies its file to RAM if it isn't yet and maps the copy's
page; `frame::in_image` tells which. A file's copy, its pages
past it, or a new file's, are RAM's (`fs::Vnode::page_for_write`), so `-m` bounds
programs and files together, as Docker's memory cgroup counts tmpfs and
the page cache: what a run wrote counts, a file from the image whole
once written, and a deleted one gives nothing back. When RAM is all used, a write is
`ENOSPC` (also a write's or truncate's copy that doesn't fit), where a
program's page ends the run (and a shared mapping's write fault that
can't copy). No RAM is kept back for the steps after an `ENOSPC` (a page
table), so one may end the run: no task has needed
such a step. An image file's vnode (`fs::Fs.image_vnodes`, by inode number, above)
lives while something holds it or it differs from the image's, a
directory's until its name goes (`files.md`): a walk that stats every
name (`find -ls`) leaves the directories' nodes alone, 1.3 MB on a
SWE-bench django image, where keeping all of them held 8.6 MB. A
vnode in the heap, its `Rc` counts with it, is 120 bytes, in the 128-byte
class: it holds its `Stat` (24 bytes), not its whole image inode (32), and a
body holds what of the rest it needs (`files.md`).

A shell waiting for its first command holds about 470 KiB of guest RAM
with busybox's image, 556 KiB with python's or a SWE-bench django
image's: the few 4 KiB pages it touches in the kernel's part and at
RAM's top (whole 2 MiB pages there made it 6 MB), however many files the image has
(`an_idle_shell_is_small` boots one with 300,000). The kernel's tables
at fixed bases cost it about 12 KB of the serving process's memory at 2
GiB and 4 KB at 16 GiB against their packed layout before (two 4 KiB
pages of the guest's at 2 GiB): the tables no longer share pages
(measured with a 2-byte count a 2 MiB page; its 8-byte record makes
that table 8 KiB at 2 GiB, a 4 KiB page more where an idle shell
touches both its ends).

Memory goes back to the host when the VM has been idle a while (a live
environment between commands), and before a branch or a snapshot, both the host's
doing, which the guest never sees: nothing of it is journaled, and a
replay has nothing to do for it. The kernel counts each 2 MiB page's
frames allocated as it allocates and frees them (abi's
`HUGE_PAGES`, a record a page at 2 MiB, its `allocated`, beside the page's
freed frames' list, the kernel's alone: `Frames::record`), and a page whose
count is 0 is free whole. Counting what is allocated, not what is free, a
page that the top end reached only in part (the frames below
`untouched`'s end) is given back once its allocated frames are freed, and the boot writes no count: a page never touched
reads 0, as the host gave it. When no thread can
run, the scheduler POLLs for the host channels its threads await, stdin
among them, until its soonest timer (`net::poll_host`); a live responder's wait
(`Net::wait`) that passes 10 s of the host's time (`GIVE_BACK_AFTER_MS`; the guest's time plays no part) with nothing
ready gives back every page counted free, once, and waits on for the
time left. So a timer sooner, or a yielding thread's 1 ms, never gives
back. The host reads the counts only with the vCPU stopped at that
POLL, on its own thread, before it answers: the guest is never inside
an allocation, so the counts are a finished state (the VMM's
`Memory::give_back` takes `&mut`, which only the run loop, through
`Responder::respond`'s `give_back`, and a host holding a stopped VM have). The counts are the guest's words: the
host makes each address from a count's index, within RAM, never the
kernel's part (the call area's among it). Ten seconds outlasts an agent's
wait between commands: a model's turn is seconds (Crab's median 3.34 s), so the
next command finds its pages whole (a 300 MiB toucher after 3 s idle
took 275 ms, 147 with none), and memory still goes back soonest.
Whole pages only: a 4 KiB frame given back splits the host's 2 MiB page
it is in, and the next step pays an EPT fault for each 4 KiB of it (a
300 MiB toucher's second run 70,000 of them, 352 ms against 167); a page given back whole costs one.
But RAM's top 2 MiB, which 4 KiB host pages back (`Memory::new`), at
the idle wait's give-back goes back a frame at a time too
(`Memory::give_back_top`): its freed frames are its own free list, from
its record's `head` through `FRAMES`, walked at most 512 links, each
checked within the page (the guest's words: a bad list gives back only
its own top page's frames), and given back with MADV_DONTNEED a frame
at a time (600-760 us an idle wait with about 450 frames free, once;
an idle python environment 572 to 448 KiB held, 1.9 MiB less after a
python step). RAM's first 2 MiB, files' frames, is not walked: after a
pip install and uninstall and at four tasks' ends it gave back nothing
more. A run that reads its
stdin (`pbox run -i`) waits for its input in a POLL
too, so it gives back as an environment does. The VMM frees
the pages lazily (`madvise(MADV_FREE)`): the host takes them when it is short
of memory, and until then a step reusing them costs no fault-in (a
repeated 256 MiB step: 270 ms, against 350 with `MADV_DONTNEED`). They
may read as the old data or as zero, so the kernel zeroes every frame it
reuses, which keeps runs the same either way, but one about to be
overwritten whole (`zero` false): copy-on-write's copy, a private
mapping's copy of an image page, and a file's copy of its image pages.
A restore's pages mapped from its checkpoint (`running.md`) go back at
once whatever the advice (MADV_FREE takes anonymous memory alone, so
`give_back` drops them with MADV_DONTNEED), and read as the file's
bytes again, which the zeroing covers as well. So
an environment holds what it uses and the rest of the 2 MiB pages that
holds, not the most it ever used (the tests' `resident` counts what the
host can't take back: resident less `LazyFree`; their host gives back at
an idle POLL at once, and `a_wait_gives_back_after_its_delay` waits the
10 s). Files' pages are at the
other end from programs', so a long-lived file keeps no program's 2 MiB
page partial (`resident.rs`'s `a_file_written_beside_a_program_keeps_none_of_its_memory`;
pip's did). Asking for memory needs no request: the host gives a
page the first time the guest touches it.

A branch gives back first: fork shares the freed frames, and a lazily
freed page another process maps stays (MADV_FREE skips it), so each
copy's first write to one would copy it, 4 KiB at a time, splitting the
host's 2 MiB page. So `Vm::save_cpu`, which every fork for a branch or a
snapshot follows (a checkpoint is a snapshot's; a restore's or a
replay's snapshot is saved too), drops every page counted free
(`MADV_DONTNEED`) first, with the VM stopped; the next touch is a
fresh page, one fault, not a copy. The pages in use stay shared, and
while another holder shares a 2 MiB page (the environment branched, or
a held snapshot) each copy's first write to it copies 4 KiB at a time,
splitting the page in that copy: a toucher writing 256 MiB in a branch
of a live environment or of a held snapshot split all 128 of its pages
(`thp_split_pmd`), 613-620 ms, where in the VM never forked it kept
them, 107 ms. A page with no other holder stays whole through a write:
`pbox branch <checkpoint>`'s branch, its snapshot gone, owns the pages
the checkpoint was read into (`running.md`).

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
file's vnode, and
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
mapping: Wine's; an address without either is not taken, a known difference from Linux;
`MAP_32BIT` is ignored, logged as missing); `munmap`, `mprotect`,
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
