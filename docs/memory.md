# Memory

Guest physical memory starts with the kernel's first GiB (including its heap), followed by fixed-base regions for guest RAM (`RAM_START` at 1 GiB) and the read-only image (metadata at `META`, layers at `LAYERS`). The kernel shares RAM between programs and files.

Image files begin as read-only image frames that are never written; modified or newly created file pages live in RAM. Process address spaces are demand-paged—zeroed, copied, or mapped directly from files on first touch—and `fork` shares mappings copy-on-write. Frames are allocated in a deterministic order so identical runs receive identical addresses.

### Terminology

- **frame**: a 4 KiB page of guest-physical memory—the kernel's unit of allocation and of `FRAMES`.
- **2 MiB page**: a 2 MiB-aligned block of RAM, the host's transparent huge page unit (excluding RAM's first and last 2 MiB). `HUGE_PAGES` tracks how many frames are allocated in each 2 MiB page so give-back can reclaim it whole when the count reaches `0`.
- **extent**: a contiguous range of pages—either in a checkpoint file (guest address, page count, bytes) or the retained image prefix of a file ([files.md](files.md)).
- **run**: a single VM execution from boot to exit.
- **give-back** (`give_back`): reclaiming free 2 MiB pages back to the host while the guest continues running.

## Physical memory (`frame.rs`, `heap.rs`)

### Page sizes and host backing

The host backs most of guest RAM with 2 MiB transparent huge pages, zeroed on first touch, which speeds up memory-heavy workloads. To avoid wasting whole 2 MiB pages on small idle environments, Picobox applies one rule: **4 KiB pages where idle state lives, 2 MiB pages where data grows**.

- **4 KiB pages (`MADV_NOHUGEPAGE`)**: the kernel's first GiB (sparse tables and heap), RAM's first 2 MiB (where file pages start), and RAM's top 2 MiB (where program pages start). Explicitly setting `MADV_NOHUGEPAGE` prevents hosts configured with `THP=always` from promoting these regions.
- **2 MiB pages (`MADV_HUGEPAGE`)**: the rest of RAM. Because KVM maps a 2 MiB host page whole only when host and guest addresses agree modulo 2 MiB, guest RAM is sized in whole 2 MiB multiples (`-m` rounds up).

### Layout and allocation

The kernel's first GiB is laid out by [memory.rs](../picobox-abi/src/memory.rs):

- **First 2 MiB**: the kernel stack (grows downward toward unmapped page `0`, so a stack overflow faults and ends the VM), `KERNEL_SLOT` (including the static boot page tables), and `HYPERCALL_AREA`.
- **Kernel tables (from 2 MiB)**: sized for the maximum limits (63 GiB RAM, 4 million inodes) and accessed through the direct map—`HUGE_PAGES` (per-2-MiB-page allocation counts), `FRAMES` (per-frame reference count minus 1), and `IMAGE_VNODES` (live vnode pointers). Boot does not touch them, so the host only backs pages that are actually populated.
- **Zero frame (`ZERO_FRAME`)**: one 4 KiB page between the tables and heap. Anonymous reads and file holes map it read-only.
- **Kernel heap (`HEAP`)**: grows upward toward `RAM_START`, backed in 4 KiB pages outside `-m`. Uses power-of-two size-class free lists (starting at 16 bytes); freed blocks remain on their class's list and are never returned to the host. `/proc/meminfo` reports allocated heap space as `Slab`.

Guest RAM starts at `RAM_START` (1 GiB, default 2 GiB via `pbox run -m`) and is allocated from both ends (`frame::Lifetime`):

- **Bottom-up**: file pages. Keeping long-lived files at their own end prevents them from pinning 2 MiB pages freed by short-lived programs.
- **Top-down**: program pages and page tables (the kernel half uses the static boot tables and never allocates page tables).

