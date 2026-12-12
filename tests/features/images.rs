//! Real images in the VM, beyond the tiers' cases: busybox's files,
//! layers merged as the kernel sees them, two runs the same, the streams
//! apart, Ubuntu 26.04's uutils coreutils, and an environment's changes
//! made an image (`pbox image`), an image built from a Dockerfile
//! (`pbox build`), and an image's USER.

use picobox_host::env::{DIR, END, ENTRY, FILE, Head};
use picobox_host::{Exit, ImageFile};
use picobox_image::meta::{Meta, MetaBuilder, ROOT};
use picobox_image::{layer_meta, merge, root};
use picobox_tests::{Outcome, changesets, image, reference, served, vm, vm_console, with_meta};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn busybox() -> &'static [ImageFile] {
    image(&reference("busybox"))
}

/// The kernel's file system over layers (their metadata), as busybox's
/// applets see it:
/// whiteouts, opaque and implied directories, a file over a directory
/// and a directory over a file, hard links in two layers, one across
/// two directories (one node: a write through one name shows through the
/// others, and its link count drops when a name goes). A lookup in a directory not read yet (`fs::child`) finds
/// what the full read (`fs::entries`) would, before and after it; the
/// full read keeps the nodes lookups made; and inode numbers are unique
/// across layers.
#[test]
fn layers_in_the_kernel() {
    use picobox_tests::{Content::*, layer_of};
    let (_, image) =
        picobox_host::store::image(&picobox_host::store::data_dir(), &reference("busybox"))
            .unwrap();
    // Its one layer and ours (not its metadata): the test's go between.
    let mut files = image.into_iter();
    let [busybox, ours] = [(); 2].map(|_| files.next().unwrap());
    let l1 = layer_of(
        "kernel-1",
        &[
            ("m/d/a", File(b"a", 0o644)),
            ("m/d/b", File(b"b", 0o644)),
            ("m/d/sub/x", File(b"x", 0o644)),
            ("m/w/old", File(b"old", 0o644)),
            ("m/o/old", File(b"old", 0o644)),
            ("m/f/old", File(b"old", 0o644)),
            ("m/g/inner", File(b"inner", 0o644)),
            ("m/gone/inner", File(b"inner", 0o644)),
            ("m/t", Dir(0o1777)),
            ("m/t/old", File(b"old", 0o644)),
            ("m/p1", File(b"p", 0o644)),
            ("m/p2", Link("m/p1")),
            ("m/x", File(b"x", 0o644)),
        ],
    );
    let l2 = layer_of(
        "kernel-2",
        &[
            ("m/d/b", Whiteout),
            ("m/w", Whiteout),
            ("m/gone", Whiteout),
            ("m/o", Opaque),
            ("m/o/new", File(b"new", 0o644)),
            ("m/f", File(b"a file", 0o644)),
            ("m/g", File(b"a file", 0o644)),
            ("m/t/new", File(b"new", 0o644)),
            ("m/q1", File(b"q", 0o644)),
            ("m/q2", Link("m/q1")),
            ("m/h1", File(b"h", 0o644)),
            ("m/h2", Link("m/h1")),
            ("m/d/h3", Link("m/h1")),
        ],
    );
    let l3 = layer_of(
        "kernel-3",
        &[
            ("m/w/new", File(b"w", 0o644)),
            ("m/f/new", File(b"f", 0o644)),
            ("m/d/c", File(b"c", 0o644)),
        ],
    );
    let layers = [busybox, l1, l2, l3, ours];
    let layers = with_meta("kernel", layers.into());
    // Queries that look names up in /m before it is listed, and again after.
    let queries = "stat -c '%h %a %n' /m /m/t /m/d; \
        for p in d/b o/old w/old f/old gone; do [ -e /m/$p ] && echo $p shows; done; \
        cat /m/p1 /m/q1 /m/w/new /m/f/new /m/g; echo; ls /m/d /m/o /m/t /m/w";
    let script = format!(
        "{queries}; echo ==; exec 3>>/m/x; cat /m/h1; echo; [ -e /m/d/new ] || touch /m/d/new; \
         ls -R /m; echo more >&3; cat /m/x; echo hh >> /m/h1; cat /m/h2 /m/d/h3; \
         stat -c %i /m/h1 /m/h2 /m/d/h3 | uniq | wc -l; \
         stat -c %h /m/h1; rm /m/h2; stat -c %h /m/h1; rm /m/d/a; [ -e /m/d/a ] || echo removed; \
         echo ==; {queries}; echo ==; touch /tmp/new; \
         find / -path /proc -prune -o -print | while read f; do stat -c '%i %h %F' \"$f\"; done \
         | awk '$2 == 1 || $3 == \"directory\" {{ print $1 }}' | sort | uniq -d"
    );
    let out = vm(&layers, &["sh", "-c", &script]);
    let parts: Vec<&str> = out.output.split("==\n").collect();
    assert_eq!(parts.len(), 4, "{}", out.output);
    // /m: itself, its name, and d, f, o, t, w; t keeps the lower layer's
    // 1777 under the upper's implied entry.
    let queried = |d: &str| {
        format!(
            "7 755 /m\n2 1777 /m/t\n3 755 /m/d\npqwfa file\n\
             /m/d:\n{d}sub\n\n/m/o:\nnew\n\n/m/t:\nnew\nold\n\n/m/w:\nnew\n"
        )
    };
    assert_eq!(parts[0], queried("a\nc\nh3\n"), "before /m is listed");
    let listed = "h\n/m:\nd\nf\ng\nh1\nh2\no\np1\np2\nq1\nq2\nt\nw\nx\n\n\
        /m/d:\na\nc\nh3\nnew\nsub\n\n/m/d/sub:\nx\n\n/m/f:\nnew\n\n/m/o:\nnew\n\n\
        /m/t:\nnew\nold\n\n/m/w:\nnew\nxmore\nhhh\nhhh\n1\n3\n2\nremoved\n";
    assert_eq!(parts[1], listed, "listed");
    assert_eq!(parts[2], queried("c\nh3\nnew\n"), "after /m is listed");
    assert_eq!(parts[3], "", "inode numbers repeat");
}

/// File-reading applets see the image.
/// A name's key is its first eight bytes, big-endian, zero-padded, at
/// every length around eight (the lookup's and the metadata writer's one
/// function, its bytes no longer copied).
#[test]
fn a_name_s_key_is_its_first_eight_bytes() {
    let name = b"abcdefghij";
    for len in 0..=9 {
        let mut padded = [0; 8];
        let n = len.min(8);
        padded[..n].copy_from_slice(&name[..n]);
        let key = picobox_image::meta::key(&name[..len]);
        assert_eq!(key, u64::from_be_bytes(padded), "a name of {len} bytes");
    }
    assert!(picobox_image::meta::key(b"a") < picobox_image::meta::key(b"a\x01"));
}

#[test]
fn busybox_files() {
    let (_tree, layers) = busybox().split_last().unwrap();
    let changesets = changesets(layers);
    let tables: Vec<MetaBuilder> = changesets.iter().map(layer_meta).collect();
    let layers: Vec<Meta> = tables.iter().map(MetaBuilder::meta).collect();
    // The image's top directories, the kernel's /proc among them.
    let mut names = Vec::new();
    merge(&layers, &root(&layers).sources, |name, _| {
        names.push(String::from_utf8(name.to_vec()).unwrap() + "\n")
    });
    assert!(names.contains(&"proc\n".into()));
    assert_eq!(vm(busybox(), &["ls", "/"]).output, names.concat());

    let img = layers[0]; // busybox's, beneath the kernel's
    let child = |dir, name: &[u8]| {
        let children = img.children(dir);
        &children[img.search(children, name).unwrap()]
    };
    let etc = img.inode(child(&img.inodes[ROOT as usize], b"etc"));
    let passwd = img.inode(child(etc, b"passwd"));
    let passwd = &busybox()[0][passwd.off as usize * 4096..][..passwd.stat.size as usize];
    let cat = vm(busybox(), &["cat", "/etc/passwd"]);
    assert_eq!((cat.output.as_bytes(), cat.exit), (passwd, Exit::Code(0)));
}

/// An image's inode numbers are its metadata's inodes, by their place
/// there, whichever layer a file is in (/etc/hosts is in the one every
/// image gets on top): the root's 1 (`ROOT`), a hard link's names one
/// (busybox's /bin/sh and /bin/busybox), and none 0, no inode, which
/// glibc's readdir skips; small, where git keeps 32 bits of them, and the
/// same whatever a run looked up first.
#[test]
fn inode_numbers_are_meta_inodes() {
    let (meta, _) = busybox().split_last().unwrap();
    let meta = Meta::new(meta);
    let at = |dir, name: &str| {
        let children = meta.children(dir);
        &children[meta.search(children, name.as_bytes()).unwrap()]
    };
    let root = &meta.inodes[ROOT as usize];
    let (bin, etc) = (at(root, "bin"), at(root, "etc"));
    let names = [at(meta.inode(etc), "hosts"), at(meta.inode(bin), "sh"), bin];
    let inos = names.map(|e| e.ino());
    assert_eq!(at(meta.inode(bin), "busybox").ino(), inos[1], "a hard link");
    let script = "stat -c %i / /etc/hosts /bin/sh /bin/busybox /bin; ls -id /; \
        ls -ai / /bin /dev /etc /proc /proc/self";
    let out = vm(busybox(), &["sh", "-c", script]);
    let mut lines = out.output.lines();
    let stat: Vec<&str> = lines.by_ref().take(5).collect();
    let [hosts, sh, bin] = inos.map(|i| i.to_string());
    assert_eq!(stat, ["1", &hosts, &sh, &sh, &bin], "{}", out.output);
    let ls_root: Vec<&str> = lines.next().unwrap_or("").split_whitespace().collect();
    assert_eq!(ls_root, ["1", "/"], "{}", out.output);
    // Each listed name's number: none is 0.
    let listed: Vec<u64> =
        lines.filter_map(|l| l.split_whitespace().next()?.parse().ok()).collect();
    assert!(listed.len() > 400, "{}", out.output);
    assert!(!listed.contains(&0), "a name of inode 0: {}", out.output);
}

