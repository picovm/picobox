//! What the host holds of a VM's memory (smaps), and what it gets back:
//! these measure the host, whose memory pressure and huge pages a loaded
//! machine changes, so test.sh runs them alone, a case at a time, after
//! the other tests.

use picobox_abi::{Channel, Hypercall, Response};
use picobox_host::journal::{self, Header, Record, Replay};
use picobox_host::respond::AfterBranch;
use picobox_host::{Exit, Host, Live, Ran, Run, Then, Vm};
use picobox_tests::{Captured, boot, image, kb, reference, smaps, test_run};
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

/// A shell waiting for its first command holds little: less than one 2 MiB
/// host page, which where the kernel and its heap start, or at the top of
/// RAM where its pages start, would hold alone. (Usually about 470 KiB;
/// over 1 MiB, now and then, under a full test run.) However many files
/// its image has: here busybox's and 300,000 empty ones, whose inodes'
/// table (2.4 MB, `fs::Fs.inodes`) the host backs only where it holds one.
#[test]
fn an_idle_shell_is_small() {
    use picobox_tests::{Content, layer_of, with_meta};
    let names: Vec<String> = (0..300_000).map(|i| format!("many/{i}")).collect();
    let files: Vec<_> = names.iter().map(|n| (&n[..], Content::File(b"", 0o644))).collect();
    let (_, mut layers) =
        picobox_host::store::image(&picobox_host::store::data_dir(), &reference("busybox"))
            .unwrap();
    layers.pop(); // its metadata, for one with the files too
    layers.push(layer_of("many", &files));
    let mut vm = boot(&with_meta("many", layers), &["sh"], &["PATH=/bin"], "/");
    assert_eq!(picobox_host::run(&mut vm, &mut Captured::lines(&[])).unwrap(), Ran::Stopped);
    let held = resident(&vm) >> 10;
    // Flaky under heavy load: when it fails, say where.
    assert!(held < 2 << 10, "the host holds {held} KiB:\n{}", smaps(&vm));
}

/// A test's host that waits idle once, as a live environment does between
/// commands, in no real time: before its pause (or its end), a read of
/// stdin finds nothing yet, and the guest waits for it in a POLL. The
/// guest caps that POLL at `GIVE_BACK_AFTER` only to give back
/// (`net::wait`), and the host answers it at once as timed out with
/// nothing ready (the guest's time is the responses'), counting it in
/// `capped`; or, `early`, as stdin come before it.
/// The kernel's `net::GIVE_BACK_AFTER`: 10 s.
const GIVE_BACK_AFTER: u64 = 10_000_000_000;

struct Idle {
    live: Live<Captured>,
    early: bool,
    idled: bool,
    capped: usize,
}

impl Idle {
    fn lines(lines: &[&str]) -> Idle {
        Idle { live: Captured::lines(lines), early: false, idled: false, capped: 0 }
    }

    fn input(&self) -> &VecDeque<Option<Vec<u8>>> {
        &self.live.source.input
    }

    fn printed(&self) -> String {
        String::from_utf8_lossy(&self.live.source.output).into_owned()
    }
}

impl picobox_host::Preempts for Idle {}

