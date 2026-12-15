//! A VM's memory: guest RAM and the image, mapped into the VMM's
//! process.

use super::*;

/// Page-aligned host memory from `mmap`, unmapped on drop. Untouched pages
/// cost nothing, so guest RAM can be generous.
pub struct Mmap {
    pub(crate) ptr: *mut u8,
    pub(crate) len: usize,
}

/// Guest memory: the writable mapping holds the kernel's part (below
/// `RAM_START`), then `ram` bytes of RAM; the image is a read-only mapping
/// of its own from META. The fields are the crate's alone, and it makes a
/// Memory only by `from_map`, so every Memory passes its check that RAM is
/// within the mapping, which the unsafe code relies on.
pub struct Memory {
    pub(crate) map: Mmap,
    ram: u64,
    /// From META: the image's files, or a test's reserved page.
    pub(crate) image: Mmap,
    /// The ranges `map_file` mapped, whose untouched pages are still the
    /// file's: a checkpoint reads them in.
    pub mapped: Vec<Range<usize>>,
}

/// An image as a VM maps it: its layers' files, oldest first, and its
/// metadata's, each by fd and length.
pub struct Image {
    pub layers: Vec<(RawFd, usize)>,
    pub meta: (RawFd, usize),
    /// The kernel, a flat binary in a file, by fd and page-padded length.
    pub kernel: (RawFd, usize),
}

// SAFETY: the mapping is the Mmap's own, unmapped only by its drop; a
// layer is mapped read-only, so VMs on several threads can share it, and
// every write to guest RAM goes through the `Memory` that owns it, under
// `&mut`.
unsafe impl Send for Mmap {}
// SAFETY: as Send's.
unsafe impl Sync for Mmap {}

impl Memory {
    /// A VM's memory: the kernel's part and `ram` bytes of zeroed RAM (the
    /// kernel's slot copy-on-write from its file), and the image read-only
    /// (the guest copies a file into RAM before changing it, files.md's
    /// I1), so VMs share its pages in the host's page cache. RAM is in
    /// 2 MiB host pages (shorter EPT walks), except where an idle
    /// environment's few pages are: the kernel's part, RAM's first 2 MiB
    /// (files' frames) and its top 2 MiB (program frames). Whole 2 MiB pages
    /// there would cost each VM MBs for nothing.
    pub fn new(ram: u64, image: &Image) -> io::Result<Self> {
        let huge = HUGE_PAGE_SIZE as usize;
        let ram_end = (RAM_START + ram) as usize;
        let map = reserve(ram_end, RW)?;
        let low = RAM_START as usize + huge;
        let high = ram_end - huge;
        // SAFETY: a hint on the mapping's own range; nothing in it changes.
        unsafe { libc::madvise(map.ptr.wrapping_add(low).cast(), high - low, libc::MADV_HUGEPAGE) };
        // The rest refuse them, else a host whose THP is "always" gives them
        // 2 MiB pages.
        for (at, len) in [(0, low), (high, huge)] {
            // SAFETY: as the hint above.
            unsafe { libc::madvise(map.ptr.wrapping_add(at).cast(), len, libc::MADV_NOHUGEPAGE) };
        }
        // The kernel in its slot, copy-on-write from its file: only its
        // writes (.data, .bss) copy a page.
        let (fd, kernel_len) = image.kernel;
        let slot = map.ptr.wrapping_add(KERNEL_SLOT.0 as usize).cast();
        // SAFETY: MAP_FIXED over the kernel's slot, which nothing has
        // touched: the kernel's bytes go where zeros were.
        mmap_result(unsafe { libc::mmap(slot, kernel_len, RW, FIXED, fd, 0) })?;
        Ok(Memory::from_map(map, ram, map_image(image)?))
    }