/// A listing's inode numbers (getdents' `d_ino`, read from the metadata for
/// a name with no node) are the ones `stat` gives, files' and
/// directories', in the image's layers and the one on top.
#[test]
fn listed_inodes_are_stat_inodes() {
    let script = "import os\n\
        for d in ['/', '/etc', '/usr/bin']:\n\
        \x20   listed = list(os.scandir(d))\n\
        \x20   print(len(listed), *[e.name for e in listed if e.inode() != os.lstat(e.path).st_ino])\n";
    let out = python_stdin(script);
    let lines: Vec<&str> = out.output.lines().collect();
    assert_eq!(lines.len(), 3, "{}", out.output);
    for line in lines {
        assert!(line.parse::<u32>().is_ok_and(|n| n > 5), "names whose inodes differ: {line}");
    }
}

/// The design's first promise: a program run twice runs the same, though
/// everything that makes two runs differ under Linux is in it (on the host,
/// every line of the script's output differs between two runs). Each run
/// is also replayed from its journal (`vm_console`).
#[test]
fn two_runs_are_the_same() {
    let script = include_str!("nondeterminism.py");
    let run = || python_stdin(script);
    let first = run();
    assert_eq!(first.exit, Exit::Code(0), "{}", first.output);
    assert_eq!(first.output.lines().count(), 6, "{}", first.output);
    assert_eq!(run(), first);
}

/// A directory lists in order of its names, sorted (not docker's: its
/// order is the file system's): one read from the metadata as the listing
/// reads it, one after a lookup in it, one changed since it was read (a
/// name added, one of the image's removed), and one made here.
#[test]
fn directories_list_by_name() {
    let script = "import os\n\
        print(*os.listdir('/etc'))\n\
        os.stat('/usr/local/bin/python3')\n\
        print(*os.listdir('/usr/local/bin'))\n\
        open('/etc/0new', 'w').close()\n\
        os.remove('/etc/passwd')\n\
        print(*os.listdir('/etc'))\n\
        os.mkdir('/tmp/d')\n\
        for n in ['b', 'a', '10', '2']: open('/tmp/d/' + n, 'w').close()\n\
        print(*os.listdir('/tmp/d'))\n";
    let out = python_stdin(script);
    let lists: Vec<Vec<&str>> = out.output.lines().map(|l| l.split(' ').collect()).collect();
    assert_eq!(lists.len(), 4, "{}", out.output);
    for list in &lists {
        assert!(list.is_sorted(), "{list:?}");
    }
    assert!(lists[0].contains(&"passwd") && !lists[2].contains(&"passwd"), "{}", out.output);
    assert!(lists[2].contains(&"0new") && lists[3].len() == 4, "{}", out.output);
}

/// A test's layer made again under its name, as copies of one test binary
/// running at once make each of theirs, leaves the one made before as it
/// was: written in place, it changed (or, truncated, was gone) under a VM
/// mapping it, whose next read of it there was KVM_RUN's EFAULT. But the
/// one made again holds its own files: a test's name says nothing of them
/// (a test changed, its program rebuilt), so one there is no store's.
#[test]
fn a_layer_made_again_leaves_the_mapped_one() {
    use picobox_tests::{Content::*, layer_of};
    let first = layer_of("made-again", &[("f", File(b"first", 0o644))]);
    let bytes = first.to_vec();
    let again = layer_of("made-again", &[("f", File(b"other", 0o644))]);
    assert!(*first == *bytes, "the mapped layer changed");
    assert!(*again != *bytes, "the layer made again is the first's");
}

/// The kernel's files, from our layer over the image's: /dev's devices and
/// links and /dev/shm, an image's own name there hidden (here /dev/zero,
/// still the device); /proc's, its text files made as they are
/// opened (no size, as Linux's); their directories' link counts, each
/// subdirectory counted (find trusts them); and each file's parent, by
/// which its path is printed (/dev/null's, through /proc/self/fd) and a
/// directory's (/proc/self, as the cwd). /dev/null reads nothing.
/// /proc/net's two files name eth0 (its device; its two routes).
#[test]
fn boot_files() {
    use picobox_tests::{Content::*, layer_of};
    let (_, image) =
        picobox_host::store::image(&picobox_host::store::data_dir(), &reference("busybox"))
            .unwrap();
    let mut files = image.into_iter();
    let [busybox, ours] = [(); 2].map(|_| files.next().unwrap());
    let dev = layer_of("boot-dev", &[("dev/zero", File(b"the image's\n", 0o644))]);
    let layers = with_meta("boot-dev", vec![busybox, dev, ours]);
    let script = "ls /dev /proc /proc/self; stat -c %F /dev/zero; cat /proc/version /proc/cpuinfo; uname -a; \
        stat -c '%h %A %s %n' /dev /dev/shm /dev/null /dev/fd /proc /proc/self /proc/version; \
        readlink /proc/self/fd/0 </dev/null; wc -c </dev/null; grep -c eth0 /proc/net/dev /proc/net/route; \
        grep -c tmpfs /proc/filesystems; df -P | awk 'NR > 1 {print $1, $6}'; wc -l </proc/self/mountinfo; \
        cd /proc/self && pwd -P";
    let out = vm(&layers, &["sh", "-c", script]);
    let expected = "/dev:\nfd\nnull\nptmx\npts\nrandom\nshm\nstderr\nstdin\nstdout\ntty\nurandom\nzero\n\n\
        /proc:\n1\n2\ncpuinfo\nfilesystems\nmeminfo\nmounts\nnet\nself\nstat\nsys\nuptime\nversion\n\n\
        /proc/self:\ncmdline\ncomm\nexe\nfd\nmaps\nmountinfo\nmounts\nstat\nstatus\ntask\n\
        character special file\nLinux version 6.8.0 #1 SMP Picobox\nprocessor\t: 0\nmodel name\t: Picobox virtual CPU\nflags\t\t: pni\n\nLinux picobox 6.8.0 #1 SMP Picobox x86_64 GNU/Linux\n\
        4 drwxr-xr-x 4096 /dev\n2 drwxrwxrwt 4096 /dev/shm\n1 crw-rw-rw- 0 /dev/null\n\
        1 lrwxrwxrwx 13 /dev/fd\n5 dr-xr-xr-x 4096 /proc\n2 dr-xr-xr-x 4096 /proc/self\n\
        1 -r--r--r-- 35 /proc/version\n/dev/null\n0\n/proc/net/dev:1\n/proc/net/route:2\n\
        1\noverlay /\nproc /proc\ntmpfs /dev\ndevpts /dev/pts\nshm /dev/shm\n5\n/proc/self\n";
    assert_eq!((&out.output[..], out.exit), (expected, Exit::Code(0)));
}

/// A mapped file's line in /proc/self/maps costs the same whatever its
/// directory holds: a file mapped 250 times between 250 mappings of
/// another (so each of its lines names it anew, as a program's libraries
/// do), the listing read four times, in a directory of 4,000 names (its
/// own last) and in one of a single name. Chrome's processes list their
/// libraries so at their start (in /usr/lib/x86_64-linux-gnu's 593
/// names), and finding each mapping's name by walking its directory had
/// been half the kernel's instructions there.
#[test]
fn a_mapped_file_s_path_is_not_searched_for() {
    maps_cost_alike("mapped");
}

/// The same for a directory on its path that was made as an ancestor
/// (`zz`, of `sub`, found by no dirent of its own), last of 4,000 names:
/// it had walked them for each line (Python's /usr and /usr/lib, as the
/// maps workload has them), and now finds its name once, at its first
/// print.
#[test]
fn an_ancestor_s_name_is_not_searched_for() {
    maps_cost_alike("zz/sub/mapped");
}

