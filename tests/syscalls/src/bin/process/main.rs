//! Processes and threads: fork, clone, exec, wait, and their ids.

#![no_std]
#![no_main]

guest::cases!(
    fork,
    clone3,
    cloneparent,
    autoreap,
    reparented,
    pid1orphan,
    pgrpwait,
    pidwrap,
    threads,
    elfbounds,
    nofile,
    limits
);
