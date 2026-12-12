//! A syscall may change only the result register (and rcx, r11 on x86-64):
//! every other general-purpose register, the flags a program sets, and
//! every FP/SIMD register must survive (on x86-64 we check the low 64 bits
//! of xmm0-15). Exits with 0 if they all do. First, a program starts
//! with null data segments (ds, es, fs, gs), as Linux starts it.
//! Written entirely in assembly, since it needs control of every register.

#![no_std]
#![no_main]

use guest as _; // for the panic handler

core::arch::global_asm!(
    r#"
    .global _start
_start:
    .irp    seg, ds,es,fs,gs
    mov     ax, \seg
    test    ax, ax
    jnz     fail
    .endr
    mov     rax, 0x0123456789abcdef
    .irp    n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    movq    xmm\n, rax
    .endr
    mov     rbx, 1
    mov     rdx, 2
    mov     rsi, 3
    mov     rdi, 4
    mov     rbp, 5
    .irp    n, 8,9,10,12,13,14,15
    mov     r\n, \n
    .endr

    pushfq                      // CF, PF, AF, ZF, SF, DF, OF set
    or      qword ptr [rsp], {flags}
    popfq
    mov     eax, 999            // unknown syscall
    syscall
    pushfq                      // before cmp changes them
    pop     rcx
    cld
    and     rcx, {flags}
    cmp     rcx, {flags}
    jne     fail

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
    .irp    n, 8,9,10,12,13,14,15
    cmp     r\n, \n
    jne     fail
    .endr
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
"#,
    flags = const FLAGS,
);

/// The status flags and DF: CF, PF, AF, ZF, SF, DF, OF.
const FLAGS: u64 = 0xcd5;
