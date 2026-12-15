//! Our layer over every image: the files each image gets in place of its
//! own (`layer`), kept once a pbox build's init (`file`).

use crate::builder::{Changeset, Kind, LayerBuilder, Node};
use picobox_abi::image::{DEV_NULL, DEV_PTMX, DEV_RANDOM, DEV_TTY, DEV_URANDOM, DEV_ZERO};
use picobox_runtime::store::{layer_path, meta_path, ours_path};
use picobox_runtime::{INIT, ImageFile};
use std::error::Error;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

/// Our layer over every image (`layer`), mapped, written unless
/// already there: kept under the store's `META`, so a change to it makes
/// the metadata again, and no image's layer is converted again for it.
pub fn file(data: &Path) -> Result<ImageFile, Box<dyn Error>> {
    let path = ours_path(data);
    fs::create_dir_all(layer_path(data, ""))?;
    fs::create_dir_all(meta_path(data, ""))?;
    if !path.exists() {
        crate::convert(&path, |f| Ok(layer(f)?))?;
    }
    Ok(ImageFile::open(&path)?)
}

/// The paths our layer puts over every image's own, but the directories
/// it only implies (`sys`, `etc`, ...), which keep the image's other files.
pub(crate) fn paths() -> io::Result<Vec<String>> {
    let changeset = layer(io::sink())?;
    let implied = |node: &Node| matches!(node.kind, Kind::Dir { implied: true, .. });
    Ok(changeset.into_iter().filter(|(_, node)| !implied(node)).map(|(path, _)| path).collect())
}

/// INIT's file in our layer, zeros after it: one length whatever its bytes,
/// so our layer's changeset, and so every image's metadata, stay the same as
/// init changes, and only our layer's blocks are kept per init (by
/// picobox-runtime's `INIT_DIGEST`).
pub(crate) const INIT_ROOM: usize = 32 << 10;
const _: () = assert!(
    INIT.len() <= INIT_ROOM,
    "init outgrew INIT_ROOM: raise INIT_ROOM, and bump picobox-runtime's META (every image's metadata changes)"
);