    /// `map` as guest memory, the kernel's part and then `ram` bytes of
    /// RAM, and `image` from META. The one way to make a Memory.
    pub fn from_map(map: Mmap, ram: u64, image: Mmap) -> Self {
        assert!((RAM_START + ram) as usize <= map.len, "RAM is in the mapping");
        Memory { map, ram, image, mapped: Vec::new() }
    }

    /// The kernel's part and RAM, all the guest writes, to read.
    pub fn guest_bytes(&self) -> &[u8] {
        &self.map[..(RAM_START + self.ram) as usize]
    }

    /// The guest's u16 at `at` in its kernel's part.
    fn guest_u16(&self, at: usize) -> u16 {
        let words = self.guest_bytes();
        u16::from_le_bytes([words[at], words[at + 1]])
    }

    /// Give the host back each 2 MiB page of RAM whose frames are all free,
    /// by the kernel's counts (abi's `HUGE_PAGES`), only with the vCPU
    /// stopped at a call, so the counts are final. Whole pages only:
    /// part of one would split it into 4 KiB pages. The counts are the
    /// guest's words, but the addresses are ours and within RAM, so a wrong
    /// count costs only the guest its data. `advice` is MADV_FREE (lazily;
    /// the kernel zeroes a frame it reuses) or MADV_DONTNEED (at once, before
    /// a fork). MADV_FREE refuses a restore's file-mapped pages, which then
    /// go at once. Then RAM's top page's freed frames (`give_back_top`).
    pub fn give_back(&mut self, advice: libc::c_int) {
        let pages = (self.ram / HUGE_PAGE_SIZE) as usize;
        // The first page's count: each page's is a record further.
        let first = HUGE_PAGES.0 as usize + mem::offset_of!(HugePage, allocated);
        let count = |page: usize| self.guest_u16(first + page * HUGE_PAGE_BYTES as usize);
        let allocated: Vec<u16> = (0..pages).map(count).collect();
        for range in free_ranges(&allocated) {
            let to = self.map.ptr.wrapping_add(RAM_START as usize + range.start).cast();
            // SAFETY: the range is RAM's (`free_ranges`), the guest's to give
            // up; no reference of ours reads it after.
            let given = unsafe { libc::madvise(to, range.len(), advice) };
            if given != 0 {
                // SAFETY: as above.
                unsafe { libc::madvise(to, range.len(), libc::MADV_DONTNEED) };
            }
        }
        self.give_back_top();
    }

    /// Give the host back the freed frames of RAM's top 2 MiB (4 KiB host
    /// pages), one by one, with MADV_DONTNEED (MADV_FREE's would stay
    /// charged to the VM until the host reclaims them). They are the
    /// page's free list, the guest's words: the walk takes at most a page's
    /// frames and stops at a place past the page, so a bad list gives back
    /// only frames of the guest's own top page.
    fn give_back_top(&mut self) {
        let top = (self.ram / HUGE_PAGE_SIZE) as usize - 1;
        let record = HUGE_PAGES.0 as usize + top * HUGE_PAGE_BYTES as usize;
        // A place is a frame's offset in the page plus one, 0 ending the list.
        let mut place = self.guest_u16(record + mem::offset_of!(HugePage, head)) as usize;
        for _ in 0..HUGE_PAGE_FRAMES {
            // The list's end, or a place past the page (a bad list's).
            if place == 0 || place > HUGE_PAGE_FRAMES {
                break;
            }
            let index = top * HUGE_PAGE_FRAMES + (place - 1);
            let at = RAM_START as usize + index * PAGE_SIZE as usize;
            let frame = self.map.ptr.wrapping_add(at).cast();
            // SAFETY: a frame of RAM's top page (`place` is within it), the
            // guest's to give up.
            unsafe { libc::madvise(frame, PAGE_SIZE as usize, libc::MADV_DONTNEED) };
            // A freed frame's count is its link, the next place: the low
            // half of its u32, all of any link up to HUGE_PAGE_FRAMES.
            place = self.guest_u16(FRAMES.0 as usize + index * FRAME_BYTES as usize) as usize;
        }
    }

