//! The CPU and its faults: instructions, registers, and what a bad syscall gets.

#![no_std]
#![no_main]

guest::cases!(avx, cpuid, rdrand, rdtsc, tls, int3, udf, fpe, enosys, badptr);