Every RAM frame is in one of three states: **untouched** (between the two ends in `Frames::untouched`, guaranteed zeroed by the host), **allocated**, or **freed**. Freed frames are linked per 2 MiB page inside their unused `FRAMES` reference-count slots (zero extra overhead). Each end prefers reusing freed frames from already-backed 2 MiB pages so completely free 2 MiB pages remain available for give-back, and only borrows from the other end once the two ends meet.

Reference counts are 32-bit (storing `holders - 1`, so a fresh zeroed slot means 1 holder), avoiding 16-bit wraparound when a page is mapped more than 65,536 times.

**Allocation-free hot paths**: Frequent syscalls (file/pipe/`/dev/null` I/O, `stat`/`statx` on live vnodes, futex waits within existing vector capacity, `select`, host socket `poll`, `mprotect`) and normal page faults avoid heap allocation by using pre-sized tables, stack buffers, or in-place user memory borrows.

### Out-of-memory behavior

- **User-mode page fault**: if RAM is exhausted during a user fault (anonymous page, COW copy, private file copy, or page table), the faulting process is killed with `SIGKILL` (status `9`, shell exit `137`; `mm::page_frame`), logged on `--console` as `out of memory: pid N killed`, and the VM continues. Unlike Linux's OOM killer, no process scoring is performed—the faulting process dies.
- **Kernel-mode exhaustion**: a syscall's probe of the program's fresh memory (a read into a new buffer) that runs out fails as an unmapped address does, and the process is killed as the syscall returns (`sched::after_syscall`), like a user fault. A signal frame that can't be written kills with `SIGSEGV`. If another kernel-mode fault, exec's writes to the stack it just mapped, kernel heap exhaustion, or non-fault page-table allocation (`fork`, `exec`, `mremap`) runs out of memory, the VM exits cleanly with status `137` (`frame::out_of_memory`), not a panic.
- **Shared mapping failure**: if a shared mapping cannot allocate or extend a file page (RAM full or past file-map limits), the process receives `SIGBUS`.

### Guest capacity and host limits

`-m` sets guest RAM, rounded up to 2 MiB. Programs see the rounded size in
`/proc/meminfo`. The run records that size for replay. The VMM maps RAM
with `MAP_NORESERVE`, so untouched pages need no physical backing.
After a branch, the original and its copies share pages until they write.
Adding up their RSS counts shared pages repeatedly.

For a host budget, launch the VM in a cgroup v2 scope. Branches forked
from a live server inherit its scope. A start from a checkpoint or journal
inherits the launcher’s scope. Use `memory.current` and `memory.swap.current` to
observe the group, `memory.max` to limit memory and `memory.swap.max`
to limit swap. Include the server, page tables and any files charged
to the group. Unmodified image pages can be evicted and read again.
Guest writes to files consume guest RAM like other allocations.

A host limit can kill a server before the guest runs out of RAM.
To exercise guest OOM reproducibly, leave headroom for the host and
for concurrent branches to make private copies of shared pages.

## The image's frames

The image is mapped read-only at fixed physical bases (`META` and `LAYERS`; [vmm.md](vmm.md)), with each layer 2 MiB-aligned so the host can map page-cache folios in 2 MiB pages.

