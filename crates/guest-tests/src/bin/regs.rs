//! A syscall may change only x0: every other general-purpose register and
//! every FP/SIMD register must survive. Exits with 0 if they all do.
//! Written entirely in assembly, since it needs control of every register.

#![no_std]
#![no_main]

use guest as _; // for the panic handler

core::arch::global_asm!(
    r#"
    .global _start
_start:
    .irp    n, 1,2,3,4,5,6,7,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
    mov     x\n, #\n
    .endr
    fmov    d0, #1.5
    .irp    n, 1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31
    fmov    d\n, d0
    .endr

    mov     x8, #999            // unknown syscall
    svc     #0

    .irp    n, 1,2,3,4,5,6,7,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
    cmp     x\n, #\n
    b.ne    fail
    .endr
    fmov    d30, #1.5
    .irp    n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,31
    fcmp    d\n, d30
    b.ne    fail
    .endr

    mov     x0, #0
    b       exit
fail:
    mov     x0, #1
exit:
    mov     x8, #93
    svc     #0
"#
);