    /// `len` bytes of the file `fd` from `offset` over the kernel's part and
    /// RAM at `at`, copy-on-write: a checkpoint's pages.
    pub fn map_file(&mut self, at: usize, len: usize, fd: RawFd, offset: u64) -> io::Result<()> {
        assert!(at + len <= self.guest_bytes().len(), "within the kernel's part and RAM");
        let to = self.map.ptr.wrapping_add(at).cast();
        // SAFETY: MAP_FIXED over the mapping's own range (the assert), which
        // `&mut` says nothing else borrows.
        mmap_result(unsafe { libc::mmap(to, len, RW, FIXED, fd, offset as i64) })?;
        self.mapped.push(at..at + len);
        Ok(())
    }

    /// The kernel's part and RAM, to write.
    pub fn guest_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the mapping's first part (within it: `from_map`) lives as long
        // as self, `&mut` borrows it alone, and it is mapped read-write.
        unsafe { slice::from_raw_parts_mut(self.map.ptr, (RAM_START + self.ram) as usize) }
    }
}

/// Guest memory's protection.
pub(crate) const RW: i32 = libc::PROT_READ | libc::PROT_WRITE;
/// A mapping over part of guest memory, copy-on-write.
const FIXED: i32 = libc::MAP_PRIVATE | libc::MAP_FIXED;

/// At least `len` bytes of fresh anonymous memory in whole 2 MiB pages,
/// which Linux (6.7 on) places on a 2 MiB boundary: KVM maps a 2 MiB host
/// page as one only where guest and host addresses agree within it.
pub(crate) fn reserve(len: usize, prot: i32) -> io::Result<Mmap> {
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
    Mmap::new(len.next_multiple_of(HUGE_PAGE_SIZE as usize), prot, flags, -1)
}

/// The image as the guest sees it from META: its metadata, then from
/// LAYERS its layers, each from a 2 MiB boundary, so the page cache's
/// 2 MiB pieces map whole. The gaps stay reserved, `PROT_NONE`, and a
/// guest's access there ends its VM.
fn map_image(image: &Image) -> io::Result<Mmap> {
    let huge = HUGE_PAGE_SIZE as usize;
    let mut files = vec![(0, image.meta)];
    let mut end = (LAYERS - META) as usize;
    for &file in &image.layers {
        files.push((end, file));
        end += file.1.next_multiple_of(huge);
    }
    let reserved = reserve(end, libc::PROT_NONE)?;
    for (at, (fd, len)) in files {
        let to = reserved.ptr.wrapping_add(at).cast();
        // SAFETY: MAP_FIXED over the reservation's own range, which
        // nothing has touched.
        mmap_result(unsafe { libc::mmap(to, len, libc::PROT_READ, FIXED, fd, 0) })?;
        // SAFETY: a hint on the range just mapped.
        unsafe { libc::madvise(to, len, libc::MADV_HUGEPAGE) };
    }
    Ok(reserved)
}

impl Mmap {
    pub fn new(len: usize, prot: i32, flags: i32, fd: i32) -> io::Result<Self> {
        let len = len.next_multiple_of(PAGE_SIZE as usize);
        // SAFETY: a new mapping, where the kernel chooses (no MAP_FIXED from
        // our callers): it replaces nothing.
        let ptr = unsafe { libc::mmap(ptr::null_mut(), len, prot, flags, fd, 0) };
        mmap_result(ptr)?;
        Ok(Mmap { ptr: ptr as *mut u8, len })
    }
}

/// What the mmap that returned `ptr` did: its error, if it failed.
fn mmap_result(ptr: *mut libc::c_void) -> io::Result<()> {
    if ptr == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(()) }
}

