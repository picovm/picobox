//! What the host holds of a VM's memory (smaps), and what it gets back:
//! these measure the host, whose memory pressure and 2 MiB pages a loaded
//! machine changes, so test.sh runs them alone, a case at a time, after
//! the other tests. A case at a time also keeps one VM in the process
//! while smaps is read: smaps counts a mapping whole, and in a process
//! with several VMs, RAM's top and the head of the VM placed just above
//! may merge into one (docs/memory.md). `--test-threads=1` (test.sh)
//! keeps it true; a case that makes a second VM reads smaps before.

use picobox_abi::{Channel, Hypercall, Response};
use picobox_host::journal::{self, Header};
use picobox_host::record::Recorder;
use picobox_host::replay::Replay;
use picobox_host::{Exit, HostIo, Input, Live, Ran, Responder, Run, Then, Vm};
use picobox_tests::{Captured, boot, image, kb, reference, smaps, test_run};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::time::Duration;

/// A shell waiting for its first command holds little: less than one 2 MiB
/// host page, which in the kernel's part, or at the top of RAM where its
/// pages start, would hold alone. (Usually about 470 KiB;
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

/// A shell that has written a few files, as a python start writes 24 KB
/// of .pyc files, still holds less than one 2 MiB host page: files' frames
/// start at RAM's bottom, whose first 2 MiB are 4 KiB host pages.
#[test]
fn a_few_files_written_are_small() {
    let mut vm = boot(image(&reference("busybox")), &["sh"], &["PATH=/bin"], "/");
    let write = "for i in 1 2 3 4 5 6; do head -c 4096 /dev/urandom > /tmp/$i; done\n";
    assert_eq!(picobox_host::run(&mut vm, &mut Captured::lines(&[write])).unwrap(), Ran::Stopped);
    let held = resident(&vm) >> 10;
    assert!(held < 2 << 10, "the host holds {held} KiB:\n{}", smaps(&vm));
}

/// A test's host that waits idle once, as a live environment does between
/// commands, in no real time: before its pause (or its end), a read of
/// stdin finds nothing yet, and the guest waits for it in a POLL with no
/// timeout, which gives back as a live host's wait does once it passes
/// its delay (`a_wait_gives_back_after_its_delay` waits it in real time),
/// counted in `gave_back`.
struct Idle {
    live: Live<Captured>,
    idled: bool,
    gave_back: usize,
}

impl Idle {
    fn lines(lines: &[&str]) -> Idle {
        Idle { live: Captured::lines(lines), idled: false, gave_back: 0 }
    }

    fn input(&self) -> &VecDeque<Option<Vec<u8>>> {
        &self.live.source.input
    }

    fn printed(&self) -> String {
        String::from_utf8_lossy(&self.live.source.output).into_owned()
    }
}

impl Responder for Idle {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        self.live.output(channel, bytes)
    }
    fn respond(
        &mut self,
        call: Hypercall,
        data: &mut [u8],
        give_back: &mut dyn FnMut(),
    ) -> io::Result<(Response, usize, Then)> {
        match call {
            Hypercall::Recv { channel, .. } if channel == Channel::CONTROL => {
                let pausing = self.input().front().is_none_or(Option::is_none);
                if pausing && !std::mem::replace(&mut self.idled, true) {
                    return Ok((Response::to(&call, -libc::EAGAIN as i64, 0), 0, Then::Run));
                }
            }
            Hypercall::Poll { timeout: picobox_abi::FOREVER, .. } => {
                give_back();
                self.gave_back += 1;
            }
            _ => {}
        }
        self.live.respond(call, data, give_back)
    }
}

/// Files' new pages are RAM's, as a program's are: with 256 MiB of RAM a
/// 150 MiB file fits, mostly in 2 MiB host pages, and a program of 200 MiB
/// fits once it is deleted. Once the program has exited and the shell has
/// waited idle a while, their pages go back to the host, but those in
/// 2 MiB pages still partly in use (abi's `HUGE_PAGES`).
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

