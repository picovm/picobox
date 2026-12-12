//! Physical memory: RAM, then the image, one pool of frames for the kernel
//! heap, programs, and files:
//!
//! ```text
//! 0 .. HEAP_START   boot page tables, the kernel and its stack, the boot block
//! HEAP_START ..     each frame's count, the free list, then the kernel heap's
//!                   frames, growing up
//!          .. RAM   page frames for programs, page tables, and files' new
//!                   pages, growing down
//! RAM .. END        the image: its files' pages, theirs from the start
//! ```
//!
//! The heap is mapped at HEAP_VIRT a page at a time, so it takes freed
//! frames as programs do, and the two ends meet only when RAM is all used.
//! The host backs RAM with 2 MiB pages (above `small_pages`) and zeroes
//! each on first touch, so both regions stay packed at their ends, and
//! freed frames are reused first (LIFO): a run touches few host pages, and
//! addresses are the same every run. Freed frames go back to the host
//! (`give_back`) while the program waits for input, so a live environment
//! holds what it uses, not its peak. Frames are counted: fork shares them
//! until one side writes. An image file's pages are frames like any other,
//! with its data from the start, counted from when its node is made
//! (`claim`), and freed when the file is: a freed one reads as the image
//! again once given back, and is zeroed for reuse as any freed frame is.

use crate::{Global, paging, phys};
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};
use kernook_abi::{FRAME_LIST_BYTES, HEAP_START};
use linked_list_allocator::Heap;

pub const PAGE: u64 = kernook_abi::PAGE_SIZE;
/// Where the kernel heap is mapped: a top-level page table entry of its
/// own in the kernel's half, which every address space shares.
const HEAP_VIRT: u64 = 0xffff_c000_0000_0000;

/// The lowest frame handed out from the top so far.
static NEXT: Global<u64> = Global::new(0);
/// The heap's next frame from the bottom: from it up to NEXT, frames never
/// were handed out.
static BOTTOM: Global<u64> = Global::new(0);
/// RAM's size, from the boot block: where the image starts.
static RAM: Global<u64> = Global::new(0);
/// The image's end, page-aligned.
static END: Global<u64> = Global::new(0);
static FREE: Global<Pool> = Global::new(Pool::new());
/// How many mappings share each frame, from END down (the image's, then
/// programs' from RAM's top); a file's frame counts one more, the file's
/// own (`fs::Data`). At HEAP_START, not on the heap, which counts the
/// frames it takes; never used, they read as zero, as the host gave them.
static REFS: Global<&mut [u32]> = Global::new(&mut []);
const _: () = assert!(size_of::<u64>() + size_of::<u32>() == FRAME_LIST_BYTES as usize);

/// Freed frames, reused last freed first.
struct Pool {
    free: Vec<u64>,
    /// free[..released] went back to the host, lazily: they read as their
    /// old data or as zero.
    released: usize,
}

impl Pool {
    const fn new() -> Pool {
        Pool { free: Vec::new(), released: 0 }
    }

    /// A freed frame, zeroed: given back or not, it may hold old data.
    fn pop(&mut self) -> Option<u64> {
        let frame = self.free.pop()?;
        self.released = self.released.min(self.free.len());
        bytes(frame).fill(0);
        Some(frame)
    }

    /// Give the host back the frames freed since the last time, but the
    /// last `keep`.
    fn give_back(&mut self, keep: usize) {
        let to = self.free.len().saturating_sub(keep).max(self.released);
        if to == self.released {
            return;
        }
        // The addresses as they are in memory (little-endian u64s), not a
        // copy: after a process of GBs ends, that would be MBs of heap.
        let frames = &self.free[self.released..to];
        let bytes =
            unsafe { core::slice::from_raw_parts(frames.as_ptr().cast::<u8>(), frames.len() * 8) };
        crate::vmm::give_back(bytes);
        self.released = to;
    }
}

