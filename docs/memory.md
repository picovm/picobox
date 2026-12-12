# Memory

Guest RAM is one pool the kernel splits between its heap and programs'
page frames; files' pages are on the disk, a second region that starts
as the image (but shared anonymous memory's, a file in RAM). Each
process gets an address space whose pages arrive on first touch:
zeroed, copied, or, for a file's pages, mapped in place. `fork` shares
everything copy-on-write. Allocation is in a fixed order, so the same
run gets the same addresses.

## Physical memory (`frame.rs`)

The host backs guest RAM with 2 MiB pages and zeroes each the first time
it is touched, so the layout keeps a run's memory together. Two ends use
4 KiB pages instead: below `small_pages` (10 MiB with 2 GiB), where the
kernel, the frame lists, and the start of the heap touch little, and the
top 2 MiB, where programs' frames start (an idle shell's few hundred KB
would take a whole 2 MiB page). The 2 MiB pages make memory-heavy
programs 10-20% faster, for about 15 MiB more host memory per VM.

The first 2 MiB hold the boot page tables, the kernel and its stack, the
boot block, and `HYPERCALL_BUF`. The kernel gets 512 KiB, which `Vm::new` checks
before it copies one in (an unoptimized kernel would outgrow it,
so debug builds compile it with `opt-level = 1`). The rest is one pool.
First come each frame's count and the list of free frames, each with
room for all of RAM, then the kernel heap's frames, growing up; page frames for programs and page tables are
handed out from the top of RAM down (RAM's size comes in the boot block:
2 GiB, or `nook run -m`). The kernel heap (`linked_list_allocator`, which
carves allocations from the bottom; a buddy allocator writes into every
half it splits) holds the file tree (but not files' data, which is on
the disk). Allocations of up to 4 KiB come
from a free list for their size class (powers of two from 16 bytes),
each refilled a page at a time from the heap and never given back to it:
first fit scans the heap's free list, so its cost grew with how
fragmented earlier allocations had left it, and every workload's
instruction count moved with the order of a few of them. It is mapped at its own place in the kernel's half, a page at a
time, so a page of it can be any frame: freed ones first, as programs'
are, else the next from the bottom. Mapped straight from physical memory,
it could grow only into frames never handed out, and after a program of
110 MiB ended in 128 MiB the kernel ran out with most of RAM free.

