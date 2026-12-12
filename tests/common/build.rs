//! The test programs (tests/syscalls/src/bin, `guest`): cargo builds them
//! for the bare-metal target (Cargo.toml's artifact dependency), and only
//! when they change; here they are linked into one directory, by name
//! (cargo keeps each in a directory of its own). A topic's binary
//! (src/bin/<topic>/) is linked once for each of its cases, under the
//! case's name, which picks the case when run (`guest::cases!`); hard
//! links, so /proc/self/exe names the case too.

use std::fs;
use std::path::Path;

fn main() {
    let dir = Path::new(&std::env::var("OUT_DIR").unwrap()).join("guest");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir).unwrap();
    let bins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../syscalls/src/bin");
    for (key, path) in std::env::vars() {
        let Some(name) = key.strip_prefix("CARGO_BIN_FILE_TESTS_SYSCALLS_") else { continue };
        let topic = bins.join(name);
        if !topic.is_dir() {
            fs::hard_link(&path, dir.join(name)).unwrap();
            continue;
        }
        for file in fs::read_dir(topic).unwrap() {
            let file = file.unwrap().path();
            let case = file.file_stem().unwrap();
            let is_case = file.extension().is_some_and(|e| e == "rs") && case != "main";
            if is_case {
                fs::hard_link(&path, dir.join(case)).unwrap();
            }
        }
    }
    println!("cargo:rustc-env=PICOBOX_GUEST={}", dir.display());
}