/// The files every image gets, in place of its own, and their modes.
const ETC: [(&str, &[u8], u32); 14] = [
    // The guest's hostname (uname's) at its own address, as docker names a
    // container's: sudo warns "unable to resolve host" without it.
    ("etc/hosts", b"127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n172.17.0.2\tpicobox\n", 0o644),
    ("etc/resolv.conf", b"nameserver 8.8.8.8\nnameserver 8.8.4.4\n", 0o644),
    // CPU 0, its name (xfce4-about's System tab shows "(null)" without),
    // and of its flags only SSE3's ("pni"), without which Debian's chromium
    // launcher won't start.
    ("proc/cpuinfo", b"processor\t: 0\nmodel name\t: Picobox virtual CPU\nflags\t\t: pni\n\n", 0o444),
    // uname's release and version (the kernel's data/uname.bin: a test
    // checks they agree); LibreOffice's launcher takes /proc for not
    // mounted without it.
    ("proc/version", b"Linux version 6.8.0 #1 SMP Picobox\n", 0o444),
    // The system's counters as Linux writes them, fixed: CPU 0 and no time
    // used, booted at the earliest boot time (docs/time.md), one process so
    // far. xfce4-about's libgtop aborts without it.
    ("proc/stat", b"cpu  0 0 0 0 0 0 0 0 0 0\ncpu0 0 0 0 0 0 0 0 0 0 0\nintr 0\nctxt 0\n\
        btime 1767225600\nprocesses 1\nprocs_running 1\nprocs_blocked 0\n", 0o444),
    // The one CPU, as sysfs lists it: lscpu fails without possible.
    ("sys/devices/system/cpu/possible", b"0\n", 0o444),
    ("sys/devices/system/cpu/present", b"0\n", 0o444),
    ("sys/devices/system/cpu/online", b"0\n", 0o444),
    // The kernel's two network devices (pseudo.rs's netlink dumps,
    // `LINKS`), their counters netlink's, as Linux writes them; ifconfig
    // and netstat -i list devices from it.
    ("proc/net/dev", b"\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:   57090     648    0    0    0     0          0         0    57090     648    0    0    0     0       0          0
  eth0:3163698725  293441    0    0    0     0          0         0 10271680  150703    0    0    0     0       0          0
", 0o444),
    // A container's routes on Docker's network, its gateway 172.17.0.1
    // (route -n, netstat -rn, Wine's ipconfig), as Linux writes them but
    // each line's padding to 127 characters.
    ("proc/net/route", b"\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t010011AC\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
", 0o444),
    // The kernel's ceiling on tids, Linux's PID_MAX_LIMIT (task.rs's
    // `PID_MAX`): Trinity checks its children's pids against it.
    ("proc/sys/kernel/pid_max", b"4194304\n", 0o444),
    // The file systems the mount table names, and docker's usual overlay
    // and ext4 (its list is the host's): psutil's disk_partitions fails
    // without it.
    ("proc/filesystems", b"nodev\tsysfs\nnodev\ttmpfs\nnodev\tproc\nnodev\tcgroup2\n\
        nodev\tdevpts\nnodev\tmqueue\nnodev\toverlay\n\text4\n", 0o444),
    // The kernel's one file system at / (named overlay, as docker's root;
    // busybox's df hides one named rootfs), and /proc, /dev, /dev/pts, and
    // /dev/shm, as docker mounts them: psutil's disk_partitions reads it,
    // mount and findmnt without mountinfo.
    ("proc/mounts", b"overlay / tmpfs rw 0 0\nproc /proc proc rw,nosuid,nodev,noexec 0 0\n\
        tmpfs /dev tmpfs rw,nosuid 0 0\ndevpts /dev/pts devpts rw,nosuid,noexec 0 0\n\
        shm /dev/shm tmpfs rw,nosuid,nodev,noexec 0 0\n", 0o444),
    // The same, each on device 0:1 (st_dev is 1 everywhere): df reads only
    // it, failing without; mount and findmnt it first.
    ("proc/mountinfo", b"1 0 0:1 / / rw - tmpfs overlay rw\n\
        2 1 0:1 / /proc rw,nosuid,nodev,noexec - proc proc rw\n\
        3 1 0:1 / /dev rw,nosuid - tmpfs tmpfs rw\n\
        4 3 0:1 / /dev/pts rw,nosuid,noexec - devpts devpts rw\n\
        5 3 0:1 / /dev/shm rw,nosuid,nodev,noexec - tmpfs shm rw\n", 0o444),
];

/// The kernel's devices, by their numbers.
const DEVICES: [(&str, u32); 6] = [
    ("dev/null", DEV_NULL),
    ("dev/zero", DEV_ZERO),
    ("dev/random", DEV_RANDOM),
    ("dev/urandom", DEV_URANDOM),
    ("dev/ptmx", DEV_PTMX),
    ("dev/tty", DEV_TTY),
];

/// Links into /proc/self/fd: bash's `<(...)` hands a pipe on as /dev/fd/N.
const FD_LINKS: [(&str, &str); 4] = [
    ("dev/fd", "/proc/self/fd"),
    ("dev/stdin", "/proc/self/fd/0"),
    ("dev/stdout", "/proc/self/fd/1"),
    ("dev/stderr", "/proc/self/fd/2"),
];

/// Write `out` the blocks of our layer, which every image gets over its
/// own, and return its changeset:
/// - the kernel's /dev and /proc, both opaque, as docker mounts its own
///   over an image's: /dev's devices (`DEVICES`), /dev/shm (glibc's POSIX
///   semaphores: Python's multiprocessing), the links into /proc/self/fd,
///   and /proc's constant files (`ETC`; the kernel answers the rest);
/// - docker's /etc/hosts and /etc/resolv.conf (`ETC`), as docker writes
///   them into every container: localhost and the hostname resolve, and
///   names go to docker's fallback resolvers, Google's, which are public,
///   so the VMM's policy needs no exception for them;
/// - sysfs's lists of CPUs (`ETC`), beside what an image has under /sys;
/// - our init, /pbox-init (`INIT`, padded to `INIT_ROOM`), which the
///   kernel boots, hiding an image's own.
fn layer(out: impl Write) -> io::Result<Changeset> {
    let mut builder = LayerBuilder::new(BufWriter::new(out))?;
    let opaque = Node::new(Kind::Dir { opaque: true, implied: false }, 0o755);
    builder.insert("dev", opaque.clone());
    for (path, number) in DEVICES {
        builder.insert(path, Node::new(Kind::Device(number), 0o666));
    }
    builder.insert("dev/shm", Node::dir(0o1777));
    builder.insert("dev/pts", Node::dir(0o755)); // pseudo-terminals' (pty.rs)
    for (path, target) in FD_LINKS {
        builder.insert(path, Node::new(Kind::Symlink(target.into()), 0o777));
    }
    builder.insert("proc", Node { mode: 0o555, ..opaque });
    builder.insert("proc/net", Node::dir(0o555));
    builder.insert("proc/sys", Node::dir(0o555));
    builder.insert("proc/sys/kernel", Node::dir(0o555));
    for (path, data, mode) in ETC {
        let kind = builder.file(data)?;
        builder.insert(path, Node::new(kind, mode));
    }
    let zeros = io::repeat(0).take((INIT_ROOM - INIT.len()) as u64);
    let kind = builder.file(INIT.chain(zeros))?;
    builder.insert(picobox_abi::image::INIT_NAME, Node::new(kind, 0o555));
    builder.finish()
}
