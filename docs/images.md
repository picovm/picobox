# Images

An OCI image (layers of tarballs) is pulled once and flattened into our
own read-only format, which the guest maps as memory: no unpacking per
run, no overlay, and VMs share one copy in the host's page cache.

## How images work

`wl pull` fetches an image with skopeo into one shared OCI layout,
`oci/` in the data directory, and flattens it into our read-only format
in `images/` there: a file tree whose directories' children are sorted
(so a directory lists in the same order everywhere) and whose larger
files' data is page-aligned (so it can be mapped
in place). The format is described in `crates/image/src/lib.rs`.

The data directory, `~/.local/share/worldline` (`store::data_dir`), the
same whatever directory `wl` runs in: images pulled with skopeo into one OCI layout shared
by all of them (the source of truth: compressed, each layer stored once),
and our images flattened from them (a cache):

```text
oci/index.json          reference (as given, e.g. busybox:musl) -> manifest digest
oci/blobs/sha256/<hex>  manifests, configs, layers
oci/.lock               held while skopeo pulls
images/<hex>            our image of manifest <hex>; delete to rebuild
run/<id>.sock           a live environment's (wl run -d)
run/<id>.log            its kernel messages, with WL_LOG=1
```

`store.rs` pulls and resolves references (one pull at a time, under a
lock on the store: skopeo rewrites `index.json`, and pulls at once lost
each other's images); flattening (`import.rs`)
applies the layers in order, streaming, honoring whiteouts (which delete
from lower layers only), into a `Builder` (`builder.rs`), which writes
the format; the VMM never parses an image. The format (`crates/image/src/lib.rs`, the contract between
flattener and kernel): a header, then file data, names, and symlink
targets, then the entries last, so the writer can stream data as layers
are read and add the entries once the tree is final. Each entry has a
mode, owner, parent, name, link count, mtime, size, offset, and inode; a
directory's children are consecutive entries sorted by name (the kernel
reads them all into its tree on the directory's first use); a file of 4 KiB or more starts on a page boundary, so its
pages map straight into programs; hard links share an inode.

The image's config (entrypoint, command, environment, working directory,
and creation time) is read on the host by `store::config` and passed in
the boot block; the kernel never sees it.
