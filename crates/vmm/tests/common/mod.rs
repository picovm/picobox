//! Shared by the tests that run programs in the VM.

use std::process::Command;
use worldline_vmm::Exit;

const PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub output: String,
    pub exit: Exit,
}

/// Run `cmd` on `image` in the VM twice; both runs must match exactly.
pub fn vm(image: &[u8], cmd: &[&str]) -> Outcome {
    let run = || {
        let mut output = Vec::new();
        let exit = worldline_vmm::run(image, cmd, &[PATH], &mut output).unwrap();
        Outcome {
            output: String::from_utf8_lossy(&output).into(),
            exit,
        }
    };
    let first = run();
    assert_eq!(first, run(), "{cmd:?}: two runs in the VM differ");
    // Shown for failing tests, or all with `-- --nocapture`.
    print!("$ {}\n{}[{:?}]\n", cmd.join(" "), first.output, first.exit);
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
