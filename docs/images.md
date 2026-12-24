# Images

An OCI image is a stack of tarball layers. Picobox pulls an image once and
converts each layer once, regardless of how many images share it.

Each converted layer consists of two files:

- **Blocks:** File data with every regular file page-aligned.
- **Changeset:** A JSON map of paths and their entries (files, directories,
  symlinks, whiteouts).

An image's changesets are merged once into a binary **metadata** file that the
kernel reads in place. The runtime's `Image` holds the ordered block files
in `layers` and the merged metadata in `meta`. Each VM maps the metadata and layer blocks into guest
memory at fixed bases (`META`, `LAYERS`), with each layer aligned to a 2 MiB
boundary. Nothing is unpacked per run, and VMs share one copy of each layer's
blocks in the host page cache across all images.

## Store layout and format versions

Images live in the data directory: `$XDG_DATA_HOME/picobox`, defaulting to
`~/.local/share/picobox` (`picobox_client::data_dir`).

| Path | Contents |
|---|---|
| `oci/blobs/sha256/` | Manifests and image configs (layers are kept only converted) |
| `oci/names` | Reference-to-manifest-digest index (one `<ref> <digest>` line per image) |
| `layers/<c>/` | Our layers, converted or built, for `CHANGESET` version `<c>`: blocks (`<hex>`) and changeset (`<hex>.json`) |
| `meta/<c>.<t>/` | Merged image metadata for `CHANGESET` `<c>` and `META` `<t>` |
| `builds/` | Build records and per-build step caches (`builds/cache/`) |
| `kernel/` | Cached guest kernel binaries (one ~360 KB file per `pbox` build) |
| `run/` | Live environment sockets and JSON records, the lock for changing them (`lock`), and console logs ([environments.md](environments.md)) |

