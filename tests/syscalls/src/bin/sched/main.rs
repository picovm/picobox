//! Scheduling: slices, yields, switches, and deadlines.

#![no_std]
#![no_main]

guest::cases!(slice, syscallslice, chargeonce, loneyield, pingpong, deadlineorder, allblocked);