/// A file at `path` in /big, beside 4,000 names, and in /small, alone,
/// mapped as `a_mapped_file_s_path_is_not_searched_for` says: the same
/// lines, at a cost within 1%.
fn maps_cost_alike(path: &str) {
    use picobox_tests::{Content::File, layer_of, vm_instructions};
    let (_, mut layers) =
        picobox_host::store::image(&picobox_host::store::data_dir(), &reference("python")).unwrap();
    layers.pop(); // its metadata: ours is made below
    let names: Vec<String> = (0..4000).map(|i| format!("big/f{i:04}")).collect();
    let page = File(&[1; 4096], 0o644);
    let files = names.iter().map(|n| (&n[..], File(b"", 0o644)));
    let (big, small) = (format!("big/{path}"), format!("small/{path}"));
    let files: Vec<_> = files.chain([(&big[..], page), (&small[..], page)]).collect();
    // Each test its own image: the two run at once in this binary.
    let name = format!("maps-dirs-{}", path.replace('/', "-"));
    layers.push(layer_of(&name, &files));
    let layers = with_meta(&name, layers);
    let script = "import mmap, os, sys
fds = [os.open(path, os.O_RDONLY) for path in (sys.argv[1], '/etc/passwd')]
maps = [mmap.mmap(fds[i % 2], 4096 * (1 - i % 2), prot=mmap.PROT_READ) for i in range(500)]
for _ in range(4):
    lines = open('/proc/self/maps').read().count(sys.argv[1])
print(lines)";
    let run =
        |path: &str| vm_instructions(&layers, &["python3", "-c", script, &format!("/{path}")]);
    let ((big, big_n), (small, small_n)) = (run(&big), run(&small));
    assert_eq!((&big.output[..], &big.exit), ("250\n", &Exit::Code(0)));
    assert_eq!((&small.output, &small.exit), (&big.output, &big.exit));
    let more = big_n as f64 / small_n as f64 - 1.0;
    println!("guest instructions: {big_n} in the large directory, {small_n} in the small");
    assert!(more < 0.01, "in the large directory {:.1}% more instructions", more * 100.0);
}

/// An ancestor's image name, kept at its first print, is not read
/// once the ancestor moves, nor once another takes the name, and is read
/// again once it moves back: an open file's path under it, printed
/// between each step.
#[test]
fn an_ancestor_s_kept_name_follows_its_renames() {
    use picobox_tests::{Content::File, layer_of};
    let (_, mut layers) =
        picobox_host::store::image(&picobox_host::store::data_dir(), &reference("python")).unwrap();
    layers.pop(); // its metadata: ours is made below
    layers.push(layer_of("ancestor-renames", &[("top/zz/sub/f", File(b"", 0o644))]));
    let layers = with_meta("ancestor-renames", layers);
    let script = "import os
fd = os.open('/top/zz/sub/f', os.O_RDONLY)
link = lambda: print(os.readlink(f'/proc/self/fd/{fd}'))
link()
os.rename('/top/zz', '/top/yy')
link()
os.mkdir('/top/zz')
link()
os.rmdir('/top/zz')
os.rename('/top/yy', '/top/zz')
link()";
    let out = vm(&layers, &["python3", "-c", script]);
    let expected = "/top/zz/sub/f\n/top/yy/sub/f\n/top/yy/sub/f\n/top/zz/sub/f\n";
    assert_eq!((&out.output[..], out.exit), (expected, Exit::Code(0)));
}

/// /proc/self/maps' listing is made at the open's first read, not at the
/// open: chromedriver's thread that forks Chrome opens it and closes it
/// unread (`programs.md`), so 200 such opens among 500 mappings cost what
/// 200 of /proc/version do; and read after 10 more mappings, it has them.
#[test]
fn an_unread_listing_is_never_made() {
    use picobox_tests::vm_instructions;
    let script = "import mmap, sys
maps = [mmap.mmap(-1, 4096) for _ in range(500)]
for _ in range(200):
    open(sys.argv[1]).close()
f = open(sys.argv[1])
maps += [mmap.mmap(-1, 4096) for _ in range(10)]
print(f.read().count('/dev/zero (deleted)'))";
    let run = |path| vm_instructions(image(&reference("python")), &["python3", "-c", script, path]);
    let ((maps, maps_n), (version, version_n)) = (run("/proc/self/maps"), run("/proc/version"));
    assert_eq!((&maps.output[..], &maps.exit), ("510\n", &Exit::Code(0)));
    assert_eq!((&version.output[..], &version.exit), ("0\n", &Exit::Code(0)));
    let more = maps_n as f64 / version_n as f64 - 1.0;
    println!("guest instructions: {maps_n} opening maps, {version_n} opening version");
    assert!(more < 0.05, "opening maps {:.1}% more instructions", more * 100.0);
}

/// The command is searched on PATH in order: past a directory that isn't
/// there and one without it, to the first that has it, which is the path
/// /proc/self/exe gives (an applet is a hard link, its own file); and
/// found nowhere, it's a shell's "command not found".
#[test]
fn command_found_on_path() {
    let env = ["PATH=/missing:/etc:/bin:/usr/bin"];
    let found = vm_console(busybox(), &["readlink", "/proc/self/exe"], &env, "/", None).0;
    assert_eq!((&found.output[..], found.exit), ("/bin/readlink\n", Exit::Code(0)));
    let nowhere = vm_console(busybox(), &["nowhere"], &env, "/", None).0;
    assert_eq!(nowhere.exit, Exit::Code(127));
}

/// Init adds Docker's defaults the entrypoint's variables leave out, after
/// them: PATH, HOME (uid 0's home in /etc/passwd, wherever its line is,
/// or `/` if none is uid 0's, as runc's) and HOSTNAME (uname's); one set,
/// even empty, is kept.
#[test]
fn init_adds_docker_s_defaults() {
    use picobox_tests::{Content::*, layer_of};
    let env_with = |name: &str, passwd: &[u8], env: &[&str]| {
        let (_, mut layers) =
            picobox_host::store::image(&picobox_host::store::data_dir(), &reference("busybox"))
                .unwrap();
        layers.pop(); // its metadata, for one with the file too
        layers.push(layer_of(name, &[("etc/passwd", File(passwd, 0o644))]));
        let layers = with_meta(name, layers);
        vm_console(&layers, &["/bin/env"], env, "/", None).0.output
    };
    let path = format!("PATH={}\n", picobox_host::oci::DEFAULT_PATH);
    let second =
        b"nobody:x:65534:65534::/nonexistent:/bin/false\nadmin:x:0:0::/home/admin:/bin/sh\n";
    let all = format!("A=1\n{path}HOME=/home/admin\nHOSTNAME=picobox\n");
    assert_eq!(env_with("home-second", second, &["A=1"]), all);
    let no_root = b"nobody:x:65534:65534::/nonexistent:/bin/false\n";
    let all = format!("{path}HOME=/\nHOSTNAME=picobox\n");
    assert_eq!(env_with("home-none", no_root, &[]), all);
    let set = ["HOSTNAME=h", "HOME=", "PATH=/bin"];
    assert_eq!(env_with("home-set", second, &set), "HOSTNAME=h\nHOME=\nPATH=/bin\n");
}

/// The search skips a name that is no program (a file without an exec bit,
/// a directory, a dangling symlink, a symlink to a file with a trailing
/// slash), follows a symlinked directory, takes the first of two, and runs
/// the path as it built it (a script's `$0`): relative entries from the
/// working directory, `..` too; a command with a slash isn't searched
/// for; one found that isn't a program (EACCES) ends 126, as Docker's, one
/// found nowhere 127.
#[test]
fn path_search_rules() {
    use picobox_tests::{Content::*, layer_of};
    let (_, mut layers) =
        picobox_host::store::image(&picobox_host::store::data_dir(), &reference("busybox"))
            .unwrap();
    layers.pop(); // its metadata, for one with the files too
    let files = [
        ("first/hello", File(b"#!/bin/sh\necho first $0\n", 0o755)),
        ("second/hello", File(b"#!/bin/sh\necho second $0\n", 0o755)),
        ("plain/hello", File(b"#!/bin/sh\necho plain\n", 0o644)),
        ("dir/hello", Dir(0o755)),
        ("dangling/hello", Symlink("/nowhere")),
        ("slash/hello", Symlink("/second/hello/")),
        ("link", Symlink("first")),
    ];
    layers.push(layer_of("path-search", &files));
    let layers = with_meta("path-search", layers);
    let run = |cmd: &str, path: &str, cwd: &str| {
        let env = [&format!("PATH={path}")[..]];
        vm_console(&layers, &[cmd], &env, cwd, None)
    };
    let skipped = "/missing:/plain:/dir:/dangling:/slash:/link:/second";
    assert_eq!(run("hello", skipped, "/").0.output, "first /link/hello\n");
    assert_eq!(run("hello", "/second:/first", "/").0.output, "second /second/hello\n");
    assert_eq!(run("hello", ":first", "/").0.output, "first first/hello\n");
    assert_eq!(run("hello", "../first", "/second").0.output, "first ../first/hello\n");
    assert_eq!(run("./hello", "/first", "/second").0.output, "second ./hello\n");
    assert_eq!(run("hello", "/plain:/dir:/dangling", "/").0.exit, Exit::Code(126));
    assert_eq!(run("hello", "/dangling", "/").0.exit, Exit::Code(127));
    assert_eq!(run("/plain/hello", "/first", "/").0.exit, Exit::Code(126));
}

