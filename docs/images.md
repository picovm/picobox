# Images

An OCI image (layers of tarballs) is pulled once and each of its layers
converted to our own format, once whatever images share it, and the
layers merged once into the image's metadata; a VM maps an image's layers
and its metadata privately, each from a 2 MiB boundary, into guest memory after its
RAM, and the kernel reads the metadata for the tree (names, modes,
sizes) and the layers for files' data: no unpacking per run, and VMs share one copy of
a layer in the host's page cache, whatever image they run.

## How images work

`nook pull` fetches an image from its registry into the data directory,
`~/.local/share/kernook` (`store::data_dir`, the same whatever
directory `nook` runs in), and converts its layers to our format there.
The registry's files (manifests, configs, and layers, as served and named
by their digest) are kept in `oci/`: `blobs/sha256/`
as an OCI image layout has them, and `names`, a line per reference: the
reference in full, a space, and its manifest's digest (our own format, not
an OCI layout's index.json, which a run's lookup had to search as text);
our layers are one per layer blob, and a layer's blob is kept once it
is converted (blobs are kept until done, so that
`LAYER`'s bump converts from them; from 2026-11-13 until
then they had been removed, which took the host's free disk from 102 to
172 GB, and a layer converted in that time has no blob: it is pulled,
or for an image built here loaded, again). A layer counts as here, for
a pull, if either is (`store::here`): a pull fetches only what neither
has. A run of an image a layer of which has neither fails, saying to
pull it again; a bump of `META` costs nothing more,
as metadata is made from our layers. Our layers are kept in a directory
per version, `layers/<LAYER>/`, and the metadata, one per image (per
manifest), with our layer over every image, in one per `LAYER` and
`META`, `meta/<LAYER>.<META>/`, so a format bump's files are made on first
use and the old ones are left until `nook gc` (below) removes their
directories: the kernel's layer over the image's, with /proc's files, took `META` from 14 to 16 (15 its branch's first form, whose files this host's store keeps), folding our two layers into one, 16 to 17, and /proc's names out of our layer, 18 to 20 (19 its branch's first form), /dev/tty, 20 to 21 (f629a609), and /proc's constant files into our layer, 21 to 22 (f7744f08), and each file from a 2 MiB boundary, 27 to 28, layers' bytes unchanged each time, so each image's metadata is rebuilt on its first run and no layer is converted again; inode 0 made an empty record, so an inode's number is its place (2026-11-14), took `LAYER` from 13 to 14 and `META` from 29 to 30, every layer converted again (before the evaluation's images were). The layout is in
`store.rs`'s module comment; live environments' sockets and logs go in
`run/` beside it (`running.md`).

