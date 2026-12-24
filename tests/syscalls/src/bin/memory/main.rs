//! Memory and /proc: mappings, shared pages, and what /proc says.

#![no_std]
#![no_main]

guest::cases!(mmap, sharedmap, sysvshm, freedfault, meminfo, procstat, procpid, privatemap);
