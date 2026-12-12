//! What the host holds of a VM's memory (smaps), and what it gets back:
//! these measure the host, whose memory pressure and huge pages a loaded
//! machine changes, so test.sh runs them alone, a case at a time, after
//! the other tests.

use kernook::journal::{self, Header, Record, Replay};
use kernook::respond::AfterBranch;
use kernook::{Exit, Live, Ran, Run, Source, Vm};
use kernook_abi::Stream;
use kernook_tests::{Captured, boot, image, kb, reference, smaps, test_run};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

/// A shell waiting for its first command holds little: less than one 2 MiB
/// host page, which where the kernel and its heap start, or at the top of
/// RAM where its pages start, would hold alone. (Usually about 470 KiB;
/// over 1 MiB, now and then, under a full test run.) However many files
/// its image has: here busybox's and 300,000 empty ones, whose inodes'
/// table (2.4 MB, `fs::Fs.inodes`) the host backs only where it holds one.
#[test]
fn an_idle_shell_is_small() {
    use kernook_tests::{Content, layer_of, with_meta};
    let names: Vec<String> = (0..300_000).map(|i| format!("many/{i}")).collect();
    let files: Vec<_> = names.iter().map(|n| (&n[..], Content::File(b"", 0o644))).collect();
    let (_, mut layers) =
        kernook::store::image(&kernook::store::data_dir(), &reference("busybox")).unwrap();
    layers.pop(); // its metadata, for one with the files too
    layers.push(layer_of("many", &files));
    let mut vm = boot(&with_meta("many", layers), &["sh"], &["PATH=/bin"], "/");
    assert_eq!(kernook::run(&mut vm, &mut Captured::lines(&[])).unwrap(), Ran::Stopped);
    let held = resident(&vm) >> 10;
    // Flaky under heavy load (a known gap): when it fails, say where.
    assert!(held < 2 << 10, "the host holds {held} KiB:\n{}", smaps(&vm));
}

/// A test's stdin that, before its pause (or its end), waits idle once, as
/// a live environment's does between commands: that read finds nothing
/// yet, and stdin is a pipe a byte comes on `IDLE` after, so the POLL for
/// it meets the host's give-back policy (`Live::give_back`, `POLICY` here)
/// on the way.
/// (`Captured`'s stdin alone is always there: it never waits.)
struct Idle {
    lines: Captured,
    pipe: [OwnedFd; 2],
    idled: bool,
}

/// How long `Idle`'s stdin waits for its byte, and the policy the tests
/// give back under: the POLL starts at once, the margin is for load.
const IDLE: Duration = Duration::from_secs(3);
const POLICY: Duration = Duration::from_secs(1);

impl Idle {
    fn lines(lines: &[&str], give_back: Duration) -> Live<Idle> {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
        let pipe = fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        let mut host = Live::new(Idle { lines: Captured::lines(lines).source, pipe, idled: false });
        host.give_back = give_back;
        host
    }
}