- **Copy-on-first-write**: Reads and private mappings of unmodified image files can use image frames directly (`frame::is_immutable`). Changes allocate individual RAM frames ([files.md](files.md#copy-up-and-file-storage)). Truncating to zero copies nothing.
- **No reference counts**: Image frames are never freed and carry no `FRAMES` entry (`frame::hold`/`release` ignore them; `has_other_holders` is always true).
- **Space accounting**: File pages in RAM count against `-m` alongside program memory. When RAM is full, file writes return `ENOSPC`.
- **Compact vnodes**: Each live image vnode (`fs::Fs.image_vnodes`) is 120 bytes (128-byte heap class), storing a 24-byte `Stat` plus its body, and is evicted once unreferenced and unmodified ([files.md](files.md)).

An idle shell waiting for its first command uses roughly 470 KiB of guest RAM on a busybox image and ~556 KiB on a Python or Django image, regardless of how many files the image contains.

### Memory reclamation (give-back)

The host reclaims free guest memory transparently while the guest is idle or before a branch/snapshot. Nothing is journaled and replay needs no special handling.

As the kernel allocates and frees RAM frames, it updates each 2 MiB page's `allocated` count in `HUGE_PAGES` (beside the kernel-private free-list `HugePage::head`). A page with `allocated == 0` is completely free—including untouched pages and partially reached top-end pages whose allocated frames were freed.

1. **Idle give-back**: When all threads block, the scheduler issues a `POLL` hypercall (`inet::poll_host`). If `Net::poll` waits for 1 second of host time (`GIVE_BACK_AFTER_MS`) with nothing ready—shorter than a typical agent turn, but longer than brief internal sleeps—the VMM calls `Memory::give_back` while the vCPU is stopped, then resumes waiting for the remaining timeout.
2. **Whole 2 MiB pages vs. top 2 MiB**: Most of RAM is reclaimed only in whole 2 MiB pages so host huge pages are never split into 4 KiB EPT faults. RAM's top 2 MiB (backed by 4 KiB host pages) is reclaimed per 4 KiB frame (`Memory::give_back_top`).
3. **Lazy vs. immediate drop**: Anonymous RAM pages are advised with `madvise(MADV_FREE)` so the host only reclaims them under memory pressure and reusing them avoids fault-in overhead. Because `MADV_FREE` pages may later read as stale data or zero, the kernel zeroes reused frames unless they are immediately overwritten whole (COW copies, private image copies, file copies). Checkpoint-backed file mappings ([environments.md](environments.md)) cannot use `MADV_FREE` and are dropped immediately with `MADV_DONTNEED`.

`Memory::huge_pages` borrows the guest's allocation records directly while the vCPU is stopped. Both checkpoint filtering and give-back read this table. The VMM walks free runs without copying counts or collecting ranges. It computes every address from an index within RAM, so it never reclaims the kernel's first GiB.

### Branching and snapshots

Before forking a VM for a branch or snapshot, `Vm::prepare_fork` drops every free 2 MiB page and every free frame in the top 2 MiB with `MADV_DONTNEED`. Otherwise, `fork` would share `MADV_FREE` pages across processes, causing subsequent writes to copy them 4 KiB at a time and split host huge pages (`thp_split_pmd`).

Pages still in use remain shared copy-on-write after `fork`; writing to a shared 2 MiB page splits it in the writing copy. Once a branch owns an anonymous huge page exclusively, writes keep it intact. [Restored pages](environments.md) use private file mappings even for a single branch.

## Virtual memory (`mm.rs`, `paging.rs`)

### Address spaces and mappings

Each process address space (`Mm`, shared by threads and `vfork` children via `Rc`) pairs a page table with a sorted `Vec` of VMAs. Each VMA stores its range, protections, and a `Map` enum (anonymous, private file, or shared file—keeping flags consistent by construction, at most 56 bytes).

- Lookups use binary search (`overlapping`), and unmaps drain VMAs in place.
- **`MAP_SHARED` files** share file frames across processes and `fork`. Read-only fds cannot be mapped or `mprotect`ed writable (`EACCES`, checked via `may_write`).
- **Shared anonymous memory** is backed by an unlinked internal file (`/dev/zero (deleted)` in `/proc/self/maps`), so it shares naturally across `fork` with its pages in RAM.
- File offsets past `MAX_LFS_FILESIZE` fail with `EOVERFLOW`.

### System V shared memory

`shmget` (supporting `IPC_PRIVATE`; non-private keys return `ENOSYS`) creates an unlinked internal file whose inode number is the segment ID. `shmctl` supports `IPC_STAT` and `IPC_RMID`. `shmat` maps the segment whole as a shared file mapping (accepting `SHM_RDONLY`; other addresses or flags return `EINVAL`), using the file's VMA reference count as `shm_nattch`. `shmdt` unmaps it, and removed segments are freed on the next `shm*` call once all attachments detach.

### Demand paging and page faults

Pages are populated on first touch in a single page-table walk to the leaf table:

- **Anonymous**: reads share a single immutable zero frame. Each written page gets its own RAM frame.
- **Shared file** faults borrow immutable image pages or use the file’s RAM pages. A first write to an image page creates a RAM page in the file. Faults past the last page raise `SIGBUS`.
- **Private file** reads use the original image if the file was unchanged at mapping time. The mapping keeps that view even after writes or truncation.
- **Live file reads** through shared mappings and private mappings created after a file change follow the current file page. Holes borrow the same zero frame as anonymous reads. A private write detaches the page from the file.
- **Fault-around (reads)**: maps up to an aligned 32 KiB window (`FAULT_AROUND`) of present file pages around the faulting page.

A live mapping can borrow an image page or the zero frame until the file replaces it. The kernel records the range of changed file offsets. After the syscall or user fault releases user buffers, it drops stale entries for immutable frames in that range. Vectored I/O saves descriptors and checks between buffers. On a switch, a space that missed changes checks all its live file mappings before use. Private RAM copies stay mapped.

Private mappings of unmodified image files record the file's image `extent` (start page and page count) directly in the VMA so faults compute the physical frame by arithmetic without touching the vnode.

Invalid user faults deliver `SIGSEGV` ([processes.md](processes.md)); a syscall's probe of a bad address makes it `EFAULT` ([kernel.md](kernel.md)). Truncation frees unmapped file RAM frames past the new end and zeroes those still mapped. Private copies and private mappings of the original image keep their bytes. A live private read fault past EOF borrows the zero frame and can see regrowth. If an older mapping still holds a RAM page at that offset, a fresh private fault gets a separate zeroed page so it cannot read writes through the older mapping.

### Fork, mmap, mremap, and page-table walks

- **`fork`**: walks each contiguous run of private or shared mappings together, marking private writable pages read-only in both processes (shared RAM pages keep their permissions) with a single TLB flush. Private write faults copy pages with other owners or upgrade sole-owner pages in place.
- **`mmap` and VMA merging**: places unfixed mappings top-down below the 8 MiB stack (ending at `0x7fff_ffff_f000`). Supports `MAP_FIXED` and `MAP_FIXED_NOREPLACE` (`EEXIST` on overlap); hints without either are ignored, and `MAP_32BIT` is logged and ignored. Adjacent compatible private anonymous VMAs (excluding the stack) are merged on `mmap` and `mprotect` (`mm::can_join`). `PROT_NONE` retains the frame in a non-present PTE so both user and kernel accesses fault.
- **`mremap`**: supports `MREMAP_MAYMOVE` (other flags return `EINVAL`, logged), shrinking, growing in place, or moving PTEs leaf-table-by-leaf-table to a new range. Moves transfer whole entries, preserving copy-on-write and first-write traps. The two walks share page tables through `Cell<u64>` when their paths overlap. Growth preserves the file offset limit checked by `mmap`.
- **Fast page-table walks**: `fork`, `munmap`, `mprotect`, `mremap`, and address-space teardown skip absent upper tables and scan leaf tables in 8-entry (cache-line) chunks via bitwise OR. Range updates invalidate changed entries individually up to 32 entries (`FLUSH_ALL_PAST`), then flush the non-global TLB if more entries changed. PTEs are created with Accessed and Dirty bits pre-set to avoid hardware page-walk updates.
- **`madvise` and `mincore`**: `madvise(MADV_DONTNEED)` and `MADV_FREE` drop private mapping pages so they re-fault as zero or file data. `mincore` checks residency per VMA (returning `ENOMEM` across unmapped gaps and validating the output vector up front for `EFAULT`).

### Virtual address layout

- **Fixed-address binaries**: loaded at their linked addresses.
- **PIE binaries**: loaded at `0x5555_5555_4000` (no ASLR), with the `brk` heap immediately above.
- **ELF interpreter (`ld.so`)**: placed via `mmap`.
- **User stack**: 8 MiB region ending at `0x7fff_ffff_f000`.