/// Ubuntu 26.04's coreutils, uutils': one Rust program for all, which
/// picks the utility by the name it was run by (AT_EXECFN), each a hard
/// link the shell finds through /usr/bin's symlinks. The tiers pin an
/// older ubuntu, whose coreutils are GNU's.
#[test]
fn uutils_coreutils() {
    let ubuntu =
        image("ubuntu@sha256:0d5255be560e2d2ddcfbfda88549e9e815ef29e7cd7fc62183d5709e6e2963c6");
    let script = "cat /etc/hostname; head -c 4 /etc/os-release; echo";
    let out = vm(ubuntu, &["sh", "-c", script]);
    assert_eq!((&out.output[..], out.exit), ("localhost.localdomain\nPRET\n", Exit::Code(0)));
    // The first command, found on PATH by our init, not a shell.
    let date = vm(ubuntu, &["date", "-u", "-d", "@0", "+%F"]);
    assert_eq!((&date.output[..], date.exit), ("1970-01-01\n", Exit::Code(0)));
}

/// `script` run by the python image's python3 from its stdin (`vm_console`'s
/// run and replay).
fn python_stdin(script: &str) -> Outcome {
    let env = [&format!("PATH={}", picobox_host::oci::DEFAULT_PATH)[..]];
    let python = image(&reference("python"));
    vm_console(python, &["python3", "-"], &env, "/", Some(script.as_bytes())).0
}

/// A write to /dev/urandom mixes into the stream: getrandom's bytes after
/// it differ from a run without it, are the same every run with it, and
/// replay (nearby writes giving unrelated bytes).
#[test]
fn a_write_to_urandom_reseeds() {
    let urandom = |write: &str| {
        let script = format!("{write} head -c 8 /dev/urandom | od -An -tx1");
        let cmd = ["sh", "-c", &script];
        let path = format!("PATH={}", picobox_host::oci::DEFAULT_PATH);
        let run = picobox_tests::test_run(&cmd, &[&path], "/");
        let header = picobox_host::journal::Header { image: String::new(), run };
        let (first, journal) = picobox_tests::record(busybox(), &header, Default::default(), true);
        assert_eq!(picobox_tests::replay(busybox(), &journal, true), first, "a replay differs");
        first.0.output
    };
    let unwritten = urandom("");
    assert_eq!(unwritten, " d0 de 7d 9d 85 5e 1f 10\n"); // after init's exec drew its AT_RANDOM
    let written = urandom("echo 1 >/dev/urandom;");
    assert_ne!(written, unwritten);
    assert_eq!(urandom("echo 1 >/dev/urandom;"), written);
    assert_ne!(urandom("echo 2 >/dev/urandom;"), written);
}

/// An image made of a run's changes (`pbox image`) runs: over
/// busybox, a dump (fixtures, as `dump --changed /` writes them) of a
/// file made, /etc/group deleted, and /etc/passwd renamed. In the new
/// image, found by its name as `pbox run` finds it, the file is there,
/// the deleted one gone, and the renamed one's data at its new name,
/// from the image (the dump has none of it).
#[test]
fn an_image_of_a_runs_changes_runs() {
    let data = picobox_host::store::data_dir();
    let meta = Meta::new(busybox().last().unwrap());
    let ino = |path: &str| meta.walk(ROOT, path.as_bytes()).unwrap();
    let mut listing = b"/\0".to_vec();
    for e in meta.children(&meta.inodes[ROOT as usize]) {
        let name = std::str::from_utf8(meta.name(e)).unwrap();
        let flag = if name == "etc" { "-" } else { "d" }; // its names changed
        listing.extend(format!("{} {flag} {name}\0", e.ino()).as_bytes());
    }
    listing.extend(format!("{} - hello\0/etc\0", 1 << 20).as_bytes());
    for e in meta.children(&meta.inodes[ino("etc") as usize]) {
        let name = std::str::from_utf8(meta.name(e)).unwrap();
        let name = if name == "passwd" { "passwd2" } else { name };
        if name != "group" {
            listing.extend(format!("{} d {name}\0", e.ino()).as_bytes());
        }
    }
    // The dump's stream (picobox_init::Head): a file, then the directory.
    let mut dump = Vec::new();
    for (kind, path, data) in [(FILE, "hello", &b"hello\n"[..]), (DIR, "etc", b"")] {
        let (path_len, len) = (path.len() as u32, data.len() as u64);
        dump.extend(Head { kind, mode: 0o644, uid: 0, gid: 0, mtime: 1000, path_len, len }.bytes());
        dump.extend(path.as_bytes());
        dump.extend(data);
    }
    dump.extend([END; ENTRY]);

    let base = picobox_host::oci::resolve(&data, &reference("busybox")).unwrap().unwrap();
    let name = "localhost/pbox-test-commit:images";
    let layer = picobox_host::oci::changes(&data, &base, &dump[..], &listing).unwrap();
    picobox_host::oci::layered(&data, &base, name, layer).unwrap();
    let (_, image) = picobox_host::store::image(&data, name).unwrap();
    let script = "cat /hello; [ -e /etc/group ] || echo gone; [ -e /etc/passwd ] || echo moved; \
        head -c 5 /etc/passwd2";
    let out = vm(&image, &["sh", "-c", script]);
    assert_eq!((out.output.as_str(), out.exit), ("hello\ngone\nmoved\nroot:", Exit::Code(0)));
}

