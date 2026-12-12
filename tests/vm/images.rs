//! Real images in the VM, beyond containers.json's cases: busybox's files
//! and links, layers merged in the kernel, two runs the same, the streams
//! apart, the CPU glibc sees, and the store keeping a pinned digest.

use host::{Exit, Mmap};
use kernook_image::{Image, merge, root};
use kernook_tests::{Captured, boot, image, reference, vm, vm_log};

fn busybox() -> &'static [Mmap] {
    image(&reference("busybox"))
}

/// busybox's applets are hard links to it: one inode, as many links as
/// names in the image, and a write through one name shows through another.
#[test]
fn busybox_hard_links() {
    let img = Image::new(&busybox()[0]); // its one layer, the lowest
    let bin = img.child(&img.root(), b"bin").unwrap();
    let ino = img.child(&bin, b"busybox").unwrap().ino;
    let names = img.children(&bin).filter(|e| e.ino == ino).count();
    let out = vm(busybox(), &["stat", "-c", "%i %h", "/bin/busybox", "/bin/sh"]);
    let line = format!("{} {names}\n", ino + 1);
    assert_eq!(out.output, line.repeat(2));
    // Unlink one name, then overwrite busybox through another, from a copy
    // of it (a running program can't be written: ETXTBSY).
    let script = "rm /bin/ls; stat -c %h /bin/sh; cp /bin/busybox /tmp/busybox; \
                  exec /tmp/busybox sh -c 'echo x > /bin/cat; read l < /bin/sh; echo $l'";
    let out = vm(busybox(), &["sh", "-c", script]);
    assert_eq!(out.output, format!("{}\nx\n", names - 1));
}

