//! Futexes: waits, wakes, their timeouts, and signals beside them.

#![no_std]
#![no_main]

guest::cases!(futexbitset, futexrestart, futexshared, futexsig, futexwakeop, deadlinekept);
