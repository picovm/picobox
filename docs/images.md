# Images

An OCI image (layers of tarballs) is pulled once and each of its layers
converted to our own format, once whatever images share it; a VM maps
an image's layers privately, one after another, as its disk, and the
kernel merges them as it reads each directory: no unpacking per run,
and VMs share one copy of a layer in the host's page cache, whatever
image they run.

## How images work

`nook pull` fetches an image from its registry into the data directory,
`~/.local/share/kernook` (`store::data_dir`, the same whatever
directory `nook` runs in), and converts its layers to our format there.
The registry's files (manifests, configs, and layers, as served and named
by their digest) are the source of truth, kept as an OCI image layout
(`oci/`) so other tools read them too (`podman pull oci:<dir>:<reference>`); our layers are a
cache, one per layer blob, versioned by `LAYER` in their file names. The layout is in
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
whole files; the layout's index.json, which every pull (and `remove`) changes, is changed
under a lock held for that alone, and for `remove` (readers need none). Docker, the
tests' and the benchmarks' reference, reads no layout: it pulls each image from
its registry by digest (`kernook_tests::container_pull`). The benchmarks give podman its images from the layout (`kernook_tests::podman_pull`),
so it downloads nothing `nook` has, but for images whose manifest is
Docker's (Terminal-Bench's): podman reads those only from a registry, and
converting one would change its digest. An image built locally goes
into the store with no import of ours: `docker save --platform
linux/amd64 <image>` writes it as a layout of its own (a tar, its one
manifest the image's, its layers gzip), which `store::adopt` takes in, its
blobs moved into the store's and its manifest named as a pull names it
(TUA-Bench's runner); not unpacked straight into the
store's layout, whose index.json it would replace. Other registries, and logins to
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
is said once on stderr, and the pull goes on anonymously. `nook` never
logs or stores the login.

Conversion (`import.rs`) reads a layer's tar, streaming, into a
`Builder` (`builder.rs`), which writes the format, keeping its whiteouts
and opaque directories as entries; every image gets one more layer on
top, ours, with docker's `/etc/hosts` and `/etc/resolv.conf`
(`import::etc`, `network.md`). The VMM never parses a layer. The format
(`crates/image/src/lib.rs`, which describes its bytes) is the contract
between converter and kernel, which are one build, so it has no magic or
version, and the merge is there with it (`kernook_image::merge`), which
the kernel and the importer's tests both use: a name is the newest
layer's, a whiteout hides it in the layers below, and a directory's
entries are those of every layer down to one that hides what is below
(an opaque directory, or one made again after a whiteout). A directory a
layer only implies, holding entries of its own under it, keeps a lower
layer's metadata, so a layer adding to /tmp leaves it 1777. A hard link
to a lower layer's file fails the conversion (docker writes none: its
layers' links are within the layer). Directories' children are sorted by
name, so a directory lists in the same order everywhere, and the kernel
finds one name by binary search in each layer, reading them all into its
tree only when the directory is first listed or changed (`files.md`). Every file
starts on a page boundary and has its pages to itself (zeros after it),
so its pages map straight into programs and the guest writes the file in
place (+3 to 6% of an image: python:3-slim 117 to 124 MiB, a SWE-bench
image 2.79 to 2.86 GiB). The entries come last, so the writer can stream data as the layer
is read and add the entries once its tree is final; the kernel finds
each layer after the one before by them.

The image's config (entrypoint, command, environment, working directory,
and creation time) is read on the host by `store::config` and passed in
the boot block; the kernel never sees it.

Nothing is deleted on its own. `store::remove` deletes an image's
layers that no other image here has, which its next use converts again
(a VM running one keeps its mapping: the file is gone, not its pages; a
run opening it at that very moment fails). Asked to, it deletes the image as pulled too, under
index.json's lock: its names in index.json, its manifest, and its config
and layers that no other manifest there names (images share layers). A
pull names its manifest under the same lock, and only once all it names
is here, else it fetches again: a layer it found here may have been
evicted since. A journal of a run on an image whose blobs are gone
replays only once the image is pulled again. the benchmark harness's `--evict` uses
it (the evaluation), and so does `nook rmi` (`store::untag`), by which
the Harbor environment removes an image it built for a
trial: as `docker rmi`, it removes the name, and the image only once no
other name has it (a trial's build of a task had taken the same image's
other name with it, by its digest).