/// The kernel's file system over layers, as busybox's applets see it:
/// whiteouts, opaque and implied directories, a file over a directory
/// and a directory over a file, hard links in two layers at the same
/// entry index. A lookup in a directory not read yet (`fs::child`) finds
/// what the full read (`fs::entries`) would, before and after it; the
/// full read keeps the nodes lookups made; and inode numbers are unique
/// across layers.
#[test]
fn layers_in_the_kernel() {
    use kernook_tests::{Content::*, layer_of};
    let (_, paths) = host::store::image(&host::store::data_dir(), &reference("busybox")).unwrap();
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
    let layers = [Mmap::layer(&paths[0]).unwrap(), l1, l2, l3, Mmap::layer(&paths[1]).unwrap()];
    // Queries that look names up in /m before it is listed, and again after.
    let queries = "stat -c '%h %a %n' /m /m/t /m/d; \
        for p in d/b o/old w/old f/old gone; do [ -e /m/$p ] && echo $p shows; done; \
        cat /m/p1 /m/q1 /m/w/new /m/f/new /m/g; echo; ls /m/d /m/o /m/t /m/w";
    let script = format!(
        "{queries}; echo ==; exec 3>>/m/x; cat /m/h1; echo; [ -e /m/d/new ] || touch /m/d/new; \
         ls -R /m; echo more >&3; cat /m/x; echo hh >> /m/h1; cat /m/h2; \
         stat -c %i /m/h1 /m/h2 | uniq | wc -l; rm /m/d/a; [ -e /m/d/a ] || echo removed; \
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
    assert_eq!(parts[0], queried("a\nc\n"), "before /m is listed");
    let listed = "h\n/m:\nd\nf\ng\nh1\nh2\no\np1\np2\nq1\nq2\nt\nw\nx\n\n\
        /m/d:\na\nc\nnew\nsub\n\n/m/d/sub:\nx\n\n/m/f:\nnew\n\n/m/o:\nnew\n\n\
        /m/t:\nnew\nold\n\n/m/w:\nnew\nxmore\nhhh\n1\nremoved\n";
    assert_eq!(parts[1], listed, "listed");
    assert_eq!(parts[2], queried("c\nnew\n"), "after /m is listed");
    assert_eq!(parts[3], "", "inode numbers repeat");
}

/// File-reading applets see the image.
#[test]
fn busybox_files() {
    let layers: Vec<Image> = busybox().iter().map(|l| Image::new(l)).collect();
    // The image's top directories, and /proc, which the kernel adds.
    let mut names = Vec::new();
    merge(&layers, &root(&layers).sources, |name, _| {
        names.push(String::from_utf8(name.to_vec()).unwrap() + "\n")
    });
    names.push("proc\n".into());
    names.sort();
    assert_eq!(vm(busybox(), &["ls", "/"]).output, names.concat());

    let img = layers[0];
    let etc = img.child(&img.root(), b"etc").unwrap();
    let passwd = img.data(&img.child(&etc, b"passwd").unwrap());
    let cat = vm(busybox(), &["cat", "/etc/passwd"]);
    assert_eq!((cat.output.as_bytes(), cat.exit), (passwd, Exit::Code(0)));
}

/// The design's first promise: a program run twice runs the same, though
/// everything that makes two runs differ under Linux is in it (on the host,
/// every line of the script's output differs between two runs). Each run
/// is also replayed from its journal (`vm_log`).
#[test]
fn two_runs_are_the_same() {
    let python = image(&reference("python"));
    let script = include_str!("nondeterminism.py");
    let env = [&format!("PATH={}", host::store::DEFAULT_PATH)[..]];
    let run = || vm_log(python, &["python3", "-"], &env, "/", Some(script.as_bytes())).0;
    let first = run();
    assert_eq!(first.exit, Exit::Code(0), "{}", first.output);
    assert_eq!(first.output.lines().count(), 6, "{}", first.output);
    assert_eq!(run(), first);
}

/// fd 1 and fd 2 reach the host apart, as `docker run` keeps them.
#[test]
fn stdout_and_stderr_apart() {
    let cmd = ["sh", "-c", "echo out; echo err >&2"];
    let mut vm = boot(busybox(), &cmd, &["PATH=/bin"], "/", false);
    let mut host = Captured::default();
    assert_eq!(vm.run(&mut host).unwrap(), Exit::Code(0));
    assert_eq!((&host.output[..], &host.errors[..]), (&b"out\n"[..], &b"err\n"[..]));
}

/// glibc chooses its string functions (AVX2's and ERMS's, not AVX-512's)
/// and its copy thresholds by what it reads of the CPU, all of it from the
/// pinned CPUID (vmm's arch.rs), whatever the host: so a run takes the same
/// paths everywhere.
#[test]
fn glibc_sees_the_pinned_cpu() {
    let ld_so = ["/lib64/ld-linux-x86-64.so.2", "--list-diagnostics"];
    let out = vm(image(&reference("ubuntu")), &ld_so);
    // Its view of the CPU: the features it uses ("active"; not the raw
    // CPUID, which programs.rs checks, or those it doesn't), its
    // preferences, and the caches.
    let seen: Vec<&str> = (out.output.lines())
        .filter_map(|l| l.strip_prefix("x86.cpu_features."))
        .filter(|l| !l.contains("].cpuid[") && !(l.contains("].active[") && l.ends_with("=0x0")))
        .collect();
    assert_eq!(seen.join("\n"), GLIBC_CPU_FEATURES);
}

const GLIBC_CPU_FEATURES: &str = "\
basic.kind=0x1\n\
basic.max_cpuid=0xd\n\
basic.family=0x6\n\
basic.model=0x3f\n\
basic.stepping=0x2\n\
features[0x0].active[0x2]=0x3ed83203\n\
features[0x0].active[0x3]=0x7888110\n\
features[0x1].active[0x1]=0x328\n\
features[0x2].active[0x2]=0x21\n\
features[0x2].active[0x3]=0x8000000\n\
features[0x3].active[0x0]=0x1\n\
preferred.Fast_Rep_String=0x1\n\
preferred.Fast_Copy_Backward=0x0\n\
preferred.Slow_BSF=0x0\n\
preferred.Fast_Unaligned_Load=0x1\n\
preferred.Prefer_PMINUB_for_stringop=0x1\n\
preferred.Fast_Unaligned_Copy=0x1\n\
preferred.I586=0x1\n\
preferred.I686=0x1\n\
preferred.Slow_SSE4_2=0x0\n\
preferred.AVX_Fast_Unaligned_Load=0x1\n\
preferred.Prefer_MAP_32BIT_EXEC=0x0\n\
preferred.Prefer_No_VZEROUPPER=0x0\n\
preferred.Prefer_ERMS=0x0\n\
preferred.Prefer_No_AVX512=0x1\n\
preferred.MathVec_Prefer_No_AVX512=0x0\n\
preferred.Prefer_FSRM=0x0\n\
preferred.Avoid_Short_Distance_REP_MOVSB=0x0\n\
isa_1=0x7\n\
xsave_state_size=0x380\n\
xsave_state_full_size=0x380\n\
data_cache_size=0x8000\n\
shared_cache_size=0x1900000\n\
non_temporal_threshold=0x12c0000\n\
rep_movsb_threshold=0x2000\n\
rep_movsb_stop_threshold=0x12c0000\n\
rep_stosb_threshold=0x800\n\
level1_icache_size=0x8000\n\
level1_icache_linesize=0x40\n\
level1_dcache_size=0x8000\n\
level1_dcache_assoc=0x8\n\
level1_dcache_linesize=0x40\n\
level2_cache_size=0x40000\n\
level2_cache_assoc=0x8\n\
level2_cache_linesize=0x40\n\
level3_cache_size=0x1900000\n\
level3_cache_assoc=0x14\n\
level3_cache_linesize=0x40\n\
level4_cache_size=0xffffffffffffffff\n\
cachesize_non_temporal_divisor=0x8";

/// Manifests are kept as the registry serves them: an image pinned by its
/// digest is stored under that digest, and its config reads back.
#[test]
fn pinned_digest_is_kept() {
    let pinned = reference("busybox");
    let data = host::store::data_dir();
    let (hex, _) = host::store::image(&data, &pinned).unwrap();
    assert_eq!(Some(&hex[..]), pinned.split_once("@sha256:").map(|(_, d)| d));
    assert!(host::store::config(&data, &hex).is_ok());
}