fn refs(frame: u64) -> &'static mut u32 {
    &mut REFS.get()[((*END.get() - frame) / PAGE - 1) as usize]
}

/// It carves allocations from the bottom, which touches few host pages (a
/// buddy allocator writes into each half it splits). Small ones come from
/// a free list for their size (`CLASSES`), each refilled a page at a time:
/// first fit scans the heap's free list, so its cost grew with how
/// fragmented the allocations before had left it.
struct KernelHeap {
    heap: Global<Heap>,
    /// Each class's free blocks, each holding the next's address.
    free: Global<[*mut u8; CLASSES]>,
}

/// Size classes: powers of two from SMALLEST to SMALLEST << (CLASSES - 1).
/// A block cut from a page is aligned to its size.
const CLASSES: usize = 9;
const SMALLEST: usize = 16;

/// `layout`'s size class, unless it is larger than the largest.
fn class(layout: Layout) -> Option<usize> {
    let size = layout.size().max(layout.align()).max(SMALLEST).next_power_of_two();
    let class = (size.trailing_zeros() - SMALLEST.trailing_zeros()) as usize;
    (class < CLASSES).then_some(class)
}

#[global_allocator]
static HEAP: KernelHeap =
    KernelHeap { heap: Global::new(Heap::empty()), free: Global::new([ptr::null_mut(); CLASSES]) };

impl KernelHeap {
    fn first_fit(&self, layout: Layout) -> *mut u8 {
        let heap = self.heap.get();
        loop {
            if let Ok(p) = heap.allocate_first_fit(layout) {
                return p.as_ptr();
            }
            let by = (layout.size() + layout.align()).next_multiple_of(PAGE as usize);
            map_heap(heap.top() as u64, by as u64);
            unsafe { heap.extend(by) };
        }
    }
}

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some(class) = class(layout) else { return self.first_fit(layout) };
        let free = &mut self.free.get()[class];
        if free.is_null() {
            let page =
                self.first_fit(Layout::from_size_align(PAGE as usize, PAGE as usize).unwrap());
            let size = SMALLEST << class;
            for block in (0..PAGE as usize).step_by(size).rev() {
                unsafe { page.add(block).cast::<*mut u8>().write(*free) };
                *free = unsafe { page.add(block) };
            }
        }
        let block = *free;
        *free = unsafe { block.cast::<*mut u8>().read() };
        block
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        match class(layout) {
            Some(class) => {
                let free = &mut self.free.get()[class];
                unsafe { ptr.cast::<*mut u8>().write(*free) };
                *free = ptr;
            }
            None => unsafe { self.heap.get().deallocate(NonNull::new_unchecked(ptr), layout) },
        }
    }
}

/// Map [addr, addr + len) of the heap, each page to a freed frame, else the
/// next from the bottom.
fn map_heap(addr: u64, len: u64) {
    paging::map_kernel(addr, len / PAGE, &mut || {
        FREE.get().pop().unwrap_or_else(|| {
            let bottom = BOTTOM.get();
            if *bottom == *NEXT.get() {
                out_of_memory();
            }
            *bottom += PAGE;
            *bottom - PAGE
        })
    });
}

/// RAM of `ram` bytes, then the image, `image_len` bytes.
pub fn init(ram: u64, image_len: u64) {
    *RAM.get() = ram;
    *NEXT.get() = ram;
    *END.get() = ram + image_len.next_multiple_of(PAGE);
    let frames = (*END.get() / PAGE) as usize;
    *REFS.get() = unsafe { core::slice::from_raw_parts_mut(phys(HEAP_START).cast(), frames) };
    // The free list after the counts (FRAME_LIST_BYTES a frame in all,
    // which the VMM's small_pages counts on), off the heap too: it takes
    // freed frames. A Vec over memory the allocator never gave, with room
    // for every frame, so it never grows (which would free it to the
    // heap). The host backs only the pages that fill.
    let list = HEAP_START + (frames * size_of::<u32>()).next_multiple_of(size_of::<u64>()) as u64;
    FREE.get().free = unsafe { Vec::from_raw_parts(phys(list).cast(), 0, frames) };
    *BOTTOM.get() = (list + (frames * size_of::<u64>()) as u64).next_multiple_of(PAGE);
    map_heap(HEAP_VIRT, PAGE);
    unsafe { HEAP.heap.get().init(HEAP_VIRT as *mut u8, PAGE as usize) };
}