impl Source for Idle {
    fn output(&mut self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        self.lines.output(stream, bytes)
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let pausing = self.lines.input.front().is_none_or(Option::is_none);
        if pausing && !std::mem::replace(&mut self.idled, true) {
            let mut writer = File::from(self.pipe[1].try_clone()?);
            std::thread::spawn(move || {
                std::thread::sleep(IDLE);
                let _ = writer.write_all(b"x");
            });
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.lines.stdin(buf)
    }
    /// Until it idles, always there, as `Captured`'s (a VM paused by
    /// another host goes on to wait for its stdin at once).
    fn stdin_fd(&self) -> i32 {
        if self.idled { self.pipe[0].as_raw_fd() } else { -1 }
    }
    /// No real time, as `Captured`'s.
    fn now(&mut self) -> io::Result<u64> {
        Ok(0)
    }
}

/// Files' new pages are RAM's, as a program's are: with 256 MiB of RAM a
/// 150 MiB file fits, mostly in 2 MiB host pages, and a program of 200 MiB
/// fits once it is deleted. Once the program has exited and the shell has
/// waited idle a while, their pages go back to the host, but those in
/// 2 MiB pages still partly in use (`frame::give_back`).
#[test]
fn files_are_in_ram() {
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 256 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = kernook::boot(busybox, &run, true).unwrap();
    let file = "dd if=/dev/zero of=/f bs=1M count=150 2>/dev/null && echo file
";
    let program = "dd if=/dev/zero of=/dev/null bs=200M count=1 2>/dev/null; echo $?\n";
    let mut host = Captured::lines(&[file, "echo $?\n"]);
    while !host.source.input.is_empty() {
        assert_eq!(kernook::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.output), "file\n0\n");
    assert!(resident(&vm) >> 20 > 150, "the file isn't in memory");
    let mut host = Idle::lines(&["rm /f\n", program], POLICY);
    while !host.source.lines.input.is_empty() {
        assert_eq!(kernook::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.lines.output), "0\n");
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB");
}

/// A program of 150 MiB ends, the shell waits idle past the host's policy
/// (1 s here), and its memory goes back to the host: what the host holds
/// and can't take back (`resident`) is under 64 MiB. That what goes back
/// is whole 2 MiB pages is the VMM's to say
/// (`release_only_whole_2_mib_pages`); whether the host keeps them huge
/// after is the host's (its memory pressure, khugepaged), which made a
/// check of AnonHugePages here fail under load.
#[test]
fn an_ended_programs_memory_goes_back() {
    let vm = give_back_in(256 << 20, POLICY);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// When to give back is the host's call: one whose policy is never
/// keeps the ended program's 150 MiB, idle as long.
#[test]
fn a_host_that_never_asks_keeps_the_memory() {
    let vm = give_back_in(256 << 20, Duration::MAX);
    let held = resident(&vm) >> 20;
    assert!(held > 150, "the host holds {held} MiB");
}

/// A VM of 256 GiB with little of it in use gives back as a small one does:
/// give-back counts each 2 MiB page's free frames in the free list's room,
/// which the lists' own frames ensure whatever the size
/// (`frame::ROOM_SUFFICES`).
#[test]
fn a_large_vm_gives_back() {
    let vm = give_back_in(256 << 30, POLICY);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// Each give-back counts from the last, the frames reused since too
/// (`frame::freed`): a second program of 150 MiB takes again the frames
/// the first's gave back, and its memory goes back too, though the free
/// count ends where the last give-back left it.
#[test]
fn a_second_programs_memory_goes_back_too() {
    let mut vm = give_back_in(256 << 20, POLICY);
    run_and_idle(&mut vm, POLICY);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// A give-back is a response the journal records (a POLL answered before
/// its timeout), so a recorded one replays at the same point: the same output, every
/// response taken, and the memory given back in the replay too.
#[test]
fn a_recorded_give_back_replays() {
    let busybox = image(&reference("busybox"));
    let run = test_run(&["sh"], &["PATH=/bin"], "/");
    let header = Header { image: String::new(), run: run.clone() };
    let program = "dd if=/dev/zero of=/dev/null bs=150M count=1 2>/dev/null; echo $?\n";
    let mut live = Idle::lines(&[program], POLICY);
    live.source.lines.input.pop_back(); // the end, not a pause: sh exits
    let mut journal = Vec::new();
    let mut record = Record::new(live, &mut journal, &header).unwrap();
    let mut vm = kernook::boot(busybox, &run, true).unwrap();
    assert_eq!(kernook::run(&mut vm, &mut record).unwrap(), Ran::Exited(Exit::Code(0)));
    let first = record.finish().unwrap().source.lines.output;
    assert_eq!(String::from_utf8_lossy(&first), "0\n");
    let (header, _) = journal::parse(&journal).unwrap();
    let mut replay = Replay::new(Captured::default(), &journal).unwrap();
    let mut vm = kernook::boot(busybox, &header.run, true).unwrap();
    assert_eq!(kernook::run(&mut vm, &mut replay).unwrap(), Ran::Exited(Exit::Code(0)));
    assert_eq!(replay.finish().unwrap().output, first);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the replay's host holds {held} MiB");
}

/// What each POLL tells the host it could get back (`frame::freed`): the
/// frames freed since the last give-back, less those taken again. A
/// program of 150 MiB, then one of 100 MiB taking its frames again, leave
/// about 150 MiB freed (the first's buffer, a few frames more), not 250
/// (a take not counted), 100 (one counted twice), or none, under a host
/// that never asks (so no give-back starts the count again). The host's
/// view alone: it measures no memory.
#[test]
fn the_freed_count_takes_off_frames_taken_again() {
    use kernook::{Host, Then};
    use kernook_abi::{Hypercall, Response};
    /// The most frames any POLL said were freed.
    struct MostFreed(Live<Idle>, u32);
    impl Host for MostFreed {
        fn output(&mut self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
            self.0.output(stream, bytes)
        }
        fn respond(
            &mut self,
            call: Hypercall,
            data: &mut [u8],
        ) -> io::Result<(Response, usize, Then)> {
            if let Hypercall::Poll { free_frames, .. } = call {
                self.1 = self.1.max(free_frames);
            }
            self.0.respond(call, data)
        }
        fn drop_released(&self) -> bool {
            self.0.drop_released()
        }
    }
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 256 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = kernook::boot(busybox, &run, true).unwrap();
    let dd = |mib| format!("dd if=/dev/zero of=/dev/null bs={mib}M count=1 2>/dev/null");
    let programs = format!("{}; {}; echo $?\n", dd(150), dd(100));
    let mut host = MostFreed(Idle::lines(&[&programs, "echo $?\n"], Duration::MAX), 0);
    while !host.0.source.lines.input.is_empty() {
        assert_eq!(kernook::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(String::from_utf8_lossy(&host.0.source.lines.output), "0\n0\n");
    let freed = (host.1 as u64 * 4096) >> 20;
    assert!((140..200).contains(&freed), "{freed} MiB freed");
}

/// A shell on busybox with `ram` runs a program of 150 MiB, then waits
/// idle (`Idle`) under the host's policy `give_back`: the VM after.
fn give_back_in(ram: u64, give_back: Duration) -> Vm {
    let busybox = image(&reference("busybox"));
    let run = Run { ram, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = kernook::boot(busybox, &run, true).unwrap();
    run_and_idle(&mut vm, give_back);
    vm
}

/// The shell in `vm` runs a program of 150 MiB, then waits idle (`Idle`)
/// under the host's policy `give_back`.
fn run_and_idle(vm: &mut Vm, give_back: Duration) {
    let program = "dd if=/dev/zero of=/dev/null bs=150M count=1 2>/dev/null; echo $?\n";
    let mut host = Idle::lines(&[program, "echo $?\n"], give_back);
    while !host.source.lines.input.is_empty() {
        assert_eq!(kernook::run(vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.lines.output), "0\n0\n");
}

/// Each of the image's files starts on a 2 MiB boundary of guest memory,
/// mapped with MADV_HUGEPAGE, so the host maps the page cache's 2 MiB
/// pieces of a layer past the first whole, and KVM then maps them so too:
/// a copy of 1.7 GB from the image faulted 74% less, in 36% less time.
/// The layer is read from disk afresh (its cache dropped) as the guest
/// reads its file.
#[test]
fn a_second_layer_is_mapped_in_2_mib_pages() {
    use kernook_tests::{BUILD, Content, layer_of, root, with_meta};
    let (_, mut layers) =
        kernook::store::image(&kernook::store::data_dir(), &reference("busybox")).unwrap();
    layers.pop(); // its metadata, for one with the file too
    let big = vec![b'x'; 8 << 20];
    layers.push(layer_of("aligned", &[("big", Content::File(&big, 0o644))]));
    let image = with_meta("aligned", layers);
    let path = root().join("target/images").join(BUILD).join("aligned.layer");
    let file = File::open(path).unwrap();
    file.sync_all().unwrap();
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    let mut vm = boot(&image, &["sh"], &["PATH=/bin"], "/");
    let mut host = Captured::lines(&["cat /big >/dev/null\n"]);
    assert_eq!(kernook::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    let huge = kb(&smaps(&vm), "FilePmdMapped") >> 10;
    assert!(huge >= 4, "the host maps {huge} MiB of the image in 2 MiB pages");
}

/// How much of `vm`'s guest RAM and disk the host holds now and can't take
/// back, in bytes: its own pages (anonymous: not the image's pages in the
/// page cache, shared, but its copies of those it wrote), less what was
/// freed lazily. Each is several mappings (huge pages or not, the image or
/// not): all of them count.
fn resident(vm: &Vm) -> usize {
    let smaps = smaps(vm);
    (kb(&smaps, "Anonymous") - kb(&smaps, "LazyFree")) << 10
}

/// A program grows beside a file it writes, a page of each in turn (an
/// install or a build writing its output as it goes), and ends, leaving
/// the file: its memory goes back to the host whole, since files' pages
/// are taken from the other end of RAM (earlier: from the same end, each
/// 2 MiB page of the program's kept a page of the file, and none went
/// back).
#[test]
fn a_file_written_beside_a_program_keeps_none_of_its_memory() {
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 512 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = kernook::boot(busybox, &run, true).unwrap();
    let program = "awk 'BEGIN { for (i = 0; i < 20000; i++) \
        { kept[i] = sprintf(\"%4000s\", i); printf \"%4096s\", i > \"/f\" } }'; echo $?\n";
    let mut host = Idle::lines(&[program, "echo $?\n"], POLICY);
    while !host.source.lines.input.is_empty() {
        assert_eq!(kernook::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.lines.output), "0\n0\n");
    // The file's 78 MiB, and what the program and the shell left.
    let held = resident(&vm) >> 20;
    assert!(held < 78 + 32, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// A branch's copy drops the free memory it shares with its original
/// rather than copy it as it writes: a step frees 64 MiB, the VM
/// forks as `env::serve` forks it (marked `AfterBranch::Cut`), and once
/// the copy has run `true` the host holds at least 48 MiB less of it than
/// of the original before the fork. (Lazily given back, the shared pages
/// stay: MADV_FREE skips a page another process maps.) It forks with no
/// other test running: test.sh runs resident's cases one at a time.
#[test]
fn a_branchs_copy_drops_its_free_memory() {
    let busybox = image(&reference("busybox"));
    let mut vm = kernook::boot(busybox, &test_run(&["sh"], &["PATH=/bin"], "/"), true).unwrap();
    let program = "dd if=/dev/zero of=/dev/null bs=64M count=1 2>/dev/null; echo $?\n";
    let mut host = Captured::lines(&[program]);
    assert_eq!(kernook::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    assert_eq!(String::from_utf8_lossy(&host.source.output), "0\n");
    let before = resident(&vm) >> 20;
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let cpu = vm.save().unwrap();
    if unsafe { libc::fork() } == 0 {
        // The copy's host as a live environment's, journaled; no panic
        // here (not back into the harness): a copy that fails says none.
        let mut live = Captured::lines(&["true\n"]);
        live.after_branch = AfterBranch::Cut;
        let header = Header { image: String::new(), run: test_run(&["sh"], &[], "/") };
        let held = vm.freeze(cpu).resume().ok().and_then(|mut copy| {
            let mut host = Record::new(live, Vec::new(), &header).ok()?;
            let stopped = kernook::run(&mut copy, &mut host).ok()? == Ran::Stopped;
            stopped.then(|| resident(&copy) >> 20)
        });
        let held = held.unwrap_or(usize::MAX);
        unsafe { libc::write(fds[1], (&raw const held).cast(), size_of::<usize>()) };
        unsafe { libc::_exit(0) };
    }
    unsafe { libc::close(fds[1]) }; // a copy gone unwritten reads as the end
    let mut held = usize::MAX;
    let read = unsafe { libc::read(fds[0], (&raw mut held).cast(), size_of::<usize>()) };
    assert_eq!(read, size_of::<usize>() as isize, "the copy said nothing");
    assert_ne!(held, usize::MAX, "the copy failed");
    assert!(held + 48 <= before, "the copy holds {held} MiB, the original {before} MiB");
}
