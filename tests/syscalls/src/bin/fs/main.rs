//! The file system: reading, writing, the image's layers, paths and locks.

#![no_std]
#![no_main]

guest::cases!(
    files, writes, layerdirs, copyup, deepdirs, symlinkmax, fdloop, nodump, openat2, locks
);
