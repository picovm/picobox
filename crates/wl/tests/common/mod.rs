//! Shared by the tests that run programs in the VM.

use std::process::Command;
use worldline_vmm::{Exit, Mmap, Vm};

const PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub output: String,
    pub exit: Exit,
}

/// Run `cmd` on `image` in the VM twice; both runs must match exactly.
pub fn vm(image: &Mmap, cmd: &[&str]) -> Outcome {
    vm_log(image, cmd, &[PATH], "/").0
}

/// The same, with an environment and a directory, and returning the
/// kernel's messages too.
pub fn vm_log(image: &Mmap, cmd: &[&str], env: &[&str], cwd: &str) -> (Outcome, String) {
    let run = || {
        let (mut output, mut log) = (Vec::new(), Vec::new());
        let mut vm = Vm::new(image, cmd, env, cwd, false).unwrap();
        let exit = vm.run(&mut output, &mut log).unwrap();
        let output = String::from_utf8_lossy(&output).into();
        (
            Outcome { output, exit },
            String::from_utf8_lossy(&log).into_owned(),
        )
    };
    let first = run();
    assert_eq!(first, run(), "{cmd:?}: two runs in the VM differ");
    // Shown for failing tests, or all with `-- --nocapture`.
    let (out, log) = &first;
    print!("$ {}\n{}{log}[{:?}]\n", cmd.join(" "), out.output, out.exit);
    first
}

pub fn native(cmd: &mut Command) -> Outcome {
    let result = cmd.output().unwrap();
    let code = result.status.code().expect("killed by a signal");
    Outcome {
        output: String::from_utf8_lossy(&result.stdout).into(),
        exit: Exit::Code(code as u8),
    }
}
