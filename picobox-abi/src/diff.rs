//! The kernel's /proc/diff, which our init's `dump --changed` reads: what
//! a run changed in its image, records each a kind, an absolute path and
//! a NUL (a name may hold a newline, never a NUL), in no order. The kinds
//! are `docker diff`'s letters, but for one difference: an `ADDED` record
//! stands for all under it, which has no records of its own.

/// A name added (made, linked or renamed in): it and all under it.
pub const ADDED: u8 = b'A';
/// An image entry changed in place (its data, mode, owner or time, or a
/// directory's names): it alone.
pub const CHANGED: u8 = b'C';
/// An image name gone.
pub const DELETED: u8 = b'D';