/// A program of 150 MiB ends, the shell waits idle, and its memory goes
/// back to the host: what the host holds and can't take back
/// (`resident`) is under 64 MiB. That what goes back is whole 2 MiB pages
/// is the VMM's to say (`give_back_takes_only_pages_counted_all_free`);
/// whether the host keeps them huge after is the host's (its memory
/// pressure, khugepaged), which made a check of AnonHugePages here fail
/// under load.
#[test]
fn an_ended_programs_memory_goes_back() {
    let (vm, gave_back) = give_back_in(256 << 20);
    assert_eq!(gave_back, 1);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// A live host's wait, in real time, gives back once the guest has waited
/// idle 1 s (picobox-vmm's `GIVE_BACK_AFTER_MS`), and goes on waiting:
/// the next command, 3 s on, runs as it would have; one that comes 0.3 s
/// on finds the ended program's 150 MiB still there.
#[test]
fn a_wait_gives_back_after_its_delay() {
    let given = held_after_waiting(3_000);
    assert!(given < 64, "the host holds {given} MiB after 3 s");
    let kept = held_after_waiting(300);
    assert!(kept > 150, "the host holds {kept} MiB after 0.3 s");
}

/// A VM of the most RAM, 63 GiB, with little of it in use gives back as
/// a small one does: its 2 MiB pages' records, 8 bytes a page, take 252 KiB.
#[test]
fn a_large_vm_gives_back() {
    let (vm, _) = give_back_in(picobox_abi::RAM_MAX);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// A second program of 150 MiB takes again the frames the first's gave
/// back, and its memory goes back too: the counts say what is free now,
/// whatever went back before. (Twice: the VM resumes in the POLL its
/// first run paused before, and idles once more.)
#[test]
fn a_second_programs_memory_goes_back_too() {
    let (mut vm, _) = give_back_in(256 << 20);
    assert_eq!(run_and_idle(&mut vm, &dd(150)), 2);
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the host holds {held} MiB:\n{}", smaps(&vm));
}

/// A give-back is the host's alone, never the guest's to see: a run that
/// gave back through its journal's host (which passes it on) replays from
/// the journal with the same output, every response taken.
#[test]
fn a_give_back_is_not_in_the_journal() {
    let busybox = image(&reference("busybox"));
    let run = test_run(&["sh"], &["PATH=/bin"], "/");
    let header = Header { image: String::new(), run: run.clone() };
    let program = "dd if=/dev/zero of=/dev/null bs=150M count=1 2>/dev/null; echo $?\n";
    let mut live = Idle::lines(&[program]);
    live.live.source.input.pop_back(); // the end, not a pause: sh exits
    let mut journal = Vec::new();
    let mut record = Recorder::new(live, &mut journal, &header, None).unwrap();
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    assert_eq!(picobox_host::run(&mut vm, &mut record).unwrap(), Ran::Exited(Exit::Code(0)));
    let idle = record.finish().unwrap();
    assert_eq!((idle.printed().as_str(), idle.gave_back), ("0\n", 1));
    let held = resident(&vm) >> 20;
    assert!(held < 64, "the recording's host holds {held} MiB");
    let (header, _) = journal::parse(&journal).unwrap();
    let mut replay = Replay::new(Captured::default(), &journal).unwrap();
    let mut vm = picobox_host::boot(busybox, &header.run, true).unwrap();
    assert_eq!(picobox_host::run(&mut vm, &mut replay).unwrap(), Ran::Exited(Exit::Code(0)));
    assert_eq!(String::from_utf8_lossy(&replay.finish().unwrap().output), "0\n");
}

/// A shell on busybox with `ram` runs a program of 150 MiB, then waits
/// idle (`Idle`): the VM after, and the give-backs.
fn give_back_in(ram: u64) -> (Vm, usize) {
    let busybox = image(&reference("busybox"));
    let run = Run { ram, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    let gave_back = run_and_idle(&mut vm, &dd(150));
    (vm, gave_back)
}

/// A program of `mib` MiB, run once.
fn dd(mib: u32) -> String {
    format!("dd if=/dev/zero of=/dev/null bs={mib}M count=1 2>/dev/null")
}

/// The shell in `vm` runs `programs`, then waits idle (`Idle`): the
/// give-backs.
fn run_and_idle(vm: &mut Vm, programs: &str) -> usize {
    let program = format!("{programs}; echo $?\n");
    let mut host = Idle::lines(&[&program, "echo $?\n"]);
    while !host.input().is_empty() {
        assert_eq!(picobox_host::run(vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(host.printed(), "0\n0\n");
    host.gave_back
}

/// A 2 MiB page the top end reached only in part (below its lowest frame
/// allocated, frames untouched) goes back once the frames allocated from
/// it are freed: the kernel counts each page's frames allocated, so its
/// count comes back to 0, where a count of its freed frames never reached
/// all of them and it was kept for good.
#[test]
fn a_page_the_top_reached_in_part_goes_back() {
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 256 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    let mut host = Captured::lines(&[&format!("{}; echo $?\n", dd(151))]);
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    assert_eq!(String::from_utf8_lossy(&host.source.output), "0\n");
    // The lowest page the program's frames reached, above the bottom's
    // few (files'): 151 MiB down from RAM's top of 256.
    let reached = *ram_pages_held(&vm).iter().find(|&&page| page > 8).unwrap();
    assert!(reached < 64, "the program reached down to page {reached}");
    // A branch's give-back (`save_cpu`): at once, so a page given back is no
    // longer held (an idle one's MADV_FREE leaves it mapped until the
    // host reclaims it).
    vm.save_cpu().unwrap();
    let held = ram_pages_held(&vm);
    assert!(!held.contains(&reached), "page {reached} kept: {held:?}");
}

/// The 2 MiB pages of `vm`'s RAM the host holds any of, by index from
/// RAM's start (this process's pagemap: present, its PFN unread).
fn ram_pages_held(vm: &Vm) -> Vec<usize> {
    use std::io::{Seek, SeekFrom};
    let huge = picobox_abi::HUGE_PAGE_SIZE as usize;
    let pages = (vm.memory.guest_bytes().len() - picobox_abi::RAM_START as usize) / huge;
    let ram = vm.memory.guest_bytes()[picobox_abi::RAM_START as usize..].as_ptr() as u64;
    let mut pagemap = File::open("/proc/self/pagemap").unwrap();
    let mut held = |page: usize| {
        let entries = huge / 4096;
        pagemap.seek(SeekFrom::Start((ram / 4096 + (page * entries) as u64) * 8)).unwrap();
        let mut bytes = vec![0; entries * 8];
        pagemap.read_exact(&mut bytes).unwrap();
        let (words, _) = bytes.as_chunks::<8>();
        words.iter().any(|word| u64::from_le_bytes(*word) >> 63 == 1)
    };
    (0..pages).filter(|&page| held(page)).collect()
}

/// A live host's stdin from a pipe, as a live environment's is: the
/// guest's POLL for it waits in real time (`Net::poll`).
struct Piped {
    stdin: File,
    output: Vec<u8>,
}

impl HostIo for Piped {
    fn output(&mut self, channel: Channel, bytes: &[u8]) -> io::Result<()> {
        if channel == Channel::STDOUT {
            self.output.extend(bytes);
        }
        Ok(())
    }
    fn stdin(&mut self, buf: &mut [u8]) -> io::Result<Input> {
        match self.stdin.read(buf) {
            Ok(n) => Ok(Input::Read(n)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Input::NoneYet),
            Err(e) => Err(e),
        }
    }
    fn stdin_fd(&self) -> Option<RawFd> {
        Some(self.stdin.as_raw_fd())
    }
}

/// A shell runs a program of 150 MiB, and `ms` milliseconds later its next command
/// and its stdin's end come: what the host holds then, in MiB.
fn held_after_waiting(ms: u64) -> usize {
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 256 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK) }, 0);
    let [stdin, mut commands] = fds.map(|fd| unsafe { File::from_raw_fd(fd) });
    commands.write_all(format!("{}; echo $?\n", dd(150)).as_bytes()).unwrap();
    let later = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(ms));
        commands.write_all(b"echo $?\n").unwrap();
    });
    let mut host = Live::new(Piped { stdin, output: Vec::new() });
    // The end comes as `commands` goes, with the thread.
    let ran = picobox_host::run(&mut vm, &mut host).unwrap();
    later.join().unwrap();
    assert_eq!(ran, Ran::Exited(Exit::Code(0)));
    assert_eq!(String::from_utf8_lossy(&host.source.output), "0\n0\n");
    resident(&vm) >> 20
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
/// freed lazily. Each is several mappings (2 MiB pages or not, the image or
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

/// 20,000 small files written and removed (an install undone) leave the
/// host none of their pages: the kernel heap, their inodes among them,
/// is outside RAM, in the kernel's first GiB. Its frames allocated among
/// files' pages, a few kept each 2 MiB page the files had: 84 MiB held.
#[test]
fn files_removed_keep_none_of_their_memory() {
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 512 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    let write = "mkdir /d && awk 'BEGIN { for (i = 0; i < 20000; i++) \
        { f = \"/d/\" i; printf \"%4000s\", i > f; close(f) } }'; echo $?\n";
    let mut host = Idle::lines(&["echo $?\n", write, "rm -r /d; echo $?\n", "echo $?\n"]);
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    let before = resident(&vm) >> 20;
    while !host.input().is_empty() {
        assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    }
    assert_eq!(host.printed(), "0\n0\n0\n0\n");
    // The heap's peak (it keeps it: the inodes', the listing's), in the
    // kernel's first GiB: its first 256 KiB, then 2 MiB host pages.
    let held = (resident(&vm) >> 20) - before;
    assert!(held < 16, "the host holds {held} MiB more:\n{}", smaps(&vm));
}

/// The VM's shell, in a branch's copy as `env::serve` forks it (saved, which drops its free
/// memory first: `Vm::save_cpu`), runs `command`, journaled as a
/// live environment's: the original, and what `held` says of the copy
/// after, or None if it failed. No panic in the copy (not back into the
/// harness): a copy that fails says none. It forks with no other test
/// running: test.sh runs resident's cases one at a time.
fn in_a_copy(mut vm: Vm, command: &str, held: fn(&Vm, &str) -> usize) -> (Vm, Option<usize>) {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let cpu = vm.save_cpu().unwrap();
    if unsafe { libc::fork() } == 0 {
        let live = Captured::lines(&[command]);
        let header = Header { image: String::new(), run: test_run(&["sh"], &[], "/") };
        let said = vm.into_state(cpu).resume().ok().and_then(|mut copy| {
            let mut host = Recorder::new(live, Vec::new(), &header, None).ok()?;
            let stopped = picobox_host::run(&mut copy, &mut host).ok()? == Ran::Stopped;
            let live = host.finish().ok()?;
            let output = String::from_utf8_lossy(&live.source.output).into_owned();
            stopped.then(|| held(&copy, &output))
        });
        let said = said.unwrap_or(usize::MAX);
        unsafe { libc::write(fds[1], (&raw const said).cast(), size_of::<usize>()) };
        unsafe { libc::_exit(0) };
    }
    unsafe { libc::close(fds[1]) }; // a copy gone unwritten reads as the end
    let mut said = usize::MAX;
    let read = unsafe { libc::read(fds[0], (&raw mut said).cast(), size_of::<usize>()) };
    assert_eq!(read, size_of::<usize>() as isize, "the copy said nothing");
    (vm, (said != usize::MAX).then_some(said))
}

/// A branch's copy holds none of the free memory it shares with its
/// original, for its writes to copy: a step frees 24 MiB, the VM drops
/// its free pages and forks, and once the copy has run `true` the host
/// holds at least 16 MiB less of it than of the original before. (Lazily
/// given back, the shared pages would stay: MADV_FREE skips a page
/// another process maps.)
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
    let (_, held) = in_a_copy(vm, "true\n", |copy, _| resident(copy) >> 20);
    let held = held.expect("the copy failed");
    assert!(held + 16 <= before, "the copy holds {held} MiB, the original {before} MiB");
}

