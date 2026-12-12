# The kernel

`crates/kernel` is a small Linux-compatible kernel, `no_std` Rust, that
runs unmodified Linux programs: it implements the syscalls real programs
use, as they use them, and nothing else. It trusts the program (it is not
the boundary: see `vmm.md`), which keeps it simple. Its parts, a source
file or directory and a document each: `memory.md` (`mm.rs` and `mm/`),
`processes.md` (`proc.rs` and `proc/`), `files.md` (`fs.rs` and `fs/`),
`time.md` (`time.rs`), `network.md` (`net.rs`); here, how syscalls are
answered (`main.rs`, `sys.rs`), how they reach the program's memory
(`user.rs`) and the VMM (`host.rs`), and how a program is started
(`proc/exec.rs`). `main.rs` names the parts inside the directories
crate-wide by their short names (`fd`, `file`, `poll`, `frame`, `cred`, `exec`, `signal`).
`arch/` holds the CPU's own code: `arch/mod.rs` sets up the GDT, TSS,
and IDT with Linux's selectors, `syscall`, and the FPU and AVX state
programs may use; `arch/trap.rs` the entry points (`processes.md`);
`arch/paging.rs` the page tables (`memory.md`).

## Syscalls (`main.rs`, `sys.rs`, `user.rs`, `host.rs`)

`handle_syscall` dispatches on the number, in groups that each name the
file handling them; x86-64's older calls (`open`, `creat`,
`stat`, `fork`, `pipe`, ...) are rows of the same table, calling the newer
calls' handlers. A syscall returns a value or an errno, or `BLOCK`.
Each one is real, a fixed answer (`uname`, `prlimit64`; `sysinfo` with
the RAM and what is free, `getrusage` with nothing counted, `capget`
root's capabilities, `prctl`'s settings accepted (EINVAL for an option
not there), `getcpu` CPU 0,
node 0: without it the JVM calls the vsyscall page, which isn't mapped), a no-op
(`fsync`, `fadvise64`), or the error Linux would give in our situation
(`rseq`; `socket` without the network; the `*xattr` calls, as on a file
system without extended attributes) when programs cope with it.
A NULL path is `EFAULT`, as on Linux (Rust's standard library probes
`statx` and `fstatat` so). Anything else returns `ENOSYS` (programs
often try one and fall back, as glibc does from `clone3` to `clone`).
What a program asks for that isn't there is logged once each
(`host::missing`): a syscall, a path under `/proc` or `/sys`, and control
messages on a socket, which are dropped; a run's log says what to add next.
Numbers, errno values, and structs come from `linux-raw-sys`. A syscall
reads and writes the program's memory with `user.rs`'s helpers (pointers
unchecked: a bad one faults in the kernel, which panics), and reaches the
VMM through `host.rs`: `host::call`, one request per VM exit, and over it
output, stdin, the run's end, and the kernel's log.

## Programs (`proc/exec.rs`)

`exec` finds the program (on `PATH` for the boot command), follows a `#!`
line to its interpreter (4 deep at most, then `ELOOP`), checks the ELF
file and its interpreter can be loaded (`ENOEXEC` if not, before the old
program is gone), and loads it: each segment is mapped
from the file with its protections, like `mmap` (pages load on first touch,
in place when they are whole image pages), with the rest of its last file
page zeroed when `.bss` starts there; segments sharing a page are not
supported. If it names an interpreter (`PT_INTERP`, the image's own
`ld.so`), that is loaded too and runs first, doing the dynamic linking with
ordinary syscalls. The initial stack has argv, envp, and an
auxv (`AT_PHDR`, `AT_BASE`, `AT_ENTRY`, `AT_RANDOM`, ...). An argument or
variable may be 128 KiB, as in Linux (paths stop at 4 KiB): an agent's
command can be a whole file written with a heredoc.
