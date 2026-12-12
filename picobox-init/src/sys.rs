//! Init's raw syscalls and the helpers on them: reads of CONTROL, whole
//! writes, C strings, and the assembly a child's clone and a signal's
//! return take.

use core::arch::{asm, global_asm};
use linux_raw_sys::general::*;

pub const CONTROL: usize = 0;

/// The C string at `s`, without its NUL.
pub fn cstr<'a>(s: *const u8) -> &'a [u8] {
    // SAFETY: every string here is NUL-ended (a payload's).
    unsafe { core::ffi::CStr::from_ptr(s.cast()).to_bytes() }
}

/// Fill `buf` from CONTROL, waiting as it must (a non-blocking CONTROL's
/// EAGAIN); CONTROL's end ends init, between messages only (the host sends
/// them whole).
pub fn read_exact(buf: &mut [u8]) {
    let mut got = 0;
    while got < buf.len() {
        let rest = &mut buf[got..];
        match syscall(__NR_read, [CONTROL, rest.as_mut_ptr() as usize, rest.len(), 0, 0, 0]) {
            0 => exit(0),
            n if n > 0 => got += n as usize,
            _ => {
                let mut fds = [pollfd(CONTROL as i32, POLLIN)];
                syscall(__NR_ppoll, [fds.as_mut_ptr() as usize, 1, 0, 0, 0, 0]);
            }
        }
    }
}

/// `bytes` written to `fd`, or the errno of the write that failed (0 for
/// one that wrote nothing).
pub fn write_all(fd: usize, mut bytes: &[u8]) -> Result<(), u32> {
    while !bytes.is_empty() {
        let n = syscall(__NR_write, [fd, bytes.as_ptr() as usize, bytes.len(), 0, 0, 0]);
        if n <= 0 {
            return Err(n.unsigned_abs() as u32);
        }
        bytes = &bytes[n as usize..];
    }
    Ok(())
}

/// `v` in decimal, its digits the end of `buf`.
pub fn decimal(mut v: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            return &buf[i..];
        }
    }
}

pub fn pollfd(fd: i32, events: u32) -> pollfd {
    pollfd { fd, events: events as i16, revents: 0 }
}

pub fn close(fd: usize) {
    syscall(__NR_close, [fd, 0, 0, 0, 0, 0]);
}

pub fn exit(code: u64) -> ! {
    syscall(__NR_exit_group, [code as usize, 0, 0, 0, 0, 0]);
    unreachable!()
}

pub fn syscall(nr: u32, [a, b, c, d, e, f]: [usize; 6]) -> isize {
    let ret: isize;
    // SAFETY: a Linux syscall; those here read and write only what their
    // arguments point at.
    unsafe {
        asm!("syscall", inlateout("rax") nr as isize => ret, in("rdi") a, in("rsi") b,
            in("rdx") c, in("r10") d, in("r8") e, in("r9") f, lateout("rcx") _, lateout("r11") _,
            options(nostack));
    }
    ret
}

global_asm!(
    r#"
    // clone(flags, stack, f, arg): the child calls f(arg) on `stack`, and
    // never returns; the parent gets its pid.
    .global clone
clone:
    mov     [rsi - 8], rdx
    mov     [rsi - 16], rcx
    sub     rsi, 16
    xor     edx, edx
    xor     r10d, r10d
    xor     r8d, r8d
    mov     eax, {clone}
    syscall
    test    rax, rax
    jnz     1f
    pop     rdi
    pop     rax
    call    rax
    ud2
1:
    ret

    // Where SIGCHLD's handler returns: rt_sigreturn.
    .global restorer
restorer:
    mov     eax, {rt_sigreturn}
    syscall
"#,
    clone = const linux_raw_sys::general::__NR_clone,
    rt_sigreturn = const linux_raw_sys::general::__NR_rt_sigreturn,
);

unsafe extern "C" {
    pub fn clone(flags: usize, stack: usize, f: usize, arg: usize) -> isize;
    pub fn restorer();
}

/// The directory `dir` (a C string's bytes: its NUL follows) made, and
/// each parent it lacks first, as `mkdir -p`; one there already is left.
pub fn make_dirs(dir: &[u8]) {
    let mut parent = [0u8; 4096];
    for i in (1..dir.len().min(parent.len())).filter(|&i| dir[i] == b'/') {
        parent[..i].copy_from_slice(&dir[..i]);
        parent[i] = 0;
        syscall(__NR_mkdir, [parent.as_ptr() as usize, 0o755, 0, 0, 0, 0]);
    }
    syscall(__NR_mkdir, [dir.as_ptr() as usize, 0o755, 0, 0, 0, 0]);
}
