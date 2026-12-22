//! Images: removed, and loaded from `docker save`.

use super::*;

/// `pbox gc <image>` removes an image's name and, once no name is left,
/// its layers and blobs, leaving only the layer every image gets on top.
/// (And a load that fails says why.)
#[test]
fn remove_an_image() {
    let store = own_store("gc");
    let save = program_image(&[]);
    let pbox = |args: &[&str]| on(&store, pbox_command()).args(args).output().unwrap();
    let ran = b"a read of 0 bytes of stdin: 0\n";
    assert!(load(&store, "localhost/built", &save).status.success());
    assert_eq!(pbox(&["run", "localhost/built", "/zeroread"]).stdout, ran);
    // A load of what isn't a docker save fails with its message, exit 1,
    // not a panic (picobox-oci's tests check what a load refuses).
    let refused = load(&store, "localhost/none", b"");
    let why = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{why}");
    assert!(why.contains("no index.json"), "{why}");
    // The same image by another name stays while that name does, as
    // `docker rmi` leaves an image another tag names.
    assert!(load(&store, "localhost/other", &save).status.success());
    assert!(pbox(&["gc", "localhost/other"]).status.success());
    assert_eq!(pbox(&["run", "localhost/built", "/zeroread"]).stdout, ran);
    assert!(!pbox(&["run", "localhost/other", "/zeroread"]).status.success(), "a removed name ran");
    // A flag is refused (gc takes none), the image still running after.
    assert_eq!(pbox(&["gc", "--dry-run", "localhost/built"]).status.code(), Some(2));
    assert_eq!(pbox(&["run", "localhost/built", "/zeroread"]).stdout, ran);
    // An older version's directories are every image's, which only a bare
    // gc removes.
    let old = [store.join("layers/1"), store.join("meta/1.2")];
    let aged = std::time::SystemTime::now() - picobox_runtime::store::GRACE * 2;
    for dir in &old {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::File::open(dir).unwrap().set_modified(aged).unwrap(); // past gc's grace
    }
    assert!(pbox(&["gc", "localhost/built"]).status.success());
    assert!(old.iter().all(|dir| dir.exists()), "gc of an image took older versions'");
    let left = |dir: std::path::PathBuf| -> Vec<String> {
        let files = std::fs::read_dir(dir).unwrap();
        let mut left: Vec<String> =
            files.map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        left
    };
    assert_eq!(
        left(picobox_runtime::store::layer_path(&store, "")),
        Vec::<String>::new(),
        "a layer is left"
    );
    // Our layer, which every image gets, stays, kept by pbox's init digest.
    let made = left(picobox_runtime::store::meta_path(&store, ""));
    let ours = made.first().filter(|name| name.starts_with("ours-")).expect("our layer");
    assert_eq!(made, [ours.clone(), format!("{ours}.json")], "metadata is left");
    assert_eq!(
        left(picobox_runtime::image::blob(&store, "")),
        Vec::<String>::new(),
        "a blob is left"
    );
    assert!(
        !pbox(&["run", "localhost/built", "/zeroread"]).status.success(),
        "a removed image ran"
    );
    assert!(!pbox(&["gc", "localhost/built"]).status.success(), "no such image, removed");
    assert!(pbox(&["gc"]).status.success());
    assert!(old.iter().all(|dir| !dir.exists()), "a bare gc left older versions'");
    std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
}