/// An environment's changes as an image (`pbox image`), all through
/// `pbox`: in an environment of busybox, a file made, one written, one
/// chmodded, an image file and an image directory deleted, an image file
/// renamed, an image directory moved (a file then made in it), a symlink,
/// a hard link, an empty directory and a file past the dump's 64 KiB
/// buffer added. The new image runs with each change; and `pbox cp` of
/// the whole tree out of the environment and out of one of the new image
/// gives the same trees: each path's type, mode, contents, link target,
/// and hard links' shared inode.
#[test]
fn an_environment_round_trips_through_an_image() {
    let image = format!("localhost/pbox-test-roundtrip:{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("pbox-roundtrip-{}", std::process::id()));
    remove(&dir);
    let mut owned = Owned { envs: Vec::new(), image: image.clone(), dir: dir.clone() };
    let busybox = reference("busybox");
    let id = started(&busybox);
    owned.envs.push(id.clone());
    let change = "mkdir /new && echo made > /new/file && echo more >> /etc/group \
        && chmod 600 /etc/passwd && rm /etc/shadow && rm -r /var/spool \
        && mv /etc/localtime /root/zone && mv /etc/network /network \
        && echo hook > /network/if-up.d/hook && ln -s ../etc/passwd /new/sym \
        && ln /new/file /new/hard && mkdir /new/empty && seq 30000 > /new/big";
    pbox(&["exec", &id, "sh", "-c", change]);
    pbox(&["image", &id, &image]);

    let check = "cat /new/file; tail -n 1 /etc/group; stat -c %a /etc/passwd; \
        for p in /etc/shadow /var/spool /etc/localtime /etc/network; do \
        [ -e $p ] || echo no $p; done; head -c 4 /root/zone; echo; ls /network; \
        cat /network/if-up.d/hook; readlink /new/sym; [ /new/file -ef /new/hard ] && echo linked; \
        ls -A /new/empty && echo empty; wc -c < /new/big";
    let want = "made\nmore\n600\nno /etc/shadow\nno /var/spool\nno /etc/localtime\n\
        no /etc/network\nTZif\nif-down.d\nif-post-down.d\nif-pre-up.d\nif-up.d\nhook\n\
        ../etc/passwd\nlinked\nempty\n168894\n";
    assert_eq!(pbox(&["exec", &id, "sh", "-c", check]), want, "the environment");
    assert_eq!(pbox(&["run", &image, "sh", "-c", check]), want, "the new image");

    let copy = started(&image);
    owned.envs.push(copy.clone());
    let [env, new] = [(&id, dir.join("env")), (&copy, dir.join("image"))].map(|(id, at)| {
        fs::create_dir_all(&at).unwrap();
        pbox(&["cp", &format!("{id}:/"), at.to_str().unwrap()]);
        described(&at)
    });
    assert!(env.contains(&"new/hard file 644 = new/file".to_owned()), "{env:?}");
    // Each side's lines the other lacks: a few, where the whole is 400.
    let only = |a: &[String], b: &[String]| -> Vec<String> {
        a.iter().filter(|line| !b.contains(line)).cloned().collect()
    };
    assert_eq!((only(&env, &new), only(&new, &env)), (vec![], vec![]));
    // A file into a directory there, under its own name, as docker cp.
    pbox(&["cp", &format!("{id}:/new/file"), dir.to_str().unwrap()]);
    assert_eq!(fs::read_to_string(dir.join("file")).unwrap(), "made\n");
    drop(owned);
    let data = picobox_host::store::data_dir();
    assert_eq!(picobox_host::oci::resolve(&data, &image).unwrap(), None, "the image not forgotten");
}

/// `pbox build` of a Dockerfile that fetches nothing, FROM busybox:
/// an ARG, ENV, WORKDIR, a COPY of a file (one into WORKDIR as `.`, before
/// any RUN made it) and of a directory, RUNs (one with a
/// heredoc), and ENTRYPOINT. The image runs
/// as the Dockerfile says, and its RUNs replayed from their journals
/// (`pbox build --replay`) make the same layers.
#[test]
fn a_dockerfile_builds_and_replays() {
    let image = format!("localhost/pbox-test-build:{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("pbox-build-{}", std::process::id()));
    remove(&dir);
    let owned = Owned { envs: Vec::new(), image: image.clone(), dir: dir.clone() };
    fs::create_dir_all(dir.join("tree/sub")).unwrap();
    // Its own bytes, so no earlier run's COPY is a hit (a hit keeps its times).
    let hi = format!("hi {}", std::process::id());
    fs::write(dir.join("hello"), format!("{hi}\n")).unwrap();
    fs::write(dir.join("tree/sub/f"), "deep\n").unwrap();
    let dockerfile = format!(
        "FROM {}\nARG GREETING=hello\nENV A=1 B=\"two words\"\nWORKDIR /w\nCOPY hello .\nWORKDIR /app\nCOPY hello ./\n\
        COPY tree/ /opt/tree/\nRUN echo \"$GREETING $A $B\" > out && rm /etc/group\n\
        RUN cat hello >> out && pwd >> out\nRUN cat >> out <<'EOS'\n$HOME\nEOS\n\
        ENTRYPOINT [\"sh\", \"-c\", \"cat out /opt/tree/sub/f /w/hello; stat -c %Y /w/hello; ls /etc/group\"]\n",
        reference("busybox")
    );
    fs::write(dir.join("Dockerfile"), dockerfile).unwrap();
    let context = dir.to_str().unwrap();
    let first = pbox(&["build", "-t", &image, context]);
    // Its RUNs made again from their journals: the same layers.
    pbox(&["build", "--replay", first.trim()]);
    // Each layer the build made kept once, converted, with no tar blob
    // beside it; the image runs from those alone.
    let data = picobox_host::store::data_dir();
    let layers = |hex: &str| -> Vec<String> {
        let manifest = fs::read(picobox_host::oci::blob(&data, hex)).unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
        let layers = manifest["layers"].as_array().unwrap().iter();
        layers.map(|l| l["digest"].as_str().unwrap()[7..].to_owned()).collect()
    };
    let base = picobox_host::oci::resolve(&data, &reference("busybox")).unwrap().unwrap();
    let base = layers(&base);
    let made = layers(first.trim().strip_prefix("sha256:").unwrap());
    assert_eq!(made.len(), base.len() + 6, "three COPYs' layers and three RUNs'");
    for hex in &made[base.len()..] {
        assert!(picobox_host::store::layer_path(&data, hex).exists(), "{hex}: not converted");
        assert!(!picobox_host::oci::blob(&data, hex).exists(), "{hex}: its tar kept as a blob");
    }
    let ran = Command::new(picobox_tests::pbox()).args(["run", &image]).output();
    let ran = ran.unwrap();
    let out = String::from_utf8_lossy(&ran.stdout);
    // A copied file keeps its time, as docker's COPY.
    let mtime = fs::metadata(dir.join("hello")).unwrap().mtime();
    assert_eq!(out, format!("hello 1 two words\n{hi}\n/app\n$HOME\ndeep\n{hi}\n{mtime}\n"));
    assert!(String::from_utf8_lossy(&ran.stderr).contains("/etc/group: No such file"));
    drop(owned);
    let kept = data.join("builds").join(first.trim().strip_prefix("sha256:").unwrap());
    assert!(kept.join("from").is_file() && kept.join("9.journal").is_file(), "the build's record");
    fs::remove_dir_all(kept).unwrap();
}

/// `pbox build -m`: each RUN's RAM, as `pbox run -m` (a RUN's files live
/// in it: TUA-Bench's apt-get installs of 2.3 and 5.7 GB ran out of 2
/// GiB). Its replay runs it in as much.
#[test]
fn a_build_takes_its_runs_memory() {
    let dir = std::env::temp_dir().join(format!("pbox-build-memory-{}", std::process::id()));
    remove(&dir);
    let owned = Owned { envs: Vec::new(), image: String::new(), dir: dir.clone() };
    fs::create_dir_all(&dir).unwrap();
    // Its own command, so no earlier build's cached step is a hit.
    let check = "awk '/MemTotal/ { exit !($2 > 3 * 1024 * 1024) }' /proc/meminfo";
    let dockerfile =
        format!("FROM {}\nRUN {check} # {}\n", reference("busybox"), std::process::id());
    fs::write(dir.join("Dockerfile"), dockerfile).unwrap();
    let built = pbox(&["build", "-m", "4g", dir.to_str().unwrap()]);
    pbox(&["build", "--replay", built.trim()]); // its RAM the journal's
    drop(owned);
}

/// A build's RUNs, each an environment of the build's own process, leave
/// it no zombie: a long-lived starter (a build of many RUNs, the library's
/// callers) would keep one a step otherwise.
#[test]
fn a_builds_runs_leave_it_no_zombie() {
    let dir = std::env::temp_dir().join(format!("pbox-build-zombies-{}", std::process::id()));
    remove(&dir);
    let owned = Owned { envs: Vec::new(), image: String::new(), dir: dir.clone() };
    let _left = Left(dir.clone()); // a hung build, its servers: killed
    fs::create_dir_all(&dir).unwrap();
    let steps = "RUN true\nRUN true\nRUN sleep 3\n";
    fs::write(dir.join("Dockerfile"), format!("FROM {}\n{steps}", reference("busybox"))).unwrap();
    let mut build = Command::new(picobox_tests::pbox());
    build.args(["build", "--no-cache", dir.to_str().unwrap()]).stdout(std::process::Stdio::null());
    let mut build = build.spawn().unwrap();
    // Counted when two samples in a row see them: a server's parent is one
    // for the moment before its reaping.
    let (mut most, mut before) = (0, 0);
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = build.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the build ran past 60 s");
        let now = zombies_of(build.id());
        most = most.max(now.min(before));
        before = now;
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "the build failed");
    assert_eq!(most, 0, "zombies of the build's RUNs");
    drop(owned);
}

/// A build killed mid-RUN (SIGKILL, or a ^C, which misses the server's
/// group) takes the RUN's environment with it: its server, the build's
/// grandchild, child of nothing that waits for it, served an idle VM
/// forever otherwise.
#[test]
fn a_killed_build_leaves_no_environment() {
    let dir = std::env::temp_dir().join(format!("pbox-build-killed-{}", std::process::id()));
    remove(&dir);
    let owned = Owned { envs: Vec::new(), image: String::new(), dir: dir.clone() };
    let left = Left(dir.clone());
    fs::create_dir_all(&dir).unwrap();
    let dockerfile = format!("FROM {}\nRUN echo begun; sleep 30\n", reference("busybox"));
    fs::write(dir.join("Dockerfile"), dockerfile).unwrap();
    let mut build = Command::new(picobox_tests::pbox());
    build.args(["build", "--no-cache", dir.to_str().unwrap()]);
    build.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    let mut build = build.spawn().unwrap();
    // Killed mid-RUN: once its command has begun (its output on the build's stderr).
    let stderr = std::io::BufReader::new(build.stderr.take().unwrap());
    let mut lines = std::io::BufRead::lines(stderr).map_while(Result::ok);
    assert!(lines.any(|line| line == "begun"), "the RUN never began");
    build.kill().unwrap();
    build.wait().unwrap();
    // Its command killed as its client went, the server, idle, sees its
    // owner gone: well before `sleep 30` would end.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !left.pids().is_empty() {
        assert!(Instant::now() < deadline, "left running: {:?}", left.pids());
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(owned);
}

/// The processes whose command line names a test's directory: the builds
/// it started and their servers, forks that keep their starter's command
/// line. Killed when dropped, so a test that fails leaves none running.
struct Left(PathBuf);

impl Left {
    fn pids(&self) -> Vec<u32> {
        // A whole argument, not a longer path holding it (another run's dir).
        let named = self.0.to_str().unwrap().as_bytes();
        let proc = fs::read_dir("/proc").unwrap();
        let pids = proc.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok());
        let cmdline = |pid: &u32| fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let names_it = |pid: &u32| cmdline(pid).split(|&b| b == 0).any(|arg| arg == named);
        pids.filter(names_it).collect()
    }
}