impl std::ops::Deref for Mmap {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: the mapping, `len` bytes, lives as long as self, and is
        // readable where it is dereferenced: guest RAM's and a file's
        // mapping. The image's, with PROT_NONE gaps, and a test's or fuzz
        // target's reserved page are only ever passed by address.
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        // SAFETY: the mapping is self's, and no borrow of it outlives self.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test's image: a page reserved, as a fuzz target's.
    fn no_image() -> Mmap {
        reserve(PAGE_SIZE as usize, libc::PROT_NONE).unwrap()
    }

    /// No Memory has RAM past its mapping, which RAM's size alone would
    /// fit, as the kernel's part comes first: `give_back`'s madvise would
    /// reach beyond it.
    #[test]
    #[should_panic(expected = "RAM is in the mapping")]
    fn ram_past_the_mapping_is_refused() {
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let map = Mmap::new(RAM_START as usize, RW, flags, -1);
        Memory::from_map(map.unwrap(), PAGE_SIZE, no_image());
    }

    /// `give_back` drops whole the 2 MiB pages of RAM counted free, and
    /// nothing else: not a page with a count, however large, nor the
    /// kernel's part, whatever the list's links.
    #[test]
    fn give_back_takes_only_pages_counted_all_free() {
        const PAGES: usize = 6;
        let huge = HUGE_PAGE_SIZE as usize;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let map = Mmap::new(RAM_START as usize + PAGES * huge, RW, flags, -1);
        let mut memory = Memory::from_map(map.unwrap(), (PAGES * huge) as u64, no_image());
        memory.guest_bytes_mut()[..huge].fill(1);
        memory.guest_bytes_mut()[RAM_START as usize..].fill(1);
        for (page, count) in [0, 1, 0, u16::MAX, 0, 0].into_iter().enumerate() {
            let at = HUGE_PAGES.0 as usize + page * HUGE_PAGE_BYTES as usize;
            // The list's fields all ones: the top page's head is then past
            // its page, so its walk gives back nothing.
            let record = &mut memory.guest_bytes_mut()[at..][..HUGE_PAGE_BYTES as usize];
            record.fill(u8::MAX);
            record[..2].copy_from_slice(&count.to_le_bytes());
        }
        memory.give_back(libc::MADV_DONTNEED);

        let page = |p: usize| &memory.guest_bytes()[RAM_START as usize + p * huge..][..huge];
        let all_are = |byte: u8, bytes: &[u8]| bytes.iter().all(|&b| b == byte);
        assert!(all_are(1, page(1)) && all_are(1, page(3)), "a page kept is changed");
        assert!(all_are(1, &memory.guest_bytes()[..huge]), "the kernel's part is changed");
        let given = [0, 2, 4, 5].iter().all(|&p| all_are(0, page(p)));
        assert!(given, "a page not given back whole");
    }

    /// A free page a restore mapped from its file, which the guest wrote,
    /// goes back at MADV_FREE (which file mappings refuse): it reads the
    /// file's bytes again.
    #[test]
    fn give_back_takes_a_restores_mapped_page() {
        use std::io::Write;
        use std::os::fd::{AsRawFd, FromRawFd};
        let huge = HUGE_PAGE_SIZE as usize;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let map = Mmap::new(RAM_START as usize + huge, RW, flags, -1);
        let mut memory = Memory::from_map(map.unwrap(), huge as u64, no_image());
        // SAFETY: a new fd, owned by the File alone.
        let mut file =
            unsafe { std::fs::File::from_raw_fd(libc::memfd_create(c"page".as_ptr(), 0)) };
        file.write_all(&vec![2; huge]).unwrap();
        memory.map_file(RAM_START as usize, huge, file.as_raw_fd(), 0).unwrap();
        memory.guest_bytes_mut()[RAM_START as usize..].fill(1);
        memory.give_back(libc::MADV_FREE);
        let page = &memory.guest_bytes()[RAM_START as usize..];
        assert!(page.iter().all(|&b| b == 2), "the guest's copy kept");
    }

