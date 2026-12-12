# Images

An OCI image (layers of tarballs) is pulled once and flattened into our
own read-only format, which the guest maps as memory: no unpacking per
run, no overlay, and VMs share one copy in the host's page cache.

## How images work

`wl pull` fetches an image from its registry into `blobs/` in the data
directory, and flattens it into our read-only format
in `images/` there: a file tree whose directories' children are sorted
(so a directory lists in the same order everywhere) and whose larger
files' data is page-aligned (so it can be mapped
in place). The format is described in `crates/image/src/lib.rs`.

The data directory, `~/.local/share/worldline` (`store::data_dir`), the
same whatever directory `wl` runs in: images pulled, each manifest, config,
and layer as the registry serves it and named by its digest (the source
of truth: compressed, each layer stored once), and our images flattened
from them (a cache):

```text
refs/<reference>        a reference in full (docker.io/library/busybox:musl)
                        -> the hex of its manifest's sha256 digest
blobs/<hex>             manifests, configs, layers, by their sha256 digest
images/<hex>.<v>        our image of manifest <hex>, as flattening version <v>
                        (`FLATTENED`) writes it; delete to rebuild
run/<id>.sock           a live environment's (wl run -d)
run/<id>.log            its kernel log, with --log
```

`store.rs` pulls and resolves references with its own client for Docker
Hub, where every image the benchmarks use is (HTTPS with `ureq`, sha256
with `ring`): it reads a reference as docker does (`busybox` is
`docker.io/library/busybox:latest`), takes an anonymous pull token, and
fetches the linux/amd64 manifest (from a multi-platform index), stored
as served so that its digest is the registry's, then the config and
layers it names that aren't there yet, fetched at once and each checked
against its digest as it streams in. Every file is written aside and
renamed into place, so pulls at once (every `wl` shares the store) need
no lock. Other registries, and logins, wait until a benchmark needs them. Flattening (`import.rs`)
applies the layers in order, streaming, honoring whiteouts (which delete
from lower layers only), into a `Builder` (`builder.rs`), which writes
the format; the VMM never parses an image. The format (`crates/image/src/lib.rs`, the contract between
flattener and kernel, which are one build: no magic or version, as the
cache's file name versions it): a header (the entry count and where the
entries start), then file data, names, and symlink
targets, then the entries last, so the writer can stream data as layers
are read and add the entries once the tree is final. Each entry has a
mode, owner, parent, name, link count, mtime, size, offset, and inode; a
directory's children are consecutive entries sorted by name (the kernel
reads them all into its tree on the directory's first use); a file of 4 KiB or more starts on a page boundary, so its
pages map straight into programs; hard links share an inode.

The image's config (entrypoint, command, environment, working directory,
and creation time) is read on the host by `store::config` and passed in
the boot block; the kernel never sees it.