Image commands run in `pbox-oci`, a binary apart from `pbox` ([running.md](running.md#binaries));
`pbox` reads the store through `picobox-runtime`.
`image.rs` resolves OCI references and reads manifests and configs.
`store.rs` defines the layout and installs files. `store/mapped.rs` opens
the converted image and kernel for the VM. `store/gc.rs` removes unused files.
Launch reads the manifest once for the layer paths and the config digest.
It deserializes only `config` and `created` from the config blob. Builds
retain the full config, including the layer history.
Only the VMM maps the image. The server closes the image files after boot.
Branches inherit the VM’s read-only mappings.

### Streaming conversion and format versions

Pulls and loads hash and convert each layer on the fly (`picobox_oci::store_blob`),
so no raw layer reaches disk. A stream's media type may appear after its
blobs (as in `docker save`), so a blob is told by its first bytes: JSON (a
config, a manifest: a `{`, and no `ustar` header, as a tar starts with its
first file's name) is kept in `oci/blobs/sha256/`, and anything else is
converted as a layer, gzip or a plain tar. A layer the converter refuses
(zstd, a sparse file), even another platform's in a `docker save`, fails the
pull or load, which names nothing; so does a manifest whose layer's media
type is no tar's (`picobox_oci::layers`).

Two format version constants in `picobox-runtime/src/store.rs` govern cache
invalidation:

- **`META`:** The merged binary metadata format (`picobox-abi/src/image.rs`).
  Bumping `META` only re-merges existing changesets (< 0.5 s per image) without
  re-reading layer blobs.
- **`CHANGESET`:** The converted blocks and changeset format. Bumping
  `CHANGESET` requires re-pulling, re-loading, or rebuilding images, since
  layers are kept only converted.

A pull, load, or build writes an image's converted layers, the init layer,
and its metadata before naming it, so a named image is complete
(`store::stored_files`). After a version bump or a new init, `pbox run` of an
image whose files are missing has `pbox-oci local` write its metadata and the
init layer again from the changesets, as it pulls an image not here; a missing
converted layer fails the run, saying to pull the image again. Replaying or
restoring one fails and prompts you to pull it again: the run that recorded a
journal wrote all its files, and a journal replays only on the `pbox` build
that recorded it ([journals.md](journals.md)). Older
version directories remain until `pbox gc` removes them. A pull skips any
layer already converted (`image::is_here`).

## Pulling and loading images

### Registry pulls (`picobox-oci/src/registry.rs`)

`pbox pull` uses a built-in HTTPS client (`ureq` with `ring` for SHA-256)
supporting Docker Hub, GitHub Container Registry (`ghcr.io`), and anonymous
registries such as `mcr.microsoft.com`.

- **Reference parsing:** Follows Docker rules (`busybox` expands to
  `docker.io/library/busybox:latest`; a first segment with `.`, `:`, or
  `localhost` is a registry; a digest overrides any tag).
- **Manifest resolution:** Obtains a pull token (for Docker Hub or anonymous
  `ghcr.io`), resolves the `linux/amd64` manifest from multi-platform indexes,
  and stores it verbatim so its digest matches the registry's.
- **Parallel fetch and safety:** Configs and missing layers download in
  parallel with streaming SHA-256 verification. Every store file is written to
  a temporary path and hard-linked into place (`store::install`), never
  overwriting an existing file that a running VM may map. Updates to
  `oci/names` and `pbox gc` coordinate under a file lock; readers need no lock.

### Docker Hub authentication

To avoid Docker Hub's anonymous pull rate limits (HTTP 429), `pbox` reads
`~/.docker/config.json` (`registry::docker_hub_login`) for an `auths` entry
under `https://index.docker.io/v1/` containing a base64-encoded `user:token`
value:

```json
{
  "auths": {
    "https://index.docker.io/v1/": {
      "auth": "<base64 of user:token>"
    }
  }
}
```

Credential helpers (`credsStore`, `credHelpers`) and Podman's `auth.json` are
not read (those pulls proceed anonymously). A revoked or expired token fails
the pull with HTTP 401. `pbox` never logs or stores credentials.

### Loading local images (`pbox import`)

Images built locally with Docker can be streamed directly into the store
without unpacking:

```sh
docker save --platform linux/amd64 <image> | pbox import <image>
```

`picobox_oci::load` reads the tar stream, hashes and converts layers on the fly,
validates the manifest (requiring layers, config, and descriptor digests), and
records the reference once all blobs are present. If `docker save` was run
without `--platform` on a buildx image with provenance attestations, `import`
selects the `linux/amd64` manifest from the index (`amd64`), leaving
attestation blobs for `pbox gc`.

## Layer conversion and metadata merge

### Converting layers

`picobox-oci/src/import.rs` streams a layer's tar into `LayerBuilder`
(`picobox-oci/src/builder.rs`), writing blocks as files arrive and recording
the changeset (including whiteouts and opaque directories). The changeset is
written before the blocks file is linked into place, so the presence of blocks
marks a completed conversion. The importer propagates PAX parse errors when
checking for sparse files.

- **Blocks layout:** Every regular file starts on a page boundary with
  zero-padded trailing space so guest memory can map pages directly (adding a
  few percent overhead). Page 0 is always an empty guard page so blocks files
  are never zero-length for `mmap`.
- **Changeset:** A serde JSON map of normalized paths (root is `""`) to node
  metadata: kind (file offset/length and hard-link id, directory opaque/implied
  flags, symlink target, device number, or whiteout), mode, uid, gid, and
  mtime.
- **Unsupported entries:** Image device nodes and FIFOs are skipped. Non-UTF-8
  paths or link targets, hard links to files in lower layers, GNU sparse files,
  and filenames exceeding 255 bytes (`NAME_MAX`) fail conversion.

The binary formats' layout and reader are `picobox-abi`'s (`src/image.rs`),
`no_std` for the kernel; their writers are `picobox-oci`'s,
the host's only. The layout is an internal contract between the converter and
kernel (built together), so it carries no magic bytes or version headers, and
the VMM never parses it.

### The init layer

Every image gets an extra top layer—the **init layer**—cached by the digest of
`/pbox-init` (`picobox-oci/src/ours.rs`, kept where `store.rs` says). It overlays:

- Opaque `/dev` and `/proc` directories, hiding any image entries there: the devices (`/dev/null`, `/dev/zero`,
  `/dev/random`, `/dev/urandom`, `/dev/ptmx`, `/dev/tty`, `/dev/pts`,
  `/dev/shm`, and `/proc/self/fd` links) and constant `/proc` files.
- Sysfs CPU topology lists (`/sys/devices/system/cpu/{possible,present,online}`).
- Docker-style `/etc/hosts` and `/etc/resolv.conf` ([network.md](network.md)).
- `/pbox-init` ([environments.md](environments.md)), zero-padded to 64 KiB
  (`INIT_ROOM`) so rebuilding init only updates the init layer's blocks without
  invalidating merged image metadata.

### Merging metadata

`picobox_oci::layers` (run by pulls and loads, under the names' lock,
by builds, and by `pbox-oci local`) writes the init layer if missing
and merges the image's changesets into a single binary metadata file
(`picobox-oci/src/merge.rs`); `pbox` only opens
them (`Image::open` on run, replay, and restore):

- The changesets are applied oldest first, as the OCI spec applies them,
  into one map of what shows at each path: a newer layer's entry replaces
  an older one's, a whiteout removes the path and everything under it, an
  opaque directory removes what older layers had under it, and anything
  but a directory removes what was under its name.
- Implied parent directories keep a lower layer's mode, owner, and mtime (e.g., adding a
  file under `/tmp` preserves mode `1777`).
- The map is written breadth first as the metadata
  (`picobox-abi/src/image.rs`): each directory's entries sorted by name
  for binary search ([files.md](files.md)), and stable inode numbers by
  table index (hard links are multiple dirents referencing one inode).
- Images exceeding 4 Mi inodes (`INODES_MAX`) or 16 MiB of names (file
  names and symlink targets, each once, those that show) are refused at merge time.

### Image configuration

`image::config` reads the image's entrypoint, command, environment, working
directory, and creation time on the host. Only `pbox run` passes a program
in the boot block. Init resolves it on its `PATH`. For `pbox create`, init
waits for commands supplied through `exec`.

Init creates the working directory if it is missing, matching Docker. If
the path traverses a non-directory or lands on a file or dangling symlink, the
run exits with code `125` and an error on stderr.

## Building layers (`pbox build`)

`pbox build` ([running.md](running.md)) constructs images using the same
content-addressed layer pipeline:

- **`RUN` layers (`picobox-oci/src/layer.rs`):** A GET without a path
  streams the step's tar directly into the same layer builder used for
  pulls (`import::entries`). The host waits for GET to succeed before
  installing the layer. Init reads the kernel's `/proc/diff`
  ([files.md](files.md)) and emits entries in path order, with a whiteout
  (`.wh.<name>`) for each image name gone, each
  entry changed in place, and each name added with all under it (a renamed
  image tree read in the guest, as the run left it; a directory's entry again
  after what is in it). A name gone and added again is a whiteout and then
  the entry, so a directory made again is opaque; a file the run named
  `.wh.<name>` is a whiteout too, as in any layer. A file written
  with more than one name has all its names in the layer, as links to the
  first written: if any is not among what the list gives (a name the image
  has elsewhere), one walk of the tree finds the rest. An entry touched but
  not changed (`chmod` to the mode it has) is not in the layer.
- **`COPY` layers:** Made the same way: the sources are put in an
  environment of the image so far (`Env::upload`, or `Env::copy_to` from
  an environment of the source image for `COPY --from`) and dumped as a `RUN`'s
  changes, so the guest's kernel resolves every path.

A built layer is ours, not a tar: its digest is the SHA-256 of its blocks and
then its changeset's JSON, as stored (`layer::store_layer`), its media type
`application/vnd.picobox.layer.v1`, so its manifest claims no tar. That digest
names it in the store and the step cache, and a RUN made again from its journal
must reproduce it. An error making it fails the build step immediately. Nothing
exports a built image, so no tar of one is made. The new layer is appended to
the manifest and to `rootfs.diff_ids` in the config (`layer::Manifest`: that
same digest of ours, not a tar's), and
merged metadata is generated before the image name is recorded.

## Garbage collection (`pbox gc`)

`pbox gc` (`store::gc`) is the only command that deletes files from the store.

- **`pbox gc <image>...`:** Unnames the specified images (failing without
  changes if any name is missing), then removes blobs, layers, metadata, and
  leftover temporary files no longer reachable from any remaining name.
- **Bare `pbox gc`:** Sweeps unreachable objects, plus older format version
  directories, dead records and sockets in `run/`, other builds' step caches in
  `builds/cache/`, other builds' kernels in `kernel/` (checkpoints always
  restore with the current build's kernel), and other builds' init layers
  (`ours-<digest>` in `meta/`), which `pbox gc <image>` leaves, so builds
  sharing a store (as the tests' is) don't take each other's.

Unreferenced files younger than `store::GRACE` (10 minutes) are spared so
concurrent pulls or builds are not disturbed; images explicitly forgotten via
`pbox gc <image>` are reclaimed immediately. Every deleted file is printed with
its size.

Running VMs keep their existing memory mappings even if their backing files are
unlinked. Replaying a journal whose image was collected requires pulling or
loading that image again.