/// What goes back is what the kernel counts free, and only that, read with
/// the guest stopped, never inside an allocation: files written in frames
/// freed before, then half deleted (among wholly free pages a program
/// left too), keep their bytes once the free
/// pages are dropped, and the first step after,
/// in the VM and in a branch's copy, writes 150 MiB at once and reads back
/// what it wrote. (A page taken back that the kernel still used would read
/// zeros.)
#[test]
fn memory_given_back_is_used_again_at_once() {
    let busybox = image(&reference("busybox"));
    let run = Run { ram: 512 << 20, ..test_run(&["sh"], &["PATH=/bin"], "/") };
    let mut vm = picobox_host::boot(busybox, &run, true).unwrap();
    let files = "for i in $(seq 100); do head -c 1048576 /dev/urandom > /a$i; done; rm /a*; \
        for i in $(seq 100); do head -c 1048576 /dev/urandom > /k$i; done; \
        for i in $(seq 51 100); do rm /k$i; done; cat /k* | md5sum > /sum";
    let first = format!("{files}; {}; echo $?\n", dd(150));
    let mut host = Captured::lines(&[&first]);
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    assert_eq!(String::from_utf8_lossy(&host.source.output), "0\n");
    let check = "[ \"$(cat /k* | md5sum)\" = \"$(cat /sum)\" ] && echo kept; \
        head -c 157286400 /dev/urandom | tee /big | md5sum > /wrote; \
        [ \"$(md5sum < /big)\" = \"$(cat /wrote)\" ] && echo same; rm /big\n";
    let (mut vm, copy) = in_a_copy(vm, check, |_, output| (output == "kept\nsame\n") as usize);

    assert_eq!(copy, Some(1), "the copy's files changed");
    let mut host = Captured::lines(&[check]);
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    assert_eq!(String::from_utf8_lossy(&host.source.output), "kept\nsame\n");
}