    /// `give_back` gives back the top page's freed frames as well, as a
    /// branch's and a checkpoint's needs: that page in use, one frame on its
    /// list.
    #[test]
    fn give_back_takes_the_top_page_s_freed_frames() {
        let huge = HUGE_PAGE_SIZE as usize;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let map = Mmap::new(RAM_START as usize + huge, RW, flags, -1);
        let mut memory = Memory::from_map(map.unwrap(), huge as u64, no_image());
        memory.guest_bytes_mut()[RAM_START as usize..].fill(1);
        let allocated = HUGE_PAGES.0 as usize + mem::offset_of!(HugePage, allocated);
        let head = HUGE_PAGES.0 as usize + mem::offset_of!(HugePage, head);
        memory.guest_bytes_mut()[allocated..][..2].copy_from_slice(&1u16.to_le_bytes());
        // The list: the second frame (its place plus one), then its end.
        memory.guest_bytes_mut()[head..][..2].copy_from_slice(&2u16.to_le_bytes());
        let link = FRAMES.0 as usize + FRAME_BYTES as usize;
        memory.guest_bytes_mut()[link..][..4].copy_from_slice(&0u32.to_le_bytes());
        memory.give_back(libc::MADV_DONTNEED);
        let is_zero = |index: usize| {
            let at = RAM_START as usize + index * PAGE_SIZE as usize;
            memory.guest_bytes()[at..][..PAGE_SIZE as usize].iter().all(|&b| b == 0)
        };
        assert!(is_zero(1), "the freed frame kept");
        assert!(!is_zero(0), "a frame in use given back");
    }

    /// `give_back_top` gives back exactly the frames on the top page's free
    /// list: other pages untouched, a cycle walked no further than a page's
    /// frames, and nothing past a link outside the page.
    #[test]
    fn give_back_top_walks_its_page_s_list_within_bounds() {
        const PAGES: usize = 3;
        let top = (PAGES - 1) * HUGE_PAGE_FRAMES;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let map = Mmap::new(RAM_START as usize + PAGES * HUGE_PAGE_SIZE as usize, RW, flags, -1);
        let mut memory =
            Memory::from_map(map.unwrap(), (PAGES * HUGE_PAGE_SIZE as usize) as u64, no_image());
        let top_record = HUGE_PAGES.0 as usize + (PAGES - 1) * HUGE_PAGE_BYTES as usize;
        let head = top_record + mem::offset_of!(HugePage, head);
        // The top page's places given back by a list of `links` (place to
        // place, each plus one), its head the first's.
        let walk = |memory: &mut Memory, links: &[(u32, u32)]| {
            memory.guest_bytes_mut()[RAM_START as usize..].fill(1);
            memory.guest_bytes_mut()[head..][..2]
                .copy_from_slice(&(links[0].0 as u16).to_le_bytes());
            for &(from, to) in links {
                let at = FRAMES.0 as usize + (top + from as usize - 1) * FRAME_BYTES as usize;
                memory.guest_bytes_mut()[at..][..4].copy_from_slice(&to.to_le_bytes());
            }
            memory.give_back_top();
            let frame = |index: usize| {
                let at = RAM_START as usize + index * PAGE_SIZE as usize;
                memory.guest_bytes()[at..][..PAGE_SIZE as usize].iter().all(|&b| b == 0)
            };
            assert!(!frame(top - 1) && !frame(0), "another page's frame given back");
            (0..HUGE_PAGE_FRAMES).filter(|&place| frame(top + place)).collect::<Vec<_>>()
        };
        assert_eq!(walk(&mut memory, &[(1, 3), (3, 512), (512, 0)]), [0, 2, 511]);
        // A cycle, then a link past the page.
        assert_eq!(walk(&mut memory, &[(5, 6), (6, 5)]), [4, 5]);
        assert_eq!(walk(&mut memory, &[(7, 8), (8, u32::MAX)]), [6, 7]);
        assert_eq!(walk(&mut memory, &[(513, 1)]), []);
    }
}