impl Host for Idle {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        self.live.output(channel, bytes)
    }
    fn respond(&mut self, call: Hypercall, data: &mut [u8]) -> io::Result<(Response, usize, Then)> {
        match call {
            Hypercall::Recv { channel, .. } if channel == Channel::CONTROL => {
                let pausing = self.input().front().is_none_or(Option::is_none);
                if pausing && !std::mem::replace(&mut self.idled, true) {
                    return Ok((Response::to(&call, -libc::EAGAIN as i64, 0), 0, Then::Run));
                }
            }
            Hypercall::Poll { channels, timeout } if timeout == GIVE_BACK_AFTER => {
                self.capped += 1;
                if !self.early {
                    let len = channels.len() * size_of::<u32>();
                    data[..len].fill(0);
                    return Ok((Response::to(&call, timeout as i64, 0), len, Then::Run));
                }
            }
            _ => {}
        }
        self.live.respond(call, data)
    }
    fn drop_released(&self) -> bool {
        self.live.drop_released()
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
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    let file = "dd if=/dev/zero of=/f bs=1M count=150 2>/dev/null && echo file\n";
    let program = "dd if=/dev/zero of=/dev/null bs=200M count=1 2>/dev/null; echo $?\n";
    let mut host = Captured::lines(&[file, "echo $?\n"]);
    while !host.source.input.is_empty() {
        assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(String::from_utf8_lossy(&host.source.output), "file\n0\n");
    assert!(resident(&vm) >> 20 > 150, "the file isn't in memory");
    let mut host = Idle::lines(&["rm /f\n", program]);
    while !host.input().is_empty() {
        assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(host.printed(), "0\n");
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB");
}

/// A program of 150 MiB ends, the shell waits idle past the guest's
/// `GIVE_BACK_AFTER`, and its memory goes back to the host: what the host
/// holds and can't take back (`resident`) is under 64 MiB. That what goes
/// back is whole 2 MiB pages is the VMM's to say
/// (`release_only_whole_2_mib_pages`); whether the host keeps them huge
/// after is the host's (its memory pressure, khugepaged), which made a
/// check of AnonHugePages here fail under load.
#[test]
fn an_ended_programs_memory_goes_back() {
    let (vm, capped) = give_back_in(256 << 20, false);
    assert_eq!(capped, 1);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// A guest gives back only once its idle POLL times out: stdin
/// come before then, it keeps the ended program's 150 MiB.
#[test]
fn a_command_before_the_delay_keeps_the_memory() {
    let (vm, capped) = give_back_in(256 << 20, true);
    assert_eq!(capped, 1);
    let held = resident(&vm) >> 20;
    assert!(held > 150, "the host holds {held} MiB");
}

/// A timer sooner than `GIVE_BACK_AFTER` (a sleep left running) keeps the
/// idle POLL to its own deadline: no POLL is capped, and the memory stays.
#[test]
fn a_sooner_timer_waits_as_any() {
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 256 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    assert_eq!(run_and_idle(&mut vm, &format!("{}; sleep 3 & true", dd(150)), false), 0);
    let held = resident(&vm) >> 20;
    assert!(held > 150, "the host holds {held} MiB");
}

/// A VM of 256 GiB with little of it in use gives back as a small one does:
/// give-back counts each 2 MiB page's free frames in the free list's room,
/// which the lists' own frames ensure whatever the size
/// (`frame::ROOM_SUFFICES`).
#[test]
fn a_large_vm_gives_back() {
    let (vm, _) = give_back_in(256 << 30, false);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// Each give-back counts from the last, the frames reused since too
/// (`frame::enough_freed`): a second program of 150 MiB takes again the
/// frames the first's gave back, and its memory goes back too, though the
/// free count ends where the last give-back left it.
#[test]
fn a_second_programs_memory_goes_back_too() {
    let (mut vm, _) = give_back_in(256 << 20, false);
    assert_eq!(run_and_idle(&mut vm, &dd(150), false), 1);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// A give-back follows from a POLL's response the journal records (its
/// timeout passed, nothing ready), so a recorded one replays at the same
/// point: the same output, every response taken, and the memory given back
/// in the replay too.
#[test]
fn a_recorded_give_back_replays() {
    let busybox = image(&reference("busybox"));
    let run = test_run(&["sh"], &["PATH=/bin"], "/");
    let header = Header { image: String::new(), run: run.clone(), counter: None };
    let program = "dd if=/dev/zero of=/dev/null bs=150M count=1 2>/dev/null; echo $?\n";
    let mut live = Idle::lines(&[program]);
    live.live.source.input.pop_back(); // the end, not a pause: sh exits
    let mut journal = Vec::new();
    let mut record = Record::new(live, &mut journal, &header).unwrap();
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    assert_eq!(picobox_host::run(&mut vm, &mut record).unwrap(), Ran::Exited(Exit::Code(0)));
    let idle = record.finish().unwrap();
    assert_eq!((idle.printed().as_str(), idle.capped), ("0\n", 1));
    let (header, _) = journal::parse(&journal).unwrap();
    let mut replay = Replay::new(Captured::default(), &journal).unwrap();
    let mut vm = picobox_host::boot(busybox, &header.run, true).unwrap();
    assert_eq!(picobox_host::run(&mut vm, &mut replay).unwrap(), Ran::Exited(Exit::Code(0)));
    assert_eq!(String::from_utf8_lossy(&replay.finish().unwrap().output), "0\n");
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the replay's host holds {held} MiB");
}

/// What a give-back waits for is `KEEP` frames (32 MiB) freed since the
/// last, less those taken again (`frame::enough_freed`): two programs of
/// 20 MiB, the second taking the first's frames again, leave about 20 MiB
/// freed, and the idle POLL waits as any (40, a take not counted, would
/// give back); one of 40 MiB after leaves about 40, and it gives back.
/// The guest's POLLs alone: it measures no memory.
#[test]
fn the_freed_count_takes_off_frames_taken_again() {
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 256 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    assert_eq!(run_and_idle(&mut vm, &format!("{}; {}", dd(20), dd(20)), false), 0);
    assert_eq!(run_and_idle(&mut vm, &dd(40), false), 1);
}

/// A shell on busybox with `ram` runs a program of 150 MiB, then waits
/// idle (`Idle`, `early` or not): the VM after, and the POLLs capped.
fn give_back_in(ram: u64, early: bool) -> (Vm, usize) {
    let busybox = image(&reference("busybox"));
    let run = Run { ram, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    let capped = run_and_idle(&mut vm, &dd(150), early);
    (vm, capped)
}

/// A program of `mib` MiB, run once.
fn dd(mib: u32) -> String {
    format!("dd if=/dev/zero of=/dev/null bs={mib}M count=1 2>/dev/null")
}

/// The shell in `vm` runs `programs`, then waits idle (`Idle`, `early` or
/// not): the POLLs capped.
fn run_and_idle(vm: &mut Vm, programs: &str, early: bool) -> usize {
    let program = format!("{programs}; echo $?\n");
    let mut host = Idle::lines(&[&program, "echo $?\n"]);
    host.early = early;
    while !host.input().is_empty() {
        assert_eq!(picobox_host::run(vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(host.printed(), "0\n0\n");
    host.capped
}

/// Each of the image's files starts on a 2 MiB boundary of guest memory,
/// mapped with MADV_HUGEPAGE, so the host maps the page cache's 2 MiB
/// pieces of a layer past the first whole, and KVM then maps them so too:
/// a copy of 1.7 GB from the image faulted 74% less, in 36% less time.
/// The layer is read from disk afresh (its cache dropped) as the guest
/// reads its file.
#[test]
fn a_second_layer_is_mapped_in_2_mib_pages() {
    use picobox_tests::{BUILD, Content, layer_of, root, with_meta};
    let (_, mut layers) =
        picobox_host::store::image(&picobox_host::store::data_dir(), &reference("busybox"))
            .unwrap();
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
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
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
/// are taken from the other end of RAM (taken from the same end, each
/// 2 MiB page of the program's kept a page of the file, and none went
/// back).
#[test]
fn a_file_written_beside_a_program_keeps_none_of_its_memory() {
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 512 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    let program = "awk 'BEGIN { for (i = 0; i < 20000; i++) \
        { kept[i] = sprintf(\"%4000s\", i); printf \"%4096s\", i > \"/f\" } }'; echo $?\n";
    let mut host = Idle::lines(&[program, "echo $?\n"]);
    while !host.input().is_empty() {
        assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(host.printed(), "0\n0\n");
    // The file's 78 MiB, and what the program and the shell left.
    let held = resident(&vm) >> 20;
    assert!(held < 78 + 32, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// A branch's copy drops the free memory it shares with its original
/// rather than copy it as it writes: a step frees 24 MiB, under
/// what the guest's own give-back waits for (`frame::KEEP`), the VM forks
/// as `env::serve` forks it (marked `AfterBranch::Cut`), and once the copy
/// has run `true` the host holds at least 16 MiB less of it than of the
/// original before the fork: the host's early answer alone gives back. (Lazily given back, the shared pages
/// stay: MADV_FREE skips a page another process maps.) It forks with no
/// other test running: test.sh runs resident's cases one at a time.
#[test]
fn a_branchs_copy_drops_its_free_memory() {
    let busybox = image(&reference("busybox"));
    let mut vm =
        picobox_host::boot(busybox, &test_run(&["sh"], &["PATH=/bin"], "/"), true).unwrap();
    let program = "dd if=/dev/zero of=/dev/null bs=24M count=1 2>/dev/null; echo $?\n";
    let mut host = Captured::lines(&[program]);
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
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
        let header =
            Header { image: String::new(), run: test_run(&["sh"], &[], "/"), counter: None };
        let held = vm.freeze(cpu).resume().ok().and_then(|mut copy| {
            let mut host = Record::new(live, Vec::new(), &header).ok()?;
            let stopped = picobox_host::run(&mut copy, &mut host).ok()? == Ran::Stopped;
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
    assert!(held + 16 <= before, "the copy holds {held} MiB, the original {before} MiB");
}