/// A branch's copy takes its first frames from the 2 MiB pages it still
/// holds, not from those the branch's give-back took back: after a step
/// that frees 24 MiB, a command in the copy leaves no more of RAM's
/// 2 MiB pages held than the original held as it branched. (Last freed
/// first, the copy took them from the pages the step freed last, which
/// the give-back had taken.)
#[test]
fn a_copys_first_frames_are_from_pages_it_holds() {
    let busybox = image(&reference("busybox"));
    let mut vm =
        picobox_host::boot(busybox, &test_run(&["sh"], &["PATH=/bin"], "/"), true).unwrap();
    let mut host = Captured::lines(&[&format!("{}; echo $?\n", dd(24))]);
    assert_eq!(picobox_host::run(&mut vm, &mut host).unwrap(), Ran::Stopped);
    assert_eq!(String::from_utf8_lossy(&host.source.output), "0\n");
    let command = "/bin/busybox true; echo $?\n";
    let (vm, copy) = in_a_copy(vm, command, |copy, output| match output {
        "0\n" => ram_pages_held(copy).len(),
        _ => usize::MAX,
    });
    let copy = copy.expect("the copy failed");
    let original = ram_pages_held(&vm).len();
    assert!(copy <= original, "the copy holds {copy} 2 MiB pages, the original {original}");
}