pub fn ram() -> u64 {
    *RAM.get()
}

/// RAM is all used, by programs or the kernel: the run ends, killed (137,
/// as Docker's OOM killer), not a panic. The limit is the VM's: a harness
/// that needs more raises `-m`.
pub fn out_of_memory() -> ! {
    crate::log!("out of memory: the run ends, killed");
    crate::vmm::exit(128 + linux_raw_sys::general::SIGKILL as u64)
}

pub fn bytes(frame: u64) -> &'static mut [u8] {
    unsafe { core::slice::from_raw_parts_mut(phys(frame), PAGE as usize) }
}

/// RAM not in use: never handed out, and freed.
pub fn free_bytes() -> u64 {
    *NEXT.get() - *BOTTOM.get() + FREE.get().free.len() as u64 * PAGE
}

/// A zeroed frame, for the kernel or a program.
pub fn alloc() -> u64 {
    let frame = match FREE.get().pop() {
        Some(frame) => frame,
        // Never used, so still zero, as the host gave it.
        None => {
            let next = NEXT.get();
            if *next == *BOTTOM.get() {
                out_of_memory();
            }
            *next -= PAGE;
            *next
        }
    };
    *refs(frame) = 1;
    frame
}

/// RAM a file's write leaves to the kernel and programs: with none left,
/// the next pipe buffer or heap page after an ENOSPC ended the run (a
/// shell's `dd | grep` under `-m 128m`, as the kernel's heap grew).
const FILE_RESERVE: u64 = 4 << 20;

/// A zeroed frame for a file's page; None if RAM is all but used, so that
/// a write is ENOSPC and the run goes on (the writer's exit frees enough
/// for the next step to delete files).
pub fn alloc_file() -> Option<u64> {
    (free_bytes() > FILE_RESERVE).then(alloc)
}

/// The image's `pages` from `first`, a file's from now: counted one each,
/// the file's own.
pub fn claim(first: u64, pages: u64) {
    let last = (*END.get() - first) / PAGE;
    REFS.get()[(last - pages) as usize..last as usize].fill(1);
}

/// One more mapping of `frame`.
pub fn share(frame: u64) {
    *refs(frame) += 1;
}

/// Whether a write must copy `frame` first (a shared mapping's never is).
pub fn needs_copy(frame: u64) -> bool {
    *refs(frame) > 1
}

/// One mapping of `frame` fewer; the last frees it.
pub fn release(frame: u64) {
    let refs = refs(frame);
    *refs -= 1;
    if *refs == 0 {
        FREE.get().free.push(frame);
    }
}

/// Free frames kept back from the host (32 MiB), the last freed, which are
/// reused first: a typical next step runs in them, without the host
/// faulting pages in again (giving all back cost a Python step 9%, and a
/// step writing and deleting a 32 MiB file 2x).
const KEEP: usize = 8192;

/// Give the host back the frames freed since the last time, but `KEEP`.
pub fn give_back() {
    FREE.get().give_back(KEEP);
}

/// Uptime, total and free RAM (bytes), and one process: what programs size
/// caches and worker pools by.
pub fn sysinfo(info: u64) -> crate::Result<u64> {
    let mut si: linux_raw_sys::system::sysinfo = unsafe { core::mem::zeroed() };
    si.uptime = (crate::time::read_clock() / crate::time::SEC) as _;
    si.totalram = ram();
    si.freeram = free_bytes();
    si.procs = 1;
    si.mem_unit = 1;
    crate::user::write_struct(info, &si)?;
    Ok(0)
}