impl Drop for Left {
    fn drop(&mut self) {
        for pid in self.pids() {
            // SAFETY: a signal, no memory involved.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    }
}

/// `pbox build`'s step cache: two Dockerfiles sharing FROM, a COPY and a
/// first RUN build the shared RUN once, to the same layers; a changed ARG,
/// or a changed file a COPY before it copies, runs it again; and with its
/// layer gone from the store, a cached RUN's layer is made again from its
/// journal, the image the same, its RUNs then replayed from the journals
/// the cache kept; `--no-cache` runs every RUN.
#[test]
fn builds_share_their_steps() {
    let dir = std::env::temp_dir().join(format!("pbox-build-cache-{}", std::process::id()));
    remove(&dir);
    let owned = Owned { envs: Vec::new(), image: String::new(), dir: dir.clone() };
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("hello"), format!("hi {}\n", std::process::id())).unwrap();
    // The shared RUN's output is this test's alone, so its layer is too.
    let prefix = format!(
        "FROM {}\nARG X=1\nCOPY hello /h\nRUN echo shared-$X-{} > /s\n",
        reference("busybox"),
        std::process::id()
    );
    fs::write(dir.join("A"), format!("{prefix}RUN echo a > /a\n")).unwrap();
    fs::write(dir.join("B"), format!("{prefix}RUN echo b > /b\n")).unwrap();
    let data = picobox_host::store::data_dir();
    let mut built = Vec::new();
    // `pbox build` of `args`: its image's layers, and how many RUNs were cached.
    let mut build = |args: &[&str]| {
        let ran = Command::new(picobox_tests::pbox())
            .args(["build"])
            .args(args)
            .arg(&dir)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&ran.stderr).into_owned();
        assert!(ran.status.success(), "pbox build {args:?}: {err}");
        let hex = String::from_utf8(ran.stdout)
            .unwrap()
            .trim()
            .strip_prefix("sha256:")
            .unwrap()
            .to_owned();
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(picobox_host::oci::blob(&data, &hex)).unwrap())
                .unwrap();
        let layers: Vec<String> = manifest["layers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["digest"].as_str().unwrap()[7..].to_owned())
            .collect();
        built.push(hex);
        (layers, err.matches("pbox build: cached").count(), err)
    };
    let (a, cached, _) = build(&["-f", dir.join("A").to_str().unwrap()]);
    assert_eq!(cached, 0);
    let b_file = dir.join("B");
    let b_args = ["-f", b_file.to_str().unwrap()];
    let (b, cached, _) = build(&b_args);
    assert_eq!(cached, 2, "the COPY and the shared RUN");
    let shared = a.len() - 1;
    assert_eq!(a[..shared], b[..shared], "the shared steps' layers");
    let (_, cached, _) = build(&["--no-cache", b_args[0], b_args[1]]);
    assert_eq!(cached, 0, "--no-cache");
    let (_, cached, _) = build(&["--build-arg", "X=2", b_args[0], b_args[1]]);
    assert_eq!(cached, 1, "a changed ARG: the COPY alone");
    fs::write(dir.join("hello"), format!("changed {}\n", std::process::id())).unwrap();
    let (_, cached, _) = build(&b_args);
    assert_eq!(cached, 0, "a changed file copied before it");
    fs::write(dir.join("hello"), format!("hi {}\n", std::process::id())).unwrap();
    // The shared RUN's layer gone (this test's alone), then built again.
    let gone = &a[shared - 1];
    let converted = picobox_host::store::layer_path(&data, gone);
    for file in [picobox_host::store::changeset(&converted), converted] {
        fs::remove_file(file).unwrap();
    }
    assert!(!picobox_host::oci::blob(&data, gone).exists(), "a tar blob kept");
    let (again, cached, err) = build(&b_args);
    assert_eq!(cached, 3, "the COPY, its file new but the same, and both RUNs: {err}");
    assert!(err.contains("made again from its journal"), "{err}");
    assert_eq!(again, b, "the image made again");
    // Its RUNs, both cached, replayed from the journals the cache kept, the
    // images they ran on (this test's alone) gone from the store, as a
    // `pbox gc` takes them: the record has them.
    let record = data.join("builds").join(built.last().unwrap());
    for line in ["4", "5"] {
        let manifest = fs::read(record.join(format!("{line}.manifest"))).unwrap();
        fs::remove_file(picobox_host::oci::blob(&data, &picobox_host::oci::sha256(&manifest)))
            .unwrap();
    }
    let replayed = Command::new(picobox_tests::pbox())
        .args(["build", "--replay", &format!("sha256:{}", built.last().unwrap())])
        .status();
    assert!(replayed.unwrap().success(), "pbox build --replay");
    drop(owned);
    for hex in built {
        let _ = fs::remove_dir_all(data.join("builds").join(hex));
    }
}

