# Images

An OCI image (layers of tarballs) is pulled once and each of its layers
converted, once whatever images share it, into its blocks (its files'
data, each page-aligned) and its changeset (its paths and what each is,
in JSON); the changesets are merged once into the image's metadata, the
binary form the kernel reads in place. A VM maps an image's metadata and
its blocks privately into guest memory at fixed bases (`META`, `LAYERS`),
each layer's blocks from a 2 MiB boundary, and the kernel reads the metadata for names, modes, and sizes, and
the blocks for files' data: no unpacking per run, and VMs share one copy
of a layer's blocks in the host's page cache, whatever image they run.

## How images work

`pbox pull` fetches an image from its registry into the data directory,
`~/.local/share/picobox` (`store::data_dir`, the same whatever
directory `pbox` runs in; `PBOX_DATA` moves it, which the tests use),
and converts its layers to our format there.
The registry's files (manifests, configs, and layers, as served and named
by their digest) are kept in `oci/`: `blobs/sha256/`
as an OCI image layout has them, and `names`, a line per reference: the
reference in full, a space, and its manifest's digest (our own format, not
an OCI layout's index.json, which a run's lookup had to search as text);
our layers (blocks and changeset) are one per layer blob. A pull and a
load convert each layer as they read it (`oci::store_blob`), its bytes
through the digest check and the converter together, and keep its blob
only if the converter refuses it (one write an image, not two; a
SWE-bench image's store 2.60 GiB, not 3.56). A stream's media type is
in a manifest that may come after it (`docker save` writes the blobs
first), so a blob is taken for a layer by its look, gzip or a tar's
`ustar`; one of another look (a pre-POSIX tar; a zstd layer, which
fails there) is kept as a blob and converted, as its media type says,
by `store::layers`: a pulled image's at its pull, a loaded image's
(docker's empty layer, 1024 zero bytes, among them) at its first run,
which has `pbox-images local` convert it (running.md). A pulled or loaded blob
is written aside as it is read and removed once the layer is converted,
so it seldom reaches the disk (writeback is cancelled). A layer `pbox
image` or `pbox build` makes (below) is kept the same way: its tar is
written aside whole, hashed, converted (`oci::store_tar`), and removed
(one form of a layer in the store; a built layer was kept as both,
3.40 GiB of tars for Polyglot's 213 builds). A tar the converter
refuses fails its step at once (the build's error names the RUN or COPY
line), kept for nothing: it is ours, from a dump or the context, not a
registry's. So a `CHANGESET`
bump means pulling, or for an image built here loading, every image
again (a blob is kept only when a layer can't be converted, so a
format change means re-pulling); a built layer is
rebuilt by replaying its step's journal (`pbox build`'s cache, whose
entry finds its layer gone; a COPY's is made again from the context, a
COPY --from's from its source image), and
a `pbox image` of an environment is gone; a layer whose blob a
store still holds from before
converts again from it until `pbox gc --blobs` takes it. A layer counts as here,
for a pull, if either is (`oci::here`): a pull fetches only what neither
has. A run of an image a layer of which has neither fails, saying to
pull it again (a replay or a restore says so too). Each cached format has a version (`store.rs`):
`CHANGESET`, what conversion writes (blocks and changeset), a bump of
which converts again every layer whose blob is here (at the image's
next run or pull) and needs every
other pulled, loaded, or built again; and `META`, what the
merge writes, a bump of which only merges the changesets again, reading
no blob: the kernel's format (`meta.rs`) is the metadata's alone, so a change
to its records costs a merge, under half a second an image, not a
conversion. Our layers are kept in a directory per `CHANGESET`,
`layers/<c>/` (blocks `<hex>`, changeset `<hex>.json`), and the metadata,
one per image (per manifest), with our layer over every image, in one
per `CHANGESET` and `META`, `meta/<c>.<t>/`, so a bump's files are made
on first use and the old ones are left until `pbox gc` (below) removes
their directories. The layout is in
`store.rs`'s module comment; live environments' sockets, records, and
logs go in `run/` beside it (`running.md`).

The code is in two halves. The OCI image format's is `oci`
(picobox-host/src/oci/): the names and blobs under `oci/`, manifests, a pull
(`oci/registry.rs`) and a load, the conversion of a layer's blob to our
format (`oci/import.rs`), the image config (`oci/config.rs`), and an
environment's changes as a layer of a new image (`oci/layer.rs`). Our own
store's is `store` (store.rs): our layers, the metadata, our layer over
every image, and `gc`.

`oci` (picobox-host/src/oci/) pulls and resolves references with its own client
(`oci/registry.rs`: HTTPS with `ureq`, sha256 with `ring`), for Docker Hub,
where most images the benchmarks use are, GitHub's (`ghcr.io`, which
has AppWorld's), and
registries that let anyone pull without a token (Microsoft's,
`mcr.microsoft.com`, which has Playwright's). It
reads a reference as docker does (`busybox` is
`docker.io/library/busybox:latest`; a first part with a `.` or `:`, or
`localhost`, is a registry; a tag follows the last `:` after the last
`/`, and is dropped beside a digest, `name:tag@sha256:...`), takes a pull token from Docker Hub (or an anonymous one from GitHub), and fetches the linux/amd64 manifest (from a multi-platform index), stored as
served so that its digest is the registry's. Then it fetches the config
and the layers it names that aren't there yet, at once, each checked
against its digest as it streams in. Every file is written aside and
linked into place unless one is there (`store::install`: one there has the
same bytes, being named by them, and stays, as a VM may map it), so pulls
at once (every `pbox` shares the store) see whole files, never one replaced; `names`, which every pull and load (and `pbox gc <image>`) changes, is changed
under a lock held for that alone, and for `pbox gc` (readers need none). A test
forgets the image it named by `oci::forget`, under the same lock, its files left
for a `pbox gc`. Docker, as a
reference to compare with, reads no layout: it pulls each image from
its registry by digest. An image built locally goes
into the store with no import of ours: `docker save --platform
linux/amd64 <image>` writes it as a layout of its own (a tar, its one
manifest the image's; its layers gzip, or tars, `rootfs.diff.tar`, for
an image docker built, which conversion reads as they are), which
`oci::load` (`pbox load <image>`, on its stdin, as `docker load`)
reads as a stream, its blobs not here stored as they come, a layer
converted as it is read (above), each checked against its digest as a
pull's are (a stream cut
short ends in a short entry, not an error), and its manifest named as a
pull names it (a name with a digest must be that manifest's, or the
load fails and names nothing), once all it names is here (images
built by docker and loaded from `docker save`); nothing is unpacked on the way. Its
manifest is checked where it is read, as a pull's is (`oci::digest`):
one without layers, a config, or a descriptor's digest
fails `pbox load` with a message. Without `--platform`, docker's
containerd store saves an image buildx built as an index of its
manifest and a provenance attestation (platform unknown/unknown, its
one layer in-toto JSON): `manifests[0]` names that index, and the load
takes its linux/amd64 manifest, as a pull does (`oci::amd64`), the
attestation's blobs left for `pbox gc`. Other registries, and logins to
them, wait until a benchmark needs them.

Docker Hub limits anonymous pulls (429s in a SWE-bench run); a login
lifts that. The token is asked for with the login `docker login` saves
in `~/.docker/config.json` (`registry::docker_hub_login`), if it is there:
its `auths` entry for `https://index.docker.io/v1/`, whose `auth` is
base64 `user:token` (with a Docker Hub access token), sent as is as basic
auth. Without docker, write that file by hand:
`{"auths": {"https://index.docker.io/v1/": {"auth": "<base64 of user:token>"}}}`
(`printf user:token | base64 -w0`). A login kept by a credential helper
(`credsStore`, `credHelpers`), or saved by `podman login` (in its own
`auth.json`), isn't read: the pull is anonymous. One Docker Hub rejects (revoked, expired)
fails the pull with Docker Hub's 401: log in again, or remove it.
`pbox` never logs or stores the login.

Conversion (`oci/import.rs`) reads a layer's tar, streaming, into a
`LayerBuilder` (`builder.rs`), which writes the blocks as the files come and
keeps the changeset, whiteouts and opaque directories in it; every image
gets one more layer, ours, written once for each init (by its digest),
over the image's: the
kernel's /dev (null, zero, random, urandom, ptmx, and tty as character
devices, an empty `pts`, `shm`, and the links into /proc/self/fd) and
/proc (`cpuinfo`, `version`, `stat`, `filesystems`, `net`'s `dev` and `route`, `self`'s
`mounts` and `mountinfo`, and `mounts` a link to `self/mounts`; the kernel answers
every other name there as it is looked up: `files.md`), both opaque, so
an image's names there are hidden, as docker's mounts hide them; sysfs's
three lists of CPUs, `/sys/devices/system/cpu/possible`, `present`,
and `online`, beside what an image has under /sys; and
docker's `/etc/hosts` and `/etc/resolv.conf` (`network.md`), in place of
the image's; and our init, `/pbox-init` (`running.md`), in place of
any of the image's, zeros after it to 32 KiB (`INIT_ROOM`), so that
its bytes change neither our layer's changeset nor any image's metadata:
our layer's blocks alone are kept per init, by its digest (`store.rs`)
(`import::ours`, kept under `META`'s version, so a change to
it converts no image's layer). An image's own devices (and FIFOs) aren't
converted. The VMM never parses a layer, nor the metadata. The formats
(`picobox-image/src/lib.rs`, which describes them) are the contract
between converter and kernel, which are one build, so they have no magic
or version. Every file starts on a page boundary of the blocks and has
its pages to itself (zeros after it), so its pages map straight into
programs (+3 to 6% of an image: python:3-slim 117 to 124 MiB, a
SWE-bench image 2.79 to 2.86 GiB); the blocks' first page is empty, so
they are never an empty file (mmap maps none). The changeset is the
builder's own tree, serialized by serde as JSON: an object of each
normalized path (the root is `""`) and its node, its kind (a file's
place and length in the blocks and its id, which hard links share; a
directory's opaque and implied markers; a symlink's target; a device's
number; a whiteout), mode, uid, gid, and mtime; so a path, a symlink's
target, or a hard link's that isn't UTF-8 fails the conversion, saying
so (none does yet: every path and link target of the
112 benchmark images then converted or convertible, 418 layers
and 1,308,524 entries, was UTF-8). It is written before the blocks are
put in place, so blocks there are a layer converted. The
largest, the SWE-bench conda layer's (167,534 paths), is 35 MB.

`store::converted_layers` opens an image's layers if all are converted
(`pbox`'s, which converts nothing: `store::local` for `pbox run`,
`store::local_layers` for a replay or a restore; running.md);
`store::layers` (`pbox-images`': a pull, a build) converts the rest
first, at once, a thread each, each under an flock on
its layer's blob, checking again once it holds it whether another
converted it meanwhile: pulls at once of an image not
yet converted (trials' runs of a new image, each pulling it) convert
each layer once. Once an image's layers are converted,
`store::converted_layers` merges their
changesets into its metadata (`picobox_image::write_meta`, `merge.rs`): each
changeset made a layer's metadata in memory (`picobox_image::layer`, in the
metadata's format, with what only layers have: whiteouts, an inode of mode
0, and a directory's flags, opaque and implied, as bits above a mode's),
then merged, cached by the manifest's digest (and the two versions, `CHANGESET` and
`META`), so
every way an image comes in (a pull, a build loaded by `pbox load`) gets
its metadata before its first run; the importer's tests check the metadata
against the merge. Cached metadata points into its layers' blocks, so it
holds as long as converting a layer again gives the same blocks (it
does: the importer's tests convert one twice). The merge is the OCI image
spec's (`picobox_image::merge`): a name is the newest layer's, a
whiteout hides it in the layers below, and a directory's entries are
those of every layer down to one that hides what is below (an opaque
directory, or one made again after a whiteout). A directory a layer only
implies, holding entries of its own under it, keeps an older layer's
metadata, so a layer adding to /tmp leaves it 1777. A hard link to
an older layer's file fails the conversion (docker writes none: its layers'
links are within the layer), as does a GNU sparse file (docker writes
none either; GNU tar's `-S` does), and so does a name past 255 bytes
(Linux's `NAME_MAX`, and the most a dirent holds). The metadata is the layers' metadata merged, breadth
first, with no whiteouts or flags, in the format
`picobox-image/src/meta.rs` describes, which the kernel reads where it
is mapped, each part a slice of `repr(C)` structs cast from the bytes,
no field decoded: after a superblock of each part's length (`meta::Superblock`), directory entries (dirents, `meta::Dirent`) apart
from inodes, a dirent 16 bytes (a page holds 256), its name's first eight bytes as a number (`key`), then
one word of the name's place in the names (24 bits: no image's names
table has come near 16 MiB, the store's largest 1.71 MB) and its length
(8 bits, so a search reads no name of up to eight bytes), then one of
its inode's place in the inodes (28 bits) and its type (the top 4, so a
listing reads no inode; `Dirent::ino`, `ty`, `name_len` unpack them),
and an
inode (32 bytes) its `Stat` (24 bytes, the one the kernel's vnodes keep):
its mode, uid, and gid as a place in the
metadata's table of each distinct (mode, uid, gid) (12 bytes each,
after the inodes; an image has 12 to 40, the 64 stored on the test host), link count, mtime (in ns, as the kernel keeps it: tar's
seconds multiplied at import), and size; then where the data is (a device's
number, `st_rdev`), and a directory's one parent (`parent`, since the
kernel keeps no node of a directory's own to hold it; 0, no inode, for anything else, whose parent is the name it was found by:
`files.md`); so a hard
link is two dirents of one inode, its link count the names that show of
it (one a newer layer whites out is gone from it); an image past the
metadata's `u32` counts and offsets fails its import (none has come near);
and the names (and symlinks' targets) each stored once. A directory's
children are contiguous and in order of name (each dirent holds its
name's first eight bytes, `key`), so the kernel finds one name by binary
search, comparing those before the name, and lists a directory in the
same order everywhere (`files.md`); a directory's link count is counted
(2 and one per subdirectory), so `stat` of one needs no listing; a
file's data is where it is in its layer's blocks, by its first page
counted from the first layer's start (the blocks are one after another,
each from a 2 MiB boundary of guest memory from `LAYERS`, where the VMM
maps them, so a layer's place is the sum of the files before it, each
rounded up to 2 MiB); and a name's inode number is its inode's place
(a hard link's two names one inode), inode 0 an empty record that
nothing names, as 0 is no inode (glibc's readdir skips it), and the root
inode 1 (`meta::ROOT`), in a layer's metadata as in an image's. The layers are merged at
import, once (an image of more than 4 Mi inodes, abi's `INODES_MAX`, the
kernel's table of them, or one whose names and symlink targets, each
counted once, pass 16 MiB, a dirent's 24 bits of place in them, is
refused there: picobox-image's `write_meta`), so
the kernel reads one image's metadata however many layers it
has: its layers add nothing to git's or
startup's cost, and its inode numbers are small and
stable.

An image made of an environment (`pbox image`, `running.md`) is the
base image with one layer more, made on the host (`oci/layer.rs`'s
`changes`, named by `layered`) as a tar that conversion reads as it reads a pulled layer:
the names the image has elsewhere now (a rename or a move, by inode
number), copied from the image's metadata and blocks, a directory with all
the image has under it; then what `dump --changed /` wrote; then OCI's
`.wh.<name>` whiteouts for the image's names gone from each changed
directory (a directory deleted and made again, its old names too). The
tar is named by its digest like a pulled layer (the same changes twice
are one layer), `application/vnd.oci.image.layer.v1.tar` in a manifest
of the base's layers and it, its config the base's with the layer's
digest appended to `rootfs.diff_ids`; it is converted as it is stored,
the tar then removed (above), and the image's metadata made before the
name is written, as a pull's. A
renamed image file that had other names in the image is a file of its
own in the new image (a layer's hard link can't reach a lower layer's
file).

An image built from a Dockerfile (`pbox build`, `running.md`) is made of
the same parts: each RUN's layer as `pbox image`'s, each COPY's a tar
of the context's files the host writes (`oci::host_files`), or with
`--from` of an image's (an earlier stage's or another's), read from its
blocks and metadata, each inode as `pbox image` copies a moved one
(`oci::image_files`), all stored
by `oci::store_tar` and added by `oci::Manifest`, the config's changes
with them. Its records and step cache are under `builds/` (`store.rs`'s
layout).


The image's config (entrypoint, command, environment, working directory,
and creation time) is read on the host by `oci::config` and passed in
the boot block; the kernel never sees it. The host also finds the
command on `PATH` in the image's metadata and passes its path (`vmm.md`).
The kernel makes the working directory where missing, as Docker does; one through or at a file, or at
a dangling symlink (a known difference from Linux), ends the run before the command, as
Docker's refusal does: exit 125, `working directory <path>: not a
directory` (or `no such file or directory`) on stderr.

`pbox gc` (`store::gc`) is the one way anything in the store is
deleted (the Nix way). With images (`pbox gc <image>...`) it first forgets those names
(any not there fails it, before anything changes), as `docker rmi`
does; a harness that builds images per task removes them so. Then it marks what the names left
reach at the current versions (each named manifest, its config and
layers as pulled, our layers of them, its metadata, and our layer for this
pbox's init: another init's is swept, and made again at its next run) and
sweeps the rest of the current versions' `oci/`, `layers/`, and `meta/`:
what no name reaches (an image forgotten, whose files no other image
names; images share layers), and the files a killed write left beside
their place (`.tmp<pid>-<n>`, once old and not locked: a write keeps its
file young, and a pull's or conversion's holds its file's lock however
long it stalls). Older versions' directories, and `tree/` (the metadata's in an
older layout), go whole only with a bare `pbox gc`: they are every image's (a
harness's `gc <image>` once took a shared store's, 21.3 GiB), so a
harness's per-image eviction never runs one;
a bare `pbox gc` also removes the records (`<name>.json`) in `run/` whose
servers have gone, and the API sockets beside them or beside none, by the
records and /proc alone (a connect would wake a live guest, responses in
its journal)
(a server killed by SIGKILL, as `--end-with`'s are, can't remove its
own; `running.md`), every step cache in `builds/cache/` but its own
build's (`running.md`), and every kernel in `kernel/` but its own build's.
Each pbox build that runs writes its kernel there once, about 360 KB
(`picobox_host::kernel`; 381 of them, 143 MiB, on one store). Removing another build's is safe: a VM keeps its mapping
and its process the open file, a checkpoint maps the kernel of the
build that restores it, and that build's next run writes its file
again (within `GRACE` of that write, gc leaves it, below). A
blob whose lock is held, a layer being converted (`layer` holds its
blob's lock), stays, though no name reaches it (a conversion of an
image forgotten meanwhile); the sweep takes the lock of each file it
removes and holds it until the file is gone, and a conversion that
waited on it finds the blob gone and fails ("pull the image again"),
never converting from a blob that goes under it. What no name reached
before the gc stays while younger than `store::GRACE` (10 minutes, by
its mtime; git gc's grace for loose objects): `pbox build` stores a
step's layer before the step names it, and a pull or load its
blobs before naming the manifest, so an eviction beside them (a
harness evicting each task's image beside another's builds) took a
layer a build then missed ("a blob of its image is gone"). Every file
is written aside and put in place, so its mtime is its last write; a layer
stored again (the same layer, a rebuild) makes the one there young.
What a name reached until this
gc (an image `gc <image>` forgets) goes at once, however young, so an
eviction frees its disk at once; a write of the same digest meanwhile
fails so too. Older versions' directories, other builds' kernels,
and killed writes' files are no name's, so they wait out the grace too.
`--blobs` sweeps too the blobs of named
layers already converted: a changeset holds all the metadata needs, so
only a `CHANGESET` bump needs them again, and pulls them; a config's
blob and an unconverted layer's stay; with images too
(`pbox gc --blobs <image>`), the names left's, at once. It holds the names' lock, so
nothing it takes is named meanwhile (a pull at once fetches again, a
load fails, to be run again), and writes the names before it removes a
file; an older version's directory goes whole, so a run of an older
build (another worktree's) converting into it then fails, and its later
runs convert again. A VM running an image keeps its mapping (the file
is gone, not its pages); a run opening it at that very moment fails.
Each file it removes is printed with its size, since every agent's test
tiers and Harbor runs share the store. `pbox gc --dry-run` prints what
would go, and its size on disk, forgetting and removing nothing (with
images, as that gc would, older versions' files left out): on
one host's store (204 names, 889 blobs, 116 paths and 21.3 GiB to go:
older versions' files, most of it) it took 13-14 ms, five runs
(load ~19). A pull names its manifest under the same lock, and only once
all it names is here, else it fetches again: a layer it found here may
have been removed since. A journal of a run on an image whose layers
are gone (removed, or of an older `CHANGESET`) replays only once the image is
pulled (or loaded) again.
