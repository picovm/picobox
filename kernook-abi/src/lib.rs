//! The interface between the VMM and the guest kernel. Both depend on this
//! crate, so they can't disagree about it.
//!
//! The guest and the host exchange bytes on numbered channels, by seven
//! calls (docs/vmm.md), each synchronous: the request in HYPERCALL_BUF_ADDR, a
//! `Request` head (op, channel, arg, flags: four u32s) then the op's
//! data; the response in the same place, a `Response` head (the request's op
//! and channel, kept where they were; the result, an i64 count or -errno;
//! the host's time, a u64) then the op's data. WAIT waits, for time to
//! pass or for a channel (STDIN's input too), and so does a RECV of STDIN
//! from a host that reads it blocking (`nook run -i`). All little-endian
//! (`read_head` and `write_head` read and write the heads). Each call's
//! layout, after the heads (`-` for none, unused fields 0):
//!
//! ```text
//! DIAL     request  channel: a free one, >= FIRST_DIALED, the guest's
//!                   choice; flags: DIAL_STREAM (TCP), DIAL_DATAGRAM
//!                   (UDP), or DIAL_PING (ICMP or ICMPv6 datagrams,
//!                   Linux's ping socket); data: a sockaddr, the peer (a
//!                   datagram channel's: its family alone, a u16)
//!          response result: 0 (a stream's connect goes on in the
//!                   background), or -errno (no channel then); data: -
//!          again    flags DIAL_AGAIN, on a stream dialed; data: the
//!                   peer again; result: how its connect goes, as
//!                   Linux's repeated connect answers it (-EALREADY going
//!                   on, 0 or -EISCONN done, or its error)
//!          listen   flags DIAL_LISTEN; data: a sockaddr on the host's
//!                   loopback, which the host binds and listens on;
//!                   result: 0, or -errno (-EADDRINUSE: taken)
//! SEND     request  channel: STDOUT, STDERR, LOG, or a dialed one; arg:
//!                   the destination sockaddr's length (a datagram
//!                   channel's; 0 for none); data: that sockaddr, then
//!                   the bytes
//!          response result: how many the host took, or -errno (-EAGAIN:
//!                   none fit); data: -
//! RECV     request  channel: a dialed one, or STDIN; arg: the most to
//!                   take; flags: Linux's MSG_PEEK or 0; data: -
//!          response result: how many came (0: the end), or -errno
//!                   (-EAGAIN: none yet); data: the bytes, and on a
//!                   datagram channel, before them, the sender: a
//!                   sockaddr_in or sockaddr_in6 in SOCKADDR_IN6_SIZE
//!                   bytes (past a sockaddr_in's 16, left unwritten)
//!                   A listening channel's accepts: arg the channel, a
//!                   free one, for the connection; result: it, or -errno
//!                   (-EAGAIN: none yet); data: the peer, a sockaddr in
//!                   SOCKADDR_IN6_SIZE bytes
//!                   A dialed channel's never waits; STDIN's is the guest
//!                   asking for its next input, responded to at once by a
//!                   live environment (-EAGAIN: none yet, for a WAIT to
//!                   await) and read blocking by `nook run -i`; a host
//!                   may stop the VM after it (a branch, a snapshot)
//! WAIT     request  arg: the frames freed since the last give-back,
//!                   less those taken again since; channel, flags: -;
//!                   data: a timeout (u64 ns, FOREVER for none), then a
//!                   (channel, events) pair of u32s for each dialed
//!                   channel or STDIN awaited, each once, one at least
//!                   (events: POLL*, and EDGE)
//!          response result: the ns that passed; data: the ready list, a
//!                   u32 of events for each pair asked, in its order (0:
//!                   none yet); one with an error or hung up, or that the
//!                   host doesn't know (a branch's copy's, a replay's),
//!                   has all it awaits at once, with POLLERR and POLLHUP,
//!                   and EDGE and POLLNVAL for one unknown: for its
//!                   reader or writer to find; none ready before the
//!                   timeout: the host wants memory back (RELEASE)
//! HANGUP   request  channel; flags: Linux's SHUT_RD, SHUT_WR, or
//!                   SHUT_RDWR, or HANGUP_CLOSE, after which the channel
//!                   is gone; data: -
//!          response result: 0 or -errno; data: -
//! RELEASE  request  data: the addresses (u64s) of free whole 2 MiB pages
//!                   (`HUGE_PAGE_SIZE`), which the host may take back
//!                   (they read as their old data or zero after)
//!          response result: the bytes taken; data: -
//! EXIT     request  flags: the program's exit code, or EXIT_PANIC if
//!                   the kernel panicked (after logging why); data: -
//!          response none: the VM is done
//! ```
//!
//! A call on a channel the host doesn't know is -ECONNRESET (but a
//! HANGUP_CLOSE, 0). Output's and RELEASE's responses are how many bytes they took. Only responses
//! that bring something from outside carry the host's time: a WAIT's, and
//! a RECV's that isn't -errno; the rest, 0. errnos are
//! Linux's, and so are sockaddrs (sockaddr_in and sockaddr_in6, which go
//! between the guest and the host's calls as they are).
//!
//! Guest physical memory map:
//!
//! ```text
//! 0x00_0000_0000  RAM, Boot::ram bytes
//!   0x0000_1000    the boot page tables, written by the VMM
//!   0x0010_0000    kernel, a flat binary; its stack grows down from here
//!   0x0018_0000    BOOT_ADDR: boot information, written by the VMM (up to HYPERCALL_BUF_ADDR)
//!   0x001c_0000    HYPERCALL_BUF_ADDR: what crosses the boundary, HYPERCALL_BUF_SIZE bytes
//!   0x0020_0000    FRAME_LISTS: the kernel's frame lists, its inode table,
//!                  then its heap and the rest, the kernel's to lay out
//!                  (docs/memory.md)
//! Boot::ram       the image: its layers (kernook-image), then its metadata,
//!                 each from a HUGE_PAGE_SIZE boundary (the gaps between
//!                 never used), mapped read-only (a guest write ends
//!                 the run); a file's first change copies it into RAM
//!                 (docs/memory.md)
//! ```
//!
//! The kernel runs in the higher half: it is linked at
//! KERNEL_VIRT + KERNEL_ADDR, and reaches physical address p at
//! DIRECT_MAP + p. The lower half belongs to the program.
//!
//! Boot information: a `Boot`, then argc + envc + 1 NUL-terminated
//! strings: the command, its environment, and its working directory
//! (`boot_block` writes it, `read_boot` reads it).
//!
//! Last, the CPU state both sides set up: the kernel's segment selectors,
//! rflags' reserved bit, the extended state (XCR0), and the MSRs syscall
//! uses.