The counts and the free list are outside the heap, since the heap counts
the frames it takes and takes freed ones; they are reached through the
direct map, so boot maps nothing for them (on the heap, mapping the
list's pages cost startup 4% in guest instructions). They have room for
all of RAM (`FRAME_LIST_BYTES`, 12 bytes a frame, which `small_pages`
counts on; the host backs only what they fill), so the list never grows:
a doubling would need a new buffer while the old is held, when a process
frees GBs at once.

When RAM is all used, by a program's page or the kernel's, the run ends,
killed (137, as Docker's OOM killer: `frame::out_of_memory`), not a
panic. The limit is the VM's: a harness that needs more raises `-m`.

Never used frames need no zeroing, and freed ones are reused first, so
the same run gets the same addresses. They carry a reference count, since
fork shares them: 32 bits, as one page mapped 65,536 times wrapped a
16-bit one, which then freed it while mapped.

## The disk

Files' pages are not in RAM (but shared anonymous memory's: below): `-m`
limits programs, as docker's does, and a task can write more than RAM
holds. The disk (`DISK` in `crates/abi`, up to 128 GiB) is the image's
layers, then its index, one after another, then room for files' new
pages, and it is the VM's own: the VMM maps each of the image's files
private, so a page the guest only
reads stays shared with other VMs in the host's page cache (any image
with that layer), and one it writes is copied by the host, for this VM
(and its branches) alone. Conversion gives every file pages of its own,
so a file from the image is written in place, in its pages (`fs::Data`); a file's pages past those, or a new file's, are
frames the kernel hands out from the image's end up
(`frame::alloc_disk`), counted (a file's frame counts one more, the
file's own), freed when the file goes, and given back to the host as
RAM's are. The image's pages are never counted or freed: a deleted
file's stay, and so does the host's copy of any written. Past the image,
from the next 2 MiB boundary, the host backs the disk with 2 MiB pages
(`MADV_HUGEPAGE`), so a write of many pages faults once for each 512 (a
512 MB file 602 to 241 ms, a copy of Python's standard library 77 to 54
ms); a small file a step writes lands below that boundary, in 4 KiB
pages (an idle Python environment holds the same 14.5 MB). A full disk
is `ENOSPC` to the write.

The VMM maps the whole disk at boot, as one KVM memory slot, and the
kernel may use all of it from the start: on the hosts we support a
slot's cost doesn't grow with its size (`vmm.md`), and the host backs
only the pages the guest touches.

A shell waiting for its first command holds about 2.5 MB of
guest RAM: one 2 MiB page at the top, and the few 4 KiB pages of the
bottom it touches (whole 2 MiB pages there made it 6).

Memory goes back to the host when the program waits for input (a live
environment, between commands, where the VM waits anyway): before the
RECV for stdin, the kernel sends the frames freed since then (in RECVs
that list no channel, `vmm::give_back`, which return at once; their
addresses
straight from its free list, since a copy of GBs' worth could run out),
and the VMM frees
them lazily (`madvise(MADV_FREE)`): the host takes them when it is short
of memory, and until then a step reusing them costs no fault-in (a
repeated 256 MiB step: 270 ms, against 350 with `MADV_DONTNEED`). They
may read as the old data or as zero, so the kernel zeroes every frame it
reuses, which keeps runs the same either way. The 32 MiB freed last stay,
RAM's and the disk's each, since they are reused first: giving all back
cost the next Python step 9%, and a step writing and deleting a 32 MiB
file 33 ms against 15. So an environment holds what it uses plus 64
MiB, not the most it ever used (the tests' `resident` counts what the host can't take back:
resident less `LazyFree`). Asking for memory needs no request: the host gives a
page the first time the guest touches it.

## Virtual memory (`mm.rs`, `paging.rs`)

A process's address space (`Space`) is its page table plus a sorted
`Vec` of VMAs: a range, its protection, and optionally a file and offset
(for `mmap` of a file). A range's VMAs are found by binary search
(`overlapping`), and an unmap drains them from the list in place. Mappings of a file map its pages on the disk, as
Linux's page cache does: a `MAP_SHARED` mapping maps them writable, in
any process and across `fork`, so the mappings, `read`, and `write` see
each other at once (mvnd's client and its daemon meet in a shared file;
Go's linker writes its output so). Shared anonymous memory is such a
file too, one no directory holds (as Linux's shmem; `/dev/zero
(deleted)` in `/proc/self/maps`), so a process and its forks share it
(Python's `mmap.mmap(-1, n)` before `os.fork`); its pages are RAM's,
not the disk's (`Data::in_ram`), so `-m` counts them, as Linux's memory
cgroup counts shmem. Pages are allocated on first touch, in
the page fault handler:

- anonymous: a zeroed frame;
- a shared file mapping's: the file's page, made then (zeroed) if the
  file has none;
- a private file mapping's, read: the file's page, mapped read-only (a
  write copies it);
- either, on a read: with it, those of the aligned 32 KiB around it that
  the file has and that aren't mapped yet, read-only (a write to one
  copies it, or in a shared mapping makes it writable) (`FAULT_AROUND`,
  as Linux's fault-around: a file is read near where it was last read);
- any other file page: a copy of the data (zeros past the end of the
  file).

Truncating a file frees its frames past the end, but a mapped one stays,
zeroed, so that its mappings see the file if it grows again; an image
page past the end is just no longer the file's (a known difference from Linux).

`fork` shares every mapped page, read-only in both processes (but a
shared mapping's, which stay writable), with one TLB flush; a write
fault on a shared page copies it, or just makes it writable if no one
else maps it any more (copy-on-write). `mmap` places mappings top-down
below an 8 MiB stack that ends at `0x7fff_ffff_f000`, or at a fixed
address (`MAP_FIXED_NOREPLACE`'s `EEXIST` if the range is taken; an
address without either is not taken, a known difference from Linux); `munmap`, `mprotect`,
and `brk` split VMAs, and private anonymous memory mapped next to
private anonymous memory alike joins its VMA, but the stack's, as on
Linux (malloc maps each big block: 12,000 of them took Python 1.5 s, now
0.1 s); `mremap` shrinks a mapping, grows it in place, or moves its page
table entries to a new range. Walks of the page tables (unmapping,
`mprotect`) visit only the entries in their range and skip missing
tables; the space's pages and page tables go, in one walk, when the last
process holding it exits or execs. A page table entry is flushed from the
TLB only if it was present, and an unmap of more than 32 pages flushes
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