/// A multi-stage `pbox build`, fetching nothing: a named stage
/// (`AS` in capitals) whose RUN sees the global ARG it declares, a stage
/// FROM it (a lowercase `as`) whose RUN doesn't, and the image FROM
/// scratch, made of COPY --from each: by name (busybox's /bin, its hard
/// links), by number (a file owned by 1000 keeps its owner and mode, a
/// symlink stays one), two sources at once, and from an image. The image
/// runs; a second build is all hits, the same image; `--replay` makes
/// every RUN's and COPY's layer again, and fails on a COPY's that differs;
/// no stage's image keeps a name; and a changed global ARG builds every
/// step again, the copies' keys following their source stages'.
#[test]
fn a_multi_stage_build() {
    let image = format!("localhost/pbox-test-stages:{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("pbox-build-stages-{}", std::process::id()));
    remove(&dir);
    let owned = Owned { envs: Vec::new(), image: image.clone(), dir: dir.clone() };
    fs::create_dir_all(&dir).unwrap();
    let pid = std::process::id(); // so no earlier build's step is a hit
    let dockerfile = format!(
        "ARG GREETING=hi\nFROM {busybox} AS Build\nARG GREETING\n\
        RUN mkdir /out && echo \"$GREETING {pid}\" > /out/a && ln -s a /out/sym && \
        echo owned > /out/owned && chown 1000:1000 /out/owned && chmod 640 /out/owned\n\
        FROM build as more\nRUN echo \"[$GREETING]\" > /out/b\n\
        FROM scratch\nCOPY --from=build /bin /bin/\nCOPY --from=1 /out /out/\n\
        COPY --from=MORE /out/a /out/b /two/\nCOPY --from={busybox} /bin/busybox /bb/\n\
        ENTRYPOINT [\"/bin/sh\", \"-c\", \"cat /out/sym /two/a /two/b; stat -c '%u %g %a' /out/owned; ls /out; \
        [ $(stat -c %h /bin/ls) -gt 1 ] && echo linked; stat -c %F /out/sym; /bb/busybox echo bb\"]\n",
        busybox = reference("busybox")
    );
    fs::write(dir.join("Dockerfile"), dockerfile).unwrap();
    // `pbox build` of the Dockerfile: its image's digest, and how many steps were cached.
    let build = |args: &[&str]| {
        let pbox = picobox_tests::pbox();
        let ran = Command::new(pbox).args(["build", "-t", &image]).args(args).arg(&dir).output();
        let ran = ran.unwrap();
        let err = String::from_utf8_lossy(&ran.stderr).into_owned();
        assert!(ran.status.success(), "pbox build: {err}");
        (String::from_utf8(ran.stdout).unwrap().trim().to_owned(), err.matches("cached").count())
    };
    let (first, cached) = build(&[]);
    assert_eq!(cached, 0);
    let want = |greeting: &str| {
        format!(
            "{greeting} {pid}\n{greeting} {pid}\n[]\n1000 1000 640\na\nb\nowned\nsym\n\
            linked\nsymbolic link\nbb\n"
        )
    };
    assert_eq!(pbox(&["run", &image]), want("hi"));
    let (again, cached) = build(&[]);
    assert_eq!((again.as_str(), cached), (first.as_str(), 6), "both RUNs and the four COPYs");
    let (code, _, err) = run(&["build", "--replay", &first]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(err.matches("the same layer").count(), 6, "{err}");
    let data = picobox_host::store::data_dir();
    let hex = first.strip_prefix("sha256:").unwrap();
    let tagged = picobox_host::oci::resolve(&data, &image).unwrap();
    assert_eq!(tagged.as_deref(), Some(hex), "-t names the last stage's image");
    let record = data.join("builds").join(hex);
    let runs = fs::read_to_string(record.join("runs")).unwrap();
    let steps: Vec<&str> = runs.lines().map(|l| l.rsplit(' ').next().unwrap()).collect();
    assert_eq!(steps, ["4.journal", "6.journal", "8", "9", "10", "11"], "in the file's order");
    let from = fs::read_to_string(record.join("from")).unwrap();
    let lines: Vec<&str> = from.lines().map(|l| l.split_once(' ').unwrap().0).collect();
    assert_eq!(lines, ["2", "11"], "the images named: {from}");
    let names = fs::read_to_string(data.join("oci/names")).unwrap();
    for line in ["8", "9", "10"] {
        let stage = fs::read(record.join(format!("{line}.manifest"))).unwrap();
        let hex = picobox_host::oci::sha256(&stage);
        assert!(!names.contains(&hex), "line {line}'s stage still named: {names}");
    }
    // Nor the last stage's image so far (its layers the image's): a
    // `localhost/pbox-build/` name left is another build's at once.
    let layers = |hex: &str| {
        let manifest = fs::read(picobox_host::oci::blob(&data, hex)).unwrap();
        serde_json::from_slice::<serde_json::Value>(&manifest).unwrap()["layers"].clone()
    };
    for line in names.lines().filter(|l| l.starts_with("localhost/pbox-build/")) {
        let (_, named) = line.split_once(' ').unwrap();
        assert_ne!(layers(named), layers(hex), "the last stage still named: {line}");
    }
    fs::write(record.join("9.copy"), r#"[["out","else"]]"#).unwrap();
    let (code, _, err) = run(&["build", "--replay", &first]);
    assert!(code != 0 && err.contains("copied again"), "a COPY's layer that differs: {err}");
    let (changed, cached) = build(&["--build-arg", "GREETING=bye"]);
    assert_eq!(cached, 0, "every step, each COPY's source stage changed");
    assert_eq!(pbox(&["run", &image]), want("bye"));
    drop(owned);
    for hex in [first, changed] {
        fs::remove_dir_all(data.join("builds").join(hex.strip_prefix("sha256:").unwrap())).unwrap();
    }
}

/// COPY --from reads its source's own tree, never the host's: a symlink
/// to /etc/passwd and one to ../../.. (past the root, the root), each
/// followed, from a stage and from an image built of the same, give the
/// source's /etc/passwd (busybox's), not the host's.
#[test]
fn a_copy_from_stays_in_its_source() {
    let tag = format!("localhost/pbox-test-links:{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("pbox-build-links-{}", std::process::id()));
    remove(&dir);
    let owned = Owned { envs: Vec::new(), image: tag.clone(), dir: dir.clone() };
    fs::create_dir_all(&dir).unwrap();
    let busybox = reference("busybox");
    let source = format!(
        "FROM {busybox} AS src\nRUN mkdir /out && ln -s /etc/passwd /out/pw && ln -s ../../.. /out/up # {}\n",
        std::process::id() // so no earlier build's step is a hit
    );
    fs::write(dir.join("Source"), &source).unwrap();
    pbox(&["build", "-t", &tag, "-f", dir.join("Source").to_str().unwrap(), dir.to_str().unwrap()]);
    let dockerfile = format!(
        "{source}FROM scratch\nCOPY --from=src /out/pw /out/up/etc/passwd /stage/\n\
        COPY --from={tag} /out/pw /out/up/etc/passwd /image/\nCOPY --from={busybox} /bin/busybox /bin/\n\
        ENTRYPOINT [\"/bin/busybox\", \"cat\", \"/stage/pw\", \"/stage/passwd\", \"/image/pw\", \"/image/passwd\"]\n"
    );
    fs::write(dir.join("Dockerfile"), dockerfile).unwrap();
    // The same name, now the image's: the COPY --from resolved it first.
    let built = pbox(&["build", "-t", &tag, dir.to_str().unwrap()]);
    let theirs = pbox(&["run", &busybox, "cat", "/etc/passwd"]);
    let host = fs::read_to_string("/etc/passwd").unwrap();
    assert_ne!(theirs, host);
    assert_eq!(pbox(&["run", &tag]), theirs.repeat(4), "the source's, not the host's");
    drop(owned);
    let data = picobox_host::store::data_dir();
    let _ =
        fs::remove_dir_all(data.join("builds").join(built.trim().strip_prefix("sha256:").unwrap()));
}

/// A COPY through the image's symlinks writes where they lead, as
/// docker's (Terminal-Bench 2's uv copied to `/bin/`, a link to `usr/bin`
/// in ubuntu:24.04): into a directory link, relative or absolute, and to
/// a file under one, `..` after one, a directory's contents into one, a
/// file onto a link to a file (written through it);
/// the links stay links.
#[test]
fn a_copy_through_a_symlink() {
    let image = format!("localhost/pbox-test-copy-link:{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("pbox-build-copy-link-{}", std::process::id()));
    remove(&dir);
    let owned = Owned { envs: Vec::new(), image: image.clone(), dir: dir.clone() };
    fs::create_dir_all(&dir).unwrap();
    let pid = std::process::id(); // so no earlier build's COPY is a hit
    fs::write(dir.join("f"), format!("f {pid}\n")).unwrap();
    fs::create_dir_all(dir.join("d")).unwrap();
    fs::write(dir.join("d/e"), "e\n").unwrap();
    let dockerfile = format!(
        "FROM {}\nRUN mkdir -p /real/sub && ln -s real /rel && ln -s /real/sub /abs && \
        echo old > /real/t && ln -s real/t /file\n\
        COPY f /rel/\nCOPY f /abs/g\nCOPY f /abs/../h\nCOPY d /abs\nCOPY f /file\n\
        ENTRYPOINT [\"sh\", \"-c\", \"cat /real/f /real/sub/g /real/h /real/sub/e /real/t; [ -L /rel ] && [ -L /abs ] && [ -L /file ] && echo links\"]\n",
        reference("busybox")
    );
    fs::write(dir.join("Dockerfile"), dockerfile).unwrap();
    pbox(&["build", "-t", &image, dir.to_str().unwrap()]);
    assert_eq!(pbox(&["run", &image]), format!("f {pid}\nf {pid}\nf {pid}\ne\nf {pid}\nlinks\n"));
    drop(owned);
}

/// A RUN that fails ends the build, its record kept, the journal of the
/// RUN's environment among it and named in the error: replayed, it runs the command that failed
/// again, its output the same.
#[test]
fn a_failing_run_keeps_its_journal() {
    let dir = std::env::temp_dir().join(format!("pbox-build-failing-{}", std::process::id()));
    remove(&dir);
    let owned = Owned { envs: Vec::new(), image: String::new(), dir: dir.clone() };
    fs::create_dir_all(&dir).unwrap();
    let said = format!("failing-{}", std::process::id());
    let dockerfile = format!("FROM {}\nRUN echo {said} && exit 3\n", reference("busybox"));
    fs::write(dir.join("Dockerfile"), dockerfile).unwrap();
    let pbox_bin = picobox_tests::pbox();
    let built = Command::new(pbox_bin).arg("build").arg(&dir).output().unwrap();
    assert!(!built.status.success());
    let err = String::from_utf8_lossy(&built.stderr);
    let kept = err.split("its journal: ").nth(1).expect("the journal named").trim();
    assert!(err.contains("line 2: RUN: exit code 3"), "{err}");
    let journal = pbox(&["journal", kept]);
    assert!(journal.contains(&format!("echo {said} && exit 3")), "{journal}");
    let ran_on = Path::new(kept).with_extension("manifest");
    assert!(ran_on.is_file(), "the image it ran on, for its replay after a gc");
    assert!(pbox(&["replay", kept]).contains(&said), "the replay runs it again");
    drop(owned);
    fs::remove_dir_all(Path::new(kept).parent().unwrap()).unwrap(); // the build's record
}

/// An image built from `steps` after `FROM busybox`, its name `test`'s;
/// forgotten when what owns it is dropped.
fn built(test: &str, steps: &str) -> (String, Owned) {
    let image = format!("localhost/pbox-test-{test}:{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("pbox-{test}-{}", std::process::id()));
    remove(&dir);
    let owned = Owned { envs: Vec::new(), image: image.clone(), dir: dir.clone() };
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("Dockerfile"), format!("FROM {}\n{steps}", reference("busybox"))).unwrap();
    pbox(&["build", "-t", &image, dir.to_str().unwrap()]);
    (image, owned)
}

/// `pbox run`'s exit code, output and errors.
fn run(args: &[&str]) -> (i32, String, String) {
    let ran = Command::new(picobox_tests::pbox()).args(args).output().unwrap();
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    (ran.status.code().unwrap(), text(ran.stdout), text(ran.stderr))
}

/// What prints a command's user: its uid, gid and HOME.
const IDS: &str = r#"ENTRYPOINT ["sh", "-c", "id -u; id -g; echo $HOME"]"#;

/// An image without USER runs as root, its HOME root's.
#[test]
fn no_user_is_root() {
    let (image, _owned) = built("no-user", &format!("{IDS}\n"));
    assert_eq!(run(&["run", &image]), (0, "0\n0\n/root\n".into(), String::new()));
}

/// USER as `uid:gid` with no passwd line: those ids, HOME `/`, as docker's.
#[test]
fn a_numeric_user_is_its_ids() {
    let (image, _owned) = built("numeric-user", &format!("USER 1000:1000\n{IDS}\n"));
    assert_eq!(run(&["run", &image]), (0, "1000\n1000\n/\n".into(), String::new()));
}

/// USER as a name: its uid, group and home from /etc/passwd, for a RUN
/// after it, the entrypoint and every `pbox exec` (`id -G` the primary
/// group alone: a known difference from Linux); an exec's `-u` names another (by name, or
/// by a uid /etc/passwd has), `name:group` a group from /etc/group, and
/// its HOME is that user's.
#[test]
fn a_named_user_has_its_home_and_group() {
    let users = "RUN echo 'alice:x:1001:1002::/home/alice:/bin/sh' >> /etc/passwd && \
        echo 'devs:x:1002:' >> /etc/group && echo 'extra:x:1003:alice' >> /etc/group\n";
    let steps = format!(
        "{users}USER alice\nRUN id -u > /tmp/built\n\
        ENTRYPOINT [\"sh\", \"-c\", \"cat /tmp/built; id -u; id -g; id -G; echo $HOME\"]\n"
    );
    let (image, mut owned) = built("named-user", &steps);
    let alice = "1001\n1001\n1002\n1002\n/home/alice\n";
    assert_eq!(run(&["run", &image]), (0, alice.into(), String::new()));
    let name = started(&image);
    owned.envs.push(name.clone());
    let exec = |user: &[&str], cmd: &str| {
        let args = [&["exec"], user, &[&name, "sh", "-c", cmd]].concat();
        run(&args).1
    };
    assert_eq!(exec(&[], "id -u; echo $HOME"), "1001\n/home/alice\n");
    assert_eq!(exec(&["-u", "root"], "id -u; id -g; echo $HOME"), "0\n0\n/root\n");
    assert_eq!(exec(&["--user", "alice:extra"], "id -u; id -g"), "1001\n1003\n");
    assert_eq!(exec(&["-u", "1001"], "id -g; echo $HOME"), "1002\n/home/alice\n");
    assert_eq!(exec(&["-u", "1000:1000"], "id -u; id -g; echo $HOME"), "1000\n1000\n/\n");
}

/// A user or group no file names fails, as docker's: `pbox run`'s start
/// with 125, an exec with 1, each saying docker's words.
#[test]
fn an_unknown_user_fails() {
    let (image, _owned) = built("unknown-user", "USER nosuch\nENTRYPOINT [\"true\"]\n");
    let said = "unable to find user nosuch: no matching entries in passwd file\n";
    assert_eq!(run(&["run", &image]), (125, String::new(), said.into()));
    let (fine, mut owned) = built("unknown-group", "ENTRYPOINT [\"true\"]\n");
    let name = started(&fine);
    owned.envs.push(name.clone());
    assert_eq!(run(&["exec", "-u", "nosuch", &name, "true"]), (1, String::new(), said.into()));
    let group = "unable to find group nosuch: no matching entries in group file\n";
    assert_eq!(
        run(&["exec", "-u", "root:nosuch", &name, "true"]),
        (1, String::new(), group.into())
    );
}

/// An image's ENV HOME is every user's, the image's and an exec's; an
/// exec's `-e HOME` is its own.
#[test]
fn an_image_s_home_is_every_user_s() {
    let steps = format!("USER 1000:1000\nENV HOME=/data\n{IDS}\n");
    let (image, mut owned) = built("image-home", &steps);
    assert_eq!(run(&["run", &image]), (0, "1000\n1000\n/data\n".into(), String::new()));
    let name = started(&image);
    owned.envs.push(name.clone());
    let home =
        |args: &[&str]| run(&[&["exec"], args, &[&name, "sh", "-c", "echo $HOME"]].concat()).1;
    assert_eq!(home(&["-u", "root"]), "/data\n");
    assert_eq!(home(&["-u", "root", "-e", "HOME=/mine"]), "/mine\n");
}

/// `pbox`'s output, once it has succeeded.
fn pbox(args: &[&str]) -> String {
    let (code, out, err) = run(args);
    assert_eq!(code, 0, "pbox {args:?}: {err}");
    out
}

/// The environment `pbox run -d` starts of `image`, ending with this
/// process (`--end-with`), so a test run killed leaves none.
fn started(image: &str) -> String {
    let id = std::process::id().to_string();
    let mut pbox = Command::new(picobox_tests::pbox());
    served(pbox.args(["run", "-d", "--end-with", &id, image]))
}

/// A command's large stdin leaves its server no bigger once it ends: what
/// held its messages, from the client and to the guest, goes with it
/// (they kept 8 MB's two 128 KiB buffers and more, 376 KiB). The server's
/// own memory: smaps' Anonymous but the guest's mapping, the one past 64
/// MiB; the guest's few frames in RAM's 4 KiB ends, mappings of their
/// own, count too (+120 KiB in all), the same every run.
#[test]
fn a_large_stdin_leaves_its_server_no_bigger() {
    let id = started(&reference("busybox"));
    pbox(&["exec", &id, "true"]);
    let listed = pbox(&["ps", "--json"]);
    let mut lines = listed.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap());
    let pid = lines.find(|e| e["name"] == id.as_str()).unwrap()["pid"].as_u64().unwrap();
    let own = || {
        let (mut kb, mut guest) = (0, false);
        for line in fs::read_to_string(format!("/proc/{pid}/smaps")).unwrap().lines() {
            // A mapping's first line: its range, in hex.
            let range = line.split_whitespace().next().and_then(|r| r.split_once('-'));
            if let Some((from, to)) = range {
                let size =
                    u64::from_str_radix(to, 16).unwrap() - u64::from_str_radix(from, 16).unwrap();
                guest = size > 64 << 20;
            }
            if let Some(n) = line.strip_prefix("Anonymous:").filter(|_| !guest) {
                kb += n.trim().trim_end_matches(" kB").parse::<u64>().unwrap();
            }
        }
        kb
    };
    let before = own();
    let mut exec = Command::new(picobox_tests::pbox());
    exec.args(["exec", "-i", &id, "sh", "-c", "cat > /dev/null"]);
    let mut child = exec.stdin(std::process::Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), &vec![0; 8_000_000]).unwrap();
    assert!(child.wait().unwrap().success());
    let after = own();
    pbox(&["stop", &id]);
    assert!(after < before + 192, "the server grew from {before} to {after} KiB");
}

/// Environments started with `served` and stopped leave no zombie behind:
/// a long-lived caller (the benchmarks, starting thousands) would fill its process
/// table with them otherwise.
#[test]
fn stopped_environments_leave_no_zombie() {
    let busybox = reference("busybox");
    for _ in 0..8 {
        let id = started(&busybox);
        pbox(&["stop", &id]);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while zombie_children() > 0 {
        assert!(std::time::Instant::now() < deadline, "{} zombies", zombie_children());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The servers `served` started are waited for by one thread, not a
/// thread each: the benchmarks, with thousands up, forked slowly with their stacks.
/// A thread is named as the one that started it (comm, cut to 15 bytes),
/// so the threads named as this test's are its own, the reaper perhaps
/// among them.
#[test]
fn servers_are_waited_for_by_one_thread() {
    let busybox = reference("busybox");
    let ids: Vec<String> = (0..8).map(|_| started(&busybox)).collect();
    let ours = fs::read_to_string("/proc/thread-self/comm").unwrap();
    let tasks = fs::read_dir("/proc/self/task").unwrap();
    let comms = tasks.filter_map(|t| fs::read_to_string(t.ok()?.path().join("comm")).ok());
    let named_as_ours = comms.filter(|comm| *comm == ours).count();
    for id in &ids {
        pbox(&["stop", id]);
    }
    assert!(named_as_ours <= 2, "{named_as_ours} threads of 8 servers");
}

/// How many of this process's children are zombies (/proc/<pid>/stat's
/// state, then its parent, after the name's closing parenthesis).
fn zombie_children() -> usize {
    zombies_of(std::process::id())
}

/// How many of process `pid`'s children are zombies.
fn zombies_of(pid: u32) -> usize {
    let us = pid.to_string();
    let stats = fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| fs::read_to_string(e.ok()?.path().join("stat")).ok());
    let fields = stats.filter_map(|stat| {
        let after = stat.rsplit_once(')')?.1.to_owned();
        let mut fields = after.split_whitespace().map(str::to_owned);
        Some((fields.next()?, fields.next()?))
    });
    fields.filter(|(state, parent)| state == "Z" && *parent == us).count()
}

/// The environments a test started, the image it named, and its scratch
/// directory: stopped, forgotten and removed when it ends, passed or
/// failed.
struct Owned {
    envs: Vec<String>,
    image: String,
    dir: PathBuf,
}

impl Drop for Owned {
    fn drop(&mut self) {
        let pbox = picobox_tests::pbox();
        for id in &self.envs {
            if !Command::new(pbox).args(["stop", id]).status().is_ok_and(|s| s.success()) {
                eprintln!("{id}: not stopped");
            }
        }
        let forgotten = match self.image.as_str() {
            "" => Ok(()), // named none
            image => picobox_host::oci::forget(&picobox_host::store::data_dir(), image),
        };
        if let Err(e) = forgotten {
            eprintln!("{}: not forgotten: {e}", self.image);
        }
        remove(&self.dir);
    }
}

/// Remove `dir`, its directories made writable first (a tree `pbox cp`
/// unpacked keeps their modes).
fn remove(dir: &Path) {
    if dir.exists() {
        let _ = Command::new("chmod").args(["-R", "u+w"]).arg(dir).status(); // in a drop: no panic
    }
    let _ = fs::remove_dir_all(dir);
}

/// The tree under `root`, a line a path in order: its path, type and mode,
/// then a file's contents' sha256 (`= <path>` for a later name of an
/// inode, the first name it had in this order) or a symlink's target;
/// anything else (a fifo, a device) its type alone.
fn described(root: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    let mut first: HashMap<u64, String> = HashMap::new();
    let mut paths = vec![root.to_owned()];
    while let Some(path) = paths.pop() {
        let name = path.strip_prefix(root).unwrap().to_str().unwrap().to_owned();
        let meta = fs::symlink_metadata(&path).unwrap();
        let mode = format!("{:o}", meta.mode() & 0o7777);
        let line = if meta.is_dir() {
            let mut children: Vec<_> =
                fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()).collect();
            children.sort_by(|a, b| b.cmp(a)); // popped in order
            paths.extend(children);
            format!("{name} dir {mode}")
        } else if meta.is_symlink() {
            format!("{name} symlink -> {}", fs::read_link(&path).unwrap().display())
        } else if !meta.is_file() {
            format!("{name} {:?} {mode}", meta.file_type())
        } else if let Some(earlier) = first.get(&meta.ino()) {
            format!("{name} file {mode} = {earlier}")
        } else {
            first.insert(meta.ino(), name.clone());
            let data = fs::read(&path).unwrap();
            format!("{name} file {mode} {}", picobox_host::oci::sha256(&data))
        };
        lines.push(line);
    }
    lines
}