#![no_std]

extern crate alloc;

use alloc::vec::Vec;

// ## The calls
//
// Each call's flags are its own (and so are its arg's): DIAL_AGAIN and
// HANGUP_CLOSE are both 3, in two namespaces.

/// Data goes through memory: a VM exit per write or read, not per 8 bytes.
pub const HYPERCALL_BUF_ADDR: u64 = 0x1c_0000;
pub const HYPERCALL_BUF_SIZE: usize = 64 << 10;

/// The hypercall: an I/O port. Writing the length (u32, `out`) of a
/// request in HYPERCALL_BUF_ADDR makes the call; when the write completes, any response
/// is in HYPERCALL_BUF_ADDR. A port, not MMIO: KVM hands a port write over
/// without decoding the instruction, a fifth of a call less (the measurements).
pub const HYPERCALL_PORT: u16 = 0x10;

/// The calls' numbers.
pub const DIAL: u32 = 1;
pub const SEND: u32 = 2;
pub const RECV: u32 = 3;
pub const WAIT: u32 = 4;
pub const HANGUP: u32 = 5;
pub const RELEASE: u32 = 6;
pub const EXIT: u32 = 7;
/// The calls' names, by number (0 none of them), for people reading them.
pub const OP_NAMES: [&str; 8] = ["?", "DIAL", "SEND", "RECV", "WAIT", "HANGUP", "RELEASE", "EXIT"];

/// DIAL's modes, in its flags: what to dial (a connection, a datagram
/// socket, or a listener), or, on a stream dialed, how its connect goes.
pub const DIAL_STREAM: u32 = 1;
pub const DIAL_DATAGRAM: u32 = 2;
pub const DIAL_AGAIN: u32 = 3;
pub const DIAL_LISTEN: u32 = 4;
pub const DIAL_PING: u32 = 5;

/// HANGUP's hows, in its flags, past Linux's SHUT_RD, SHUT_WR, and
/// SHUT_RDWR (0 to 2): the channel is gone.
pub const HANGUP_CLOSE: u32 = 3;

/// EXIT's flags past the program's exit code (0 to 255): the kernel
/// panicked.
pub const EXIT_PANIC: u32 = 256;

/// WAIT's timeout for none: until a channel has an event.
pub const FOREVER: u64 = u64::MAX;
/// WAIT's event past the POLL* ones: something came on the channel (bytes,
/// a datagram, room to send, an error) since a WAIT's response last had EDGE for
/// it, even on a channel ready already: an edge for EPOLLET
/// (docs/network.md).
pub const EDGE: u32 = 1 << 16;

