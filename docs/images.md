# Images

An OCI image is a stack of layers, each a tarball. Picobox pulls an
image once and converts each layer once, however many images share it.
A converted layer has two parts: its blocks, which hold its files' data
with each file page-aligned, and its changeset, a JSON list of its paths
and what each one is. An image's changesets are then merged, once, into
the image's metadata, a binary form the kernel reads in place. Each VM
maps the metadata and the blocks into guest memory at fixed bases
(`META`, `LAYERS`), each layer's blocks from a 2 MiB boundary. The
kernel reads names, modes, and sizes from the metadata, and files' data
from the blocks. So nothing is unpacked per run, and VMs share one copy
of a layer's blocks in the host's page cache, whatever image they run.

## How images work

`pbox pull` fetches an image from its registry into the data directory,
`$XDG_DATA_HOME/picobox`, else `~/.local/share/picobox`
(`store::data_dir`, the same whatever directory `pbox` runs in; each
test process has one of its own, `tests/common/src/lib.rs`'s `data`),
and converts its layers to our format there.
The registry's files (manifests, configs, and layers, as served and named
by their digest) are kept in `oci/`: `blobs/sha256/`
as an OCI image layout has them, and `names`, a line per reference: the
reference in full, a space, and its manifest's digest (our own format, not
an OCI layout's index.json, which a run's lookup would search as text);
converted layers (blocks and changeset) are one per layer blob. A pull and a
load convert each layer as they read it (`oci::store_blob`), its bytes
through the digest check and the converter together, and keep its blob
only if the converter refuses it (one write an image, not two, and a
smaller store). A stream's media type is
in a manifest that may come after it (`docker save` writes the blobs
first), so a blob is taken for a layer by its look, gzip or a tar's
`ustar`; one of another look (a pre-POSIX tar; a zstd layer, which
fails there) is kept as a blob and converted, as its media type says,
by `store::layers`: a pulled image's at its pull, a loaded image's
(docker's empty layer, 1024 zero bytes, among them) at its first run,
which has `pbox-images local` convert it (running.md). A pulled or loaded blob
is written aside as it is read and removed once the layer is converted,
so it seldom reaches the disk (writeback is cancelled). A layer `pbox build`
makes ([running.md](running.md)) is kept the same way: its tar is
written aside whole, hashed, converted (`oci::store_tar`), and removed.
A tar the converter
refuses fails its step at once (the build's error names the RUN or COPY
line), kept for nothing: it is ours, from a dump or the context, not a
registry's. So a `CHANGESET`
bump means pulling, or for an image built here loading, every image
again (a blob is kept only when a layer can't be converted, so a
format change means re-pulling); a built layer is
rebuilt by replaying its step's journal (`pbox build`'s cache, whose
entry finds its layer gone; a COPY's is made again from the context, a
COPY --from's from its source image), and
a layer whose blob a
store still holds from before
converts again from it. A layer counts as here,
for a pull, if either is (`oci::is_here`): a pull fetches only what neither
has. A run of an image a layer of which has neither fails, saying to
pull it again (a replay or a restore says so too). Each cached format has a version (`store.rs`):
`CHANGESET`, what conversion writes (blocks and changeset), a bump of
which converts again every layer whose blob is here (at the image's
next run or pull) and needs every
other pulled, loaded, or built again; and `META`, what the
merge writes, a bump of which only merges the changesets again, reading
no blob: the kernel's format (`meta.rs`) is the metadata's alone, so a change
to its records costs a merge, under half a second an image, not a
conversion. Converted layers are kept in a directory per `CHANGESET`,
`layers/<c>/` (blocks `<hex>`, changeset `<hex>.json`), and the metadata,
one per image (per manifest), with the init layer over every image, in one
per `CHANGESET` and `META`, `meta/<c>.<t>/`, so a bump's files are made
on first use and the old ones are left until `pbox gc` (below) removes
their directories. The layout is in
`store.rs`'s module comment; live environments' sockets, records, and
logs go in `run/` beside it ([environments.md](environments.md)).

The code is in two halves. The OCI image format's is `oci`
(picobox-host/src/oci/): the names and blobs under `oci/`, manifests, a pull
(`oci/registry.rs`) and a load, the conversion of a layer's blob to our
format (`oci/import.rs`), the image config (`oci/config.rs`), and an
environment's changes as a layer of a new image (`oci/layer.rs`). Our own
store's is `store` (store.rs): converted layers, the metadata, the init layer over
every image, and `gc`.

`oci` (picobox-host/src/oci/) pulls and resolves references with its own client
(`oci/registry.rs`: HTTPS with `ureq`, sha256 with `ring`), for Docker Hub,
where most agent benchmarks' images are, GitHub's (`ghcr.io`), and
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
them, are not supported.

Docker Hub limits anonymous pulls (429s); a login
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
gets one more layer, the init layer, written once for each init (by its digest),
over the image's: the kernel's /dev and /proc, both opaque, so an
image's names there are hidden, as docker's mounts hide them
([files.md](files.md)); sysfs's three lists of CPUs; docker's
`/etc/hosts` and `/etc/resolv.conf` ([network.md](network.md)), in place
of the image's; and Picobox's init, `/pbox-init`
([environments.md](environments.md)), padded with zeros to 32 KiB
(`INIT_ROOM`), so that its bytes change no image's metadata: the init
layer's blocks alone are kept per init, by its digest (`store.rs`).
An image's own devices (and FIFOs) aren't
converted. The VMM never parses a layer, nor the metadata. The formats
(`picobox-image/src/lib.rs`, which describes them) are the contract
between converter and kernel, which are one build, so they have no magic
or version. Every file starts on a page boundary of the blocks and has
its pages to itself (zeros after it), so its pages map straight into
programs (a few percent more bytes an image); the blocks' first page is empty, so
they are never an empty file (mmap maps none). The changeset is the
builder's own tree, serialized by serde as JSON: an object of each
normalized path (the root is `""`) and its node, its kind (a file's
place and length in the blocks and its id, which hard links share; a
directory's opaque and implied markers; a symlink's target; a device's
number; a whiteout), mode, uid, gid, and mtime; so a path, a symlink's
target, or a hard link's that isn't UTF-8 fails the conversion, saying
so (rare). It is written
before the blocks are put in place, so blocks there are a layer
converted.

`store::converted_layers` opens an image's layers if all are converted
(`pbox`'s, which converts nothing: `store::local` for `pbox run`,
`store::local_layers` for a replay or a restore; environments.md);
`store::layers` (`pbox-images`': a pull, a build) converts the rest
first, at once, a thread each, each under an flock on
its layer's blob, checking again once it holds it whether another
converted it meanwhile: pulls at once of an image not
yet converted (trials' runs of a new image, each pulling it) convert
each layer once. Once an image's layers are converted,
`store::converted_layers` merges their
changesets into its metadata (`picobox_image::write_meta`, `merge.rs`): each
changeset made a layer's metadata in memory (`picobox_image::layer_meta`, in the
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
(Linux's `NAME_MAX`, and the most a dirent holds). The metadata is the
layers' metadata merged, with no whiteouts or flags, in the format
`picobox-image/src/meta.rs` describes, which the kernel reads where it
is mapped, no field decoded. A directory's children are in order of
name, so the kernel finds one name by binary search and lists a
directory in the same order everywhere ([files.md](files.md)); a hard
link is two dirents of one inode; and a name's inode number is its
inode's place, so inode numbers are small and stable. The layers are
merged at import, once (an image of more than 4 Mi inodes, abi's
`INODES_MAX`, or whose names pass 16 MiB is refused there:
picobox-image's `write_meta`), so the kernel reads one image's metadata
however many layers it has.

A RUN's layer (`pbox build`, [running.md](running.md)) is made on the host
(`oci/layer.rs`'s `changes`) as a tar that conversion reads as it reads a pulled layer:
the names the image has elsewhere now (a rename or a move, by inode
number), copied from the image's metadata and blocks, a directory with all
the image has under it; then what `dump --changed /` wrote; then OCI's
`.wh.<name>` whiteouts for the image's names gone from each changed
directory (a directory deleted and made again, its old names too). The
tar is named by its digest like a pulled layer (the same changes twice
are one layer), `application/vnd.oci.image.layer.v1.tar` in a manifest
of the base's layers and it, its config the base's with the layer's
digest appended to `rootfs.diff_ids` (`oci::Manifest`); it is converted as it is stored,
the tar then removed (above), and the image's metadata made before the
name is written, as a pull's. A
renamed image file that had other names in the image is a file of its
own in the new image (a layer's hard link can't reach a lower layer's
file).

An image built from a Dockerfile (`pbox build`, [running.md](running.md)) is made of
the same parts: each RUN's layer as above, each COPY's a tar
of the context's files the host writes (`oci::host_files`), or with
`--from` of an image's (an earlier stage's or another's), read from its
blocks and metadata, each inode as a RUN's layer copies a moved one
(`oci::image_files`), all stored
by `oci::store_tar` and added by `oci::Manifest`, the config's changes
with them. Its records and step cache are under `builds/` (`store.rs`'s
layout).


The image's config (entrypoint, command, environment, working directory,
and creation time) is read on the host by `oci::config` and passed in
the boot block; the kernel never sees it. The host also finds the
command on `PATH` in the image's metadata and passes its path ([vmm.md](vmm.md)).
The kernel makes the working directory where missing, as Docker does; one through or at a file, or at
a dangling symlink, ends the run before the command, as
Docker's refusal does: exit 125, `working directory <path>: not a
directory` (or `no such file or directory`) on stderr.

`pbox gc` (`store::gc`) is the one way anything in the store is
deleted. With images (`pbox gc <image>...`) it first forgets those names
(any not there fails it, before anything changes), as `docker rmi`
does; a harness that builds images per task removes them so. Then it
removes what no name reaches (images share layers), and the files a
killed write left beside their place. A bare `pbox gc` also removes the
store's older versions, the records and API sockets in `run/` whose
servers have gone ([running.md](running.md)), every step cache in
`builds/cache/` but its own build's, and every kernel in `kernel/` but
its own build's (each pbox build writes its kernel there once, about
360 KB; a checkpoint restores with the kernel of the build that
restores it). What no name reached before the gc stays while younger
than `store::GRACE` (10 minutes), since a build or a pull stores a blob
before naming it; what `gc <image>` forgets goes at once. Each file it
removes is printed with its size, since every user of the store shares
it. A VM running an image keeps its mapping (the file is gone, not its
pages). A journal of a run on an image whose layers are gone replays
only once the image is pulled (or loaded) again.