/// An image of a static test program (`/zeroread`, a layer of its own), then
/// the layers `more`, as docker save writes it.
fn program_image(more: &[Vec<u8>]) -> Vec<u8> {
    let program = std::fs::read(tests_common::guest("zeroread"));
    let program = program.unwrap();
    let mut layer = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(program.len() as u64);
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    layer.append_data(&mut header, "zeroread", &program[..]).unwrap();
    let layer = layer.into_inner().unwrap();
    let config = b"{}".to_vec();
    let layers: Vec<Vec<u8>> = [layer].into_iter().chain(more.iter().cloned()).collect();
    let hexes: Vec<String> = layers.iter().map(|l| picobox_oci::sha256(l)).collect();
    let config_hex = picobox_oci::sha256(&config);
    let media_type = serde_json::json!("application/vnd.oci.image.manifest.v1+json");
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": media_type,
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": format!("sha256:{config_hex}")},
        "layers": hexes.iter().map(|hex| serde_json::json!({
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": format!("sha256:{hex}")})).collect::<Vec<_>>(),
    });
    let manifest = manifest.to_string().into_bytes();
    let hex = &picobox_oci::sha256(&manifest);
    let size = manifest.len();
    let blobs = hexes.iter().zip(layers).chain([(&config_hex, config), (hex, manifest)]);
    let files = blobs.map(|(hex, bytes)| (format!("blobs/sha256/{hex}"), bytes));
    docker_save(&media_type, hex, size, &files.collect::<Vec<_>>())
}

/// A loaded image with docker's empty layer (1024 zero bytes), which no
/// header marks a layer, runs, pulling nothing; with its
/// metadata and our layer gone (a format's bump), a run has `pbox-oci local` write them
/// again, pulling nothing.
#[test]
fn a_loaded_empty_layer_runs() {
    let store = own_store("converted");
    let save = program_image(&[vec![0; 1024]]);
    assert!(load(&store, "localhost/empty-layer", &save).status.success());
    for _ in 0..2 {
        let mut run = on(&store, pbox_command());
        run.env("ALL_PROXY", "http://127.0.0.1:9");
        let ran = run.args(["run", "localhost/empty-layer", "/zeroread"]).output().unwrap();
        let err = String::from_utf8_lossy(&ran.stderr);
        assert_eq!(ran.stdout, b"a read of 0 bytes of stdin: 0\n", "{err}");
        assert!(!err.contains("pulling"), "{err}");
        std::fs::remove_dir_all(store.join("meta")).unwrap();
    }
    std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
}

/// A build FROM scratch is the first thing a data directory sees: its
/// blob directory made by the build, not by a pull before it.
#[test]
fn a_build_from_scratch_on_a_new_data_directory() {
    let store = own_store("scratch");
    let context = store.parent().unwrap().join("context");
    std::fs::create_dir_all(&context).unwrap();
    std::fs::write(context.join("Dockerfile"), "FROM scratch\nCOPY f /f\n").unwrap();
    std::fs::write(context.join("f"), "f").unwrap();
    let mut build = on(&store, pbox_command());
    let built = build.args(["build", context.to_str().unwrap()]).output().unwrap();
    let err = String::from_utf8_lossy(&built.stderr);
    assert!(built.status.success(), "{err}");
    std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
}

/// What `docker save` writes: an OCI layout as a tar, `files` its blobs
/// (each `blobs/sha256/<hex>` and its bytes) and its index naming manifest
/// `hex` (`size` bytes, of `media_type`).
fn docker_save(
    media_type: &serde_json::Value,
    hex: &str,
    size: usize,
    files: &[(String, Vec<u8>)],
) -> Vec<u8> {
    let descriptor = serde_json::json!({"mediaType": media_type, "digest": format!("sha256:{hex}"), "size": size});
    let index = serde_json::json!({"manifests": [descriptor]}).to_string();
    let mut save = tar::Builder::new(Vec::new());
    for (path, bytes) in files.iter().chain([&("index.json".into(), index.into_bytes())]) {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        save.append_data(&mut header, path, &bytes[..]).unwrap();
    }
    save.into_inner().unwrap()
}

/// A data directory of `name`'s alone, `<tmp>/pbox-<name>-<pid>/picobox`.
fn own_store(name: &str) -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!("pbox-{name}-{}", std::process::id()));
    home.join("picobox")
}

/// `command` with the data directory `store` (an `own_store`).
fn on(store: &std::path::Path, mut command: Command) -> Command {
    command.env("XDG_DATA_HOME", store.parent().unwrap());
    command
}

/// `pbox import-image reference` of `save`, on its stdin, into the data directory `store`.
fn load(store: &std::path::Path, reference: &str, save: &[u8]) -> std::process::Output {
    let mut load = on(store, pbox_command());
    load.args(["import-image", reference]);
    load.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = load.spawn().map(Owned::new).unwrap();
    child.stdin.take().unwrap().write_all(save).unwrap();
    child.wait_with_output().unwrap()
}
