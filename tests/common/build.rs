//! The test programs (tests/syscalls/programs/src/bin, `guest`): cargo
//! builds them for the bare-metal target (Cargo.toml's artifact
//! dependency), and only when they change; here they are linked into one
//! directory, by name (cargo keeps each in a directory of its own).

fn main() {
    let dir = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("guest");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    for (key, path) in std::env::vars() {
        if let Some(name) = key.strip_prefix("CARGO_BIN_FILE_PICOBOX_SYSCALL_PROGRAMS_") {
            std::os::unix::fs::symlink(path, dir.join(name)).unwrap();
        }
    }
    println!("cargo:rustc-env=PICOBOX_GUEST={}", dir.display());
}