/// The most one RECV brings, past a datagram's sender.
pub const MAX_RECV: usize = HYPERCALL_BUF_SIZE - RESPONSE_HEAD - SOCKADDR_IN6_SIZE;
/// A RECV's room for a datagram's sender: a sockaddr_in6's size.
pub const SOCKADDR_IN6_SIZE: usize = 28;

/// The channels there from boot; dialed ones are numbered from
/// FIRST_DIALED.
pub const STDIN: u32 = 0;
pub const STDOUT: u32 = 1;
pub const STDERR: u32 = 2;
pub const LOG: u32 = 3;
pub const FIRST_DIALED: u32 = 4;

// ## The request and response heads

/// A request's head; the op's data follows. `arg` and `flags` are each
/// op's own (the calls above), 0 where it has none.
#[repr(C)]
pub struct Request {
    pub op: u32,
    pub channel: u32,
    /// SEND's destination sockaddr's length; RECV's most to take.
    pub arg: u32,
    /// DIAL's DIAL_*; RECV's MSG_PEEK; HANGUP's SHUT_* or HANGUP_CLOSE;
    /// and EXIT's exit code, or EXIT_PANIC.
    pub flags: u32,
}

/// A response's head: the call it responds to (its request's op and channel,
/// where they were, so a journal of responses reads alone), the result (a
/// count, or -errno), and the host's time (ns since 1970, or 0: the
/// guest's wall clock catches up to it; the one place real time comes in;
/// see the calls above); the op's data follows.
#[repr(C)]
pub struct Response {
    pub op: u32,
    pub channel: u32,
    pub result: i64,
    pub time: u64,
}

/// Respond to the request in `buf` with `result` and `time`: its op and
/// channel, where the response's are, stay.
pub fn write_response(buf: &mut [u8], result: i64, time: u64) {
    write_head(buf, Response { result, time, ..read_head(buf) });
}

pub const REQUEST_HEAD: usize = size_of::<Request>();
pub const RESPONSE_HEAD: usize = size_of::<Response>();

/// The head at the start of `buf`. Every head is integers alone, so any
/// bytes are one; a `bool` or a reference in a head would make this UB.
pub fn read_head<T>(buf: &[u8]) -> T {
    unsafe { buf[..size_of::<T>()].as_ptr().cast::<T>().read_unaligned() }
}

/// Put `head` at the start of `buf`; its data follows.
pub fn write_head<T>(buf: &mut [u8], head: T) {
    unsafe { buf[..size_of::<T>()].as_mut_ptr().cast::<T>().write_unaligned(head) }
}

// ## The memory layout

pub const PAGE_SIZE: u64 = 4096;
/// The host's large pages, which back RAM above `small_pages_end`, and
/// what RELEASE gives back; each of the image's files starts on one, so
/// the host and KVM map its page cache's 2 MiB pieces whole.
pub const HUGE_PAGE_SIZE: u64 = 2 << 20;
/// Where the kernel's frame counts start, then its free list, its table
/// of the image's inodes, and its heap's frames, after the kernel and the
/// boot block.
pub const FRAME_LISTS: u64 = 2 << 20;
/// The kernel's frame lists' bytes for each frame of RAM and the image: a
/// frame's count (u32), and a free frame's address (u64).
pub const FRAME_LIST_BYTES: u64 = 12;
/// The inode table's bytes for each of the image metadata's inodes: a
/// pointer to the kernel's inode made of it, if one is.
pub const INODE_SLOT_BYTES: u64 = 8;

/// The host backs RAM above this with 2 MiB pages, below it with 4 KiB
/// ones: the kernel, its frame lists, its table of the metadata's `inodes`,
/// and the heap's next 2 MiB touch little of theirs.
pub const fn small_pages_end(ram_and_image: u64, inodes: u64) -> u64 {
    let tables = ram_and_image / PAGE_SIZE * FRAME_LIST_BYTES + inodes * INODE_SLOT_BYTES;
    FRAME_LISTS + tables.next_multiple_of(HUGE_PAGE_SIZE) + HUGE_PAGE_SIZE
}

/// The boot page tables, which the VMM writes and the kernel extends: the
/// format of their entries is shared too.
pub const BOOT_PAGE_TABLES: u64 = 0x1000;
/// A page-table entry's bits, and the entries in a table.
pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
/// Kept in the TLB across CR3 switches (with CR4.PGE): the kernel's half,
/// the same in every address space.
pub const GLOBAL: u64 = 1 << 8;
pub const TABLE_ENTRIES: usize = 512;
/// The kernel's link address (see kernook-kernel/build.rs).
pub const KERNEL_ADDR: u64 = 0x10_0000;