`store.rs` pulls and resolves references with its own client (HTTPS
with `ureq`, sha256 with `ring`), for Docker Hub, where most images the
benchmarks use are, GitHub's (`ghcr.io`, which has AppWorld's), and
registries that let anyone pull without a token (Microsoft's,
`mcr.microsoft.com`, which has Playwright's). It
reads a reference as docker does (`busybox` is
`docker.io/library/busybox:latest`; a first part with a `.` or `:`, or
`localhost`, is a registry; a tag follows the last `:` after the last
`/`), takes a pull token from Docker Hub (or an anonymous one from GitHub), and fetches the linux/amd64 manifest (from a multi-platform index), stored as
served so that its digest is the registry's. Then it fetches the config
and the layers it names that aren't there yet, at once, each checked
against its digest as it streams in. Every file is written aside and
renamed into place, so pulls at once (every `nook` shares the store) see
whole files; `names`, which every pull (and `nook rmi`) changes, is changed
under a lock held for that alone, and for `nook rmi` (readers need none). Docker, the
tests' and the benchmarks' reference, reads no layout: it pulls each image from
its registry by digest (`runtimes::pull`). An image built locally goes
into the store with no import of ours: `docker save --platform
linux/amd64 <image>` writes it as a layout of its own (a tar, its one
manifest the image's; its layers gzip, or tars, `rootfs.diff.tar`, for
an image docker built, which conversion reads as they are), which
`store::load` (`nook load <image>`, on its stdin, as `docker load`)
reads as a stream, its blobs not here written into the store's as they
come, each checked against its digest as a pull's are (a stream cut
short ends in a short entry, not an error), and its manifest named as a
pull names it, once all it names is here (the
kernel benchmarks' images, the benchmarks' `from_docker`, and the
Harbor environment's builds); nothing is unpacked on the way. Its
manifest is checked where it is read, as a pull's is (`store::digest`):
one without layers, a config, or a descriptor's digest (a `docker save`
whose `manifests[0]` is an index, as containerd's image store writes)
fails `nook load` with a message. Other registries, and logins to
them, wait until a benchmark needs them.

Docker Hub limits anonymous pulls (429s in a SWE-bench run); a login
lifts that. The token is asked for with the login `docker login` saves
in `~/.docker/config.json` (`store::docker_hub_login`), if it is there:
its `auths` entry for `https://index.docker.io/v1/`, whose `auth` is
base64 `user:token` (with a Docker Hub access token), sent as is as basic
auth. Without docker, write that file by hand:
`{"auths": {"https://index.docker.io/v1/": {"auth": "<base64 of user:token>"}}}`
(`printf user:token | base64 -w0`). A login kept by a credential helper
(`credsStore`, `credHelpers`), or saved by `podman login` (in its own
`auth.json`), isn't read: the pull is anonymous. One Docker Hub rejects (revoked, expired)
fails the pull with Docker Hub's 401: log in again, or remove it.
`nook` never logs or stores the login.

Conversion (`import.rs`) reads a layer's tar, streaming, into a
`Builder` (`builder.rs`), which writes the format, keeping its whiteouts
and opaque directories in its tree; every image gets one more layer,
ours, written once for all, over the image's: the kernel's /dev
(null, zero, random, urandom, ptmx, and tty as character devices, an empty
`pts`, `shm`, and the
links into /proc/self/fd) and /proc (`cpuinfo`, `version`, and an
empty `self`; the kernel answers every other name there as it is looked
up: `files.md`), both opaque, so an image's names there are hidden, as
docker's mounts hide them; and docker's `/etc/hosts` and
`/etc/resolv.conf` (`network.md`), in place of the image's
(`import::ours`, kept under `META`'s version too, as only metadata
reads its records). An image's own
devices (and FIFOs) aren't converted. The VMM never parses a layer, nor metadata. The format (`kernook-image/src/lib.rs`, which describes its bytes)
is the contract between converter and kernel, which are one build, so it
has no magic or version. Every file starts on a page boundary and has
its pages to itself (zeros after it), so its pages map straight into
programs (+3 to 6% of an image:
python:3-slim 117 to 124 MiB, a SWE-bench image 2.79 to 2.86 GiB). A
layer's tree is metadata, in the image's metadata's format (below), with
what only layers have: whiteouts (an inode of mode 0), and a
directory's flags (opaque, implied) as bits above a mode's; so the host
reads layers as the kernel reads the metadata, in place, with one reader.
The tree comes last, from a page boundary, so the writer can stream data
as the layer is read and add the tree once it is final; where it starts
is a `u64` at the layer's start, written last (the first file's data is
from the first page boundary).

