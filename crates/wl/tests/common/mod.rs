//! Shared by the tests that run programs in the VM.

use std::io::{self, Write};
use std::process::{Command, Stdio};
use worldline_vmm::{BOOT_STDIN, Exit, Host, Mmap, Net, Vm};

#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub output: String,
    pub exit: Exit,
}

/// A VM's host for tests: stdin from a buffer, the output and the
/// kernel's messages kept, and the network.
#[derive(Default)]
pub struct Captured<'a> {
    pub stdin: &'a [u8],
    pub output: Vec<u8>,
    pub log: Vec<u8>,
    pub net: Net,
}

impl Host for Captured<'_> {
    fn console(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.output.extend(bytes);
        Ok(())
    }
    fn log(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.log.extend(bytes);
        Ok(())
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.stdin.len());
        buf[..n].copy_from_slice(&self.stdin[..n]);
        self.stdin = &self.stdin[n..];
        Ok(n)
    }
    fn net(&mut self, request: &[u8], answer: &mut [u8]) -> io::Result<usize> {
        Ok(self.net.call(request, answer))
    }
}

/// Run `cmd` on `image` in the VM twice; both runs must match exactly.
pub fn vm(image: &Mmap, cmd: &[&str]) -> Outcome {
    let env = [&format!("PATH={}", wl::store::DEFAULT_PATH)[..]];
    vm_log(image, cmd, &env, "/", None).0
}

/// The same, with an environment, a directory, and stdin (or none), and
/// returning the kernel's messages too.
pub fn vm_log(
    image: &Mmap,
    cmd: &[&str],
    env: &[&str],
    cwd: &str,
    stdin: Option<&[u8]>,
) -> (Outcome, String) {
    let run = || {
        let flags = if stdin.is_some() { BOOT_STDIN } else { 0 };
        let mut vm = Vm::new(image, cmd, env, cwd, flags).unwrap();
        let mut host = Captured {
            stdin: stdin.unwrap_or_default(),
            ..Captured::default()
        };
        let exit = vm.run(&mut host).unwrap();
        let output = String::from_utf8_lossy(&host.output).into();
        (
            Outcome { output, exit },
            String::from_utf8_lossy(&host.log).into_owned(),
        )
    };
    let first = run();
    assert_eq!(first, run(), "{cmd:?}: two runs in the VM differ");
    // Shown for failing tests, or all with `-- --nocapture`.
    let (out, log) = &first;
    print!("$ {}\n{}{log}[{:?}]\n", cmd.join(" "), out.output, out.exit);
    first
}

/// Run `cmd` on the host with `stdin` as its input.
pub fn native(cmd: &mut Command, stdin: &str) -> Outcome {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    let code = result.status.code().expect("killed by a signal");
    Outcome {
        output: String::from_utf8_lossy(&result.stdout).into(),
        exit: Exit::Code(code as u8),
    }
}