/// RAM and the image together: the 512 GiB the kernel's direct map covers.
pub const MEMORY_MAX: u64 = 512 << 30;
pub const KERNEL_VIRT: u64 = 0xffff_ffff_8000_0000;
pub const DIRECT_MAP: u64 = 0xffff_8000_0000_0000;

// ## The boot block, and the state the kernel starts in

/// Below 2 MiB with the kernel, so that a run touches few of the host's
/// 2 MiB pages, each of which the host zeroes on first touch.
pub const BOOT_ADDR: u64 = 0x18_0000;
/// The boot information's fixed part, at BOOT_ADDR, written by the VMM.
#[repr(C, packed)]
pub struct Boot {
    /// Where in the image its metadata is: after its layers, oldest first,
    /// oldest first from the end of RAM, each from a 2 MiB boundary.
    pub meta: u64,
    /// The wall clock at boot, in ns since 1970.
    pub boot_time_ns: u64,
    /// The random stream's seed (`nook run --seed`); 0, the default,
    /// leaves the kernel's fixed state as it is.
    pub seed: u32,
    pub argc: u32,
    pub envc: u32,
    /// Whether the kernel sends its log on channel LOG (`nook run --log`):
    /// only someone reading it asks, so a run nobody watches spends nothing
    /// on it. 1 or 0: a byte, not a bool, as the host reads a boot block
    /// back from a journal's bytes, where a bool's other values are UB.
    pub log: u8,
    /// RAM, in bytes.
    pub ram: u64,
}

/// The boot block: `head`, then each of `strings` (the command, its
/// environment, its working directory) NUL-ended, which no argument or
/// variable can hold.
pub fn boot_block(head: Boot, strings: impl IntoIterator<Item = impl AsRef<[u8]>>) -> Vec<u8> {
    let mut block = alloc::vec![0; size_of::<Boot>()];
    write_head(&mut block, head);
    strings.into_iter().for_each(|s| block.extend(s.as_ref().iter().chain(&[0])));
    block
}

/// A boot block's head, and its strings without their NULs (past the
/// last, the rest of `block`'s bytes as more).
pub fn read_boot(block: &[u8]) -> (Boot, impl Iterator<Item = &[u8]>) {
    (read_head(block), block[size_of::<Boot>()..].split(|&b| b == 0))
}

/// The kernel's code and data segment selectors, Linux's: the VMM starts
/// the vCPU in them, and the kernel's GDT has them.
pub const KERNEL_CS: u64 = 0x10;
pub const KERNEL_DS: u64 = 0x18;
/// rflags' bit 1, always set: the VMM starts the vCPU with it, the kernel
/// a program.
pub const RFLAGS_RESERVED: u64 = 1 << 1;

/// The extended state the kernel enables (XCR0: x87, SSE, and AVX), all
/// the guest's CPU has (the VMM's CPUID), and the size of its xsave area:
/// the legacy area and header, 576 bytes, and AVX's 256.
pub const XCR0: u64 = 0b111;
pub const XSAVE_SIZE: usize = 832;

/// The MSRs that syscall uses, which the kernel sets.
pub const MSR_STAR: u32 = 0xc000_0081;
pub const MSR_LSTAR: u32 = 0xc000_0082;
pub const MSR_SFMASK: u32 = 0xc000_0084;
/// The MSRs the kernel sets that a copy of the vCPU must keep (EFER and
/// the FS base are in KVM's special registers).
pub const KERNEL_MSRS: [u32; 3] = [MSR_STAR, MSR_LSTAR, MSR_SFMASK];

/// The kernel's release and version as programs see them (uname, and
/// /proc/version, our layer's file: the host's `import::ETC`, checked
/// against these): a Linux new enough for what they check.
pub const UTS_RELEASE: &str = "6.8.0";
pub const UTS_VERSION: &str = "#1 SMP";

#[cfg(test)]
mod tests {
    use super::*;

    /// A boot block reads back as written: its head, and each string, an
    /// empty one too, then the empty rest.
    #[test]
    fn boot_block_round_trips() {
        let head = Boot { meta: 1, boot_time_ns: 2, seed: 3, argc: 2, envc: 1, log: 1, ram: 4 };
        let block = boot_block(head, ["sh", "", "A=b", "/"]);
        let (boot, strings) = read_boot(&block);
        let fields =
            (boot.meta, boot.boot_time_ns, boot.seed, boot.argc, boot.envc, boot.log, boot.ram);
        assert_eq!(fields, (1, 2, 3, 2, 1, 1, 4));
        let strings: Vec<&[u8]> = strings.collect();
        assert_eq!(strings, [&b"sh"[..], b"", b"A=b", b"/", b""]);
    }
}