`store::layers` converts an image's layers at once, a thread each, each
under an flock on its layer's blob, checking again once it holds it
whether another converted it meanwhile: runs at once of an image not
yet converted (trials of a new image) convert each layer once.
Once an image's layers are converted, `store::layers` merges them into
its metadata (`kernook_image::write_meta`, `merge.rs`), cached beside the
layers by the manifest's digest (and `LAYER`), so every way an image
comes in (a pull, a build loaded by `nook load`) gets
its metadata before its first run; the importer's tests check the metadata
against the merge. A cached metadata file points into its layers' files, so it
holds as long as converting a layer again gives the same bytes (it does:
the importer's tests convert one twice). The merge is the OCI image
spec's (`kernook_image::merge`): a name is the newest layer's, a
whiteout hides it in the layers below, and a directory's entries are
those of every layer down to one that hides what is below (an opaque
directory, or one made again after a whiteout). A directory a layer only
implies, holding entries of its own under it, keeps an older layer's
metadata, so a layer adding to /tmp leaves it 1777. A hard link to
an older layer's file fails the conversion (docker writes none: its layers'
links are within the layer). The metadata is the merged tree, breadth
first, with no whiteouts or flags, in the format
`kernook-image/src/meta.rs` describes, which the kernel reads where it
is mapped, each part a slice of `repr(C)` structs cast from the bytes,
no field decoded: directory entries (dentries, `meta::Dentry`) apart
from inodes, a dentry 16 bytes (a page holds 256,
2026-11-14), its name's first eight bytes as a number (`key`), then
one word of the name's place in the names (24 bits: no image's names
table has come near 16 MiB, the store's largest 1.71 MB) and its length
(8 bits, so a search reads no name of up to eight bytes), then one of
its inode's place in the inodes (28 bits) and its type (the top 4, so a
listing reads no inode; `Dentry::ino`, `ty`, `name_len` unpack them),
and an
inode (32 bytes) its `Stat` (24 bytes, the one the kernel's inodes keep):
its mode, uid, and gid as a place in the
metadata's table of each distinct (mode, uid, gid) (12 bytes each,
after the inodes; an image has 13 to 27), link count, mtime (in ns, as the kernel keeps it: tar's
seconds multiplied at import), and size; then where the data is (a device's
number, `st_rdev`), and a directory's one parent (`parent`, for a later change's
variant C, which kept no node to hold it: rejected; 0,
no inode, for anything else, whose parent is the name it was found by:
`files.md`); so a hard
link is two dentries of one inode, its link count the names that show of
it (one a newer layer whites out is gone from it); an image past the
metadata's `u32` counts and offsets fails its import (none has come near);
and the names (and symlinks' targets) each stored once. A directory's
children are contiguous and in order of name (each dentry holds its
name's first eight bytes, `key`), so the kernel finds one name by binary
search, comparing those before the name, and lists a directory in the
same order everywhere (`files.md`); a directory's link count is counted
(2 and one per subdirectory), so `stat` of one needs no listing; a
file's data is where it is in its layer, by its first page counted from
the first layer's start (the layers are one after another, each from a
2 MiB boundary of guest memory, where the VMM maps it, and the metadata
after them, so a layer's place is the sum of the files before it, each
rounded up to 2 MiB); and a name's inode number is its inode's place
(a hard link's two names one inode), inode 0 an empty record that
nothing names, as 0 is no inode (glibc's readdir skips it), and the root
inode 1 (`meta::ROOT`), in a layer's tree as in an image's metadata. The layers are merged at
import, once, so the kernel reads one tree however many layers an image
has: its layers add nothing to git's or
startup's cost (the measurements), and its inode numbers are small and
stable.

The image's config (entrypoint, command, environment, working directory,
and creation time) is read on the host by `store::config` and passed in
the boot block; the kernel never sees it.

`nook gc` (`store::gc`) marks what the names reach at the current
versions (each named manifest, its config and layers as pulled, our
layers of them, its metadata, and our layer) and sweeps the rest of
`oci/`, `layers/`, and `meta/`: older versions' directories, what no
name reaches, and the files a killed write left beside their place
(`.tmp<pid>-<n>`, of a process gone; a live writer's stays), and a store's
files from before the version directories (`layers/<hex>.<v>`). It holds
the names' lock, so nothing it takes is named meanwhile (a pull at once
fetches again, a load fails, to be run again); an older version's
directory goes whole, so a run of an older build (another worktree's)
converting into it then fails, and its later runs convert again. `nook gc --dry-run` prints what would go, and its
size on disk, removing nothing. Nothing is deleted on its own. `nook rmi` (`store::untag`), by which
the Harbor environment removes an image it built for a
trial, removes the name, as `docker rmi`, and the image only once no
other name has it (a trial's build of a task had taken the same image's
other name with it, by its digest): its manifest and our metadata of it,
and its config and layers, as pulled and as converted, that no other
manifest there names (images share layers; a VM running one keeps its
mapping: the file is gone, not its pages; a run opening it at that very
moment fails). Each file it removes is named on stderr, as gc names
its, since every agent's test tiers and Harbor runs share the store; a
count of a version directory while a conversion runs includes its
`.tmp`. All of it is under the names' lock, the name and the
files at once: a pull naming the same manifest in between once lost its
name and blobs. A pull names its manifest under the same lock, and only
once all it names is here, else it fetches again: a layer it found here
may have been removed since. A journal of a run on an image whose layers
are gone (removed, or of an older `LAYER`) replays only once the image is
pulled (or loaded) again.

## Design notes

The store, leaner (old versions' files deleted, `docker save` loaded
as a stream; both built): an earlier design.
