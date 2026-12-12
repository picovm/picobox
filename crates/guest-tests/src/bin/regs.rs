//! A syscall may change only the result register (and rcx, r11 on x86-64):
//! every other general-purpose register and every FP/SIMD register must
//! survive (on x86-64 we check the low 64 bits of xmm0-15). Exits with 0 if they all do.
//! Written entirely in assembly, since it needs control of every register.

#![no_std]
#![no_main]

use guest as _; // for the panic handler

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    r#"
    .global _start
_start:
    mov     rax, 0x0123456789abcdef
    .irp    n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    movq    xmm\n, rax
    .endr
    mov     rbx, 1
    mov     rdx, 2
    mov     rsi, 3
    mov     rdi, 4
    mov     rbp, 5
    mov     r8, 8
    mov     r9, 9
    mov     r10, 10
    mov     r12, 12
    mov     r13, 13
    mov     r14, 14
    mov     r15, 15

    mov     eax, 999            // unknown syscall
    syscall

    cmp     rbx, 1
    jne     fail
    cmp     rdx, 2
    jne     fail
    cmp     rsi, 3
    jne     fail
    cmp     rdi, 4
    jne     fail
    cmp     rbp, 5
    jne     fail
    cmp     r8, 8
    jne     fail
    cmp     r9, 9
    jne     fail
    cmp     r10, 10
    jne     fail
    cmp     r12, 12
    jne     fail
    cmp     r13, 13
    jne     fail
    cmp     r14, 14
    jne     fail
    cmp     r15, 15
    jne     fail
    mov     rax, 0x0123456789abcdef
    .irp    n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    movq    rcx, xmm\n
    cmp     rcx, rax
    jne     fail
    .endr

    xor     edi, edi
    jmp     exit
fail:
    mov     edi, 1
exit:
    mov     eax, 60
    syscall
"#
);

#[cfg(target_arch = "aarch64")]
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
