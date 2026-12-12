//! Images: removed, and loaded from `docker save`.

use super::*;

/// `pbox gc <image>` removes an image's name and, once no name is left,
/// its layers and blobs, leaving only the layer every image gets on top.
#[test]
fn remove_an_image() {
    let store = own_store("gc");
    let save = program_image(&[]);
    let pbox = |args: &[&str]| on(&store, pbox_command()).args(args).output().unwrap();
    let ran = b"a read of 0 bytes of stdin: 0\n";
    assert!(load(&store, "localhost/built", &save).status.success());
    assert_eq!(pbox(&["run", "localhost/built", "/prog"]).stdout, ran);
    // The same image by another name stays while that name does, as
    // `docker rmi` leaves an image another tag names.
    assert!(load(&store, "localhost/other", &save).status.success());
    assert!(pbox(&["gc", "localhost/other"]).status.success());
    assert_eq!(pbox(&["run", "localhost/built", "/prog"]).stdout, ran);
    assert!(!pbox(&["run", "localhost/other", "/prog"]).status.success(), "a removed name ran");
    // A flag is refused (gc takes none), the image still running after.
    assert_eq!(pbox(&["gc", "--dry-run", "localhost/built"]).status.code(), Some(2));
    assert_eq!(pbox(&["run", "localhost/built", "/prog"]).stdout, ran);
    // An older version's directories are every image's, which only a bare
    // gc removes.
    let old = [store.join("layers/1"), store.join("meta/1.2")];
    let aged = std::time::SystemTime::now() - picobox_host::store::GRACE * 2;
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
        left(picobox_host::store::layer_path(&store, "")),
        Vec::<String>::new(),
        "a layer is left"
    );
    // Our layer, which every image gets, stays, kept by pbox's init digest.
    let made = left(picobox_host::store::meta_path(&store, ""));
    let ours = made.first().filter(|name| name.starts_with("ours-")).expect("our layer");
    assert_eq!(made, [ours.clone(), format!("{ours}.json")], "metadata is left");
    assert_eq!(left(picobox_host::oci::blob(&store, "")), Vec::<String>::new(), "a blob is left");
    assert!(!pbox(&["run", "localhost/built", "/prog"]).status.success(), "a removed image ran");
    assert!(!pbox(&["gc", "localhost/built"]).status.success(), "no such image, removed");
    assert!(pbox(&["gc"]).status.success());
    assert!(old.iter().all(|dir| !dir.exists()), "a bare gc left older versions'");
    std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
}

/// An image of a static test program (`/prog`, a layer of its own), then
/// the layers `more`, as docker save writes it.
fn program_image(more: &[Vec<u8>]) -> Vec<u8> {
    let program = std::fs::read(picobox_tests::guest("zeroread"));
    let program = program.unwrap();
    let mut layer = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(program.len() as u64);
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    layer.append_data(&mut header, "prog", &program[..]).unwrap();
    let layer = layer.into_inner().unwrap();
    let config = b"{}".to_vec();
    let layers: Vec<Vec<u8>> = [layer].into_iter().chain(more.iter().cloned()).collect();
    let hexes: Vec<String> = layers.iter().map(|l| picobox_host::oci::sha256(l)).collect();
    let config_hex = picobox_host::oci::sha256(&config);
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
    let hex = &picobox_host::oci::sha256(&manifest);
    let size = manifest.len();
    let blobs = hexes.iter().zip(layers).chain([(&config_hex, config), (hex, manifest)]);
    let files = blobs.map(|(hex, bytes)| (format!("blobs/sha256/{hex}"), bytes));
    docker_save(&media_type, hex, size, &files.collect::<Vec<_>>())
}

/// A loaded image whose layer the load left a blob (docker's empty layer,
/// 1024 zero bytes) runs: `pbox-images local` converts it, pulling nothing.
#[test]
fn a_loaded_layer_left_a_blob_converts_at_its_run() {
    let store = own_store("converted");
    let save = program_image(&[vec![0; 1024]]);
    assert!(load(&store, "localhost/empty-layer", &save).status.success());
    let mut run = on(&store, pbox_command());
    run.env("ALL_PROXY", "http://127.0.0.1:9");
    let ran = run.args(["run", "localhost/empty-layer", "/prog"]).output().unwrap();
    let err = String::from_utf8_lossy(&ran.stderr);
    assert_eq!(ran.stdout, b"a read of 0 bytes of stdin: 0\n", "{err}");
    assert!(err.contains("converting a layer") && !err.contains("pulling"), "{err}");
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

/// `pbox load reference` of `save`, on its stdin, into the data directory `store`.
fn load(store: &std::path::Path, reference: &str, save: &[u8]) -> std::process::Output {
    let mut load = on(store, pbox_command());
    load.args(["load", reference]);
    load.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = load.spawn().map(Owned::new).unwrap();
    child.stdin.take().unwrap().write_all(save).unwrap();
    child.wait_with_output().unwrap()
}

/// A loaded image's manifest is checked as a pull checks one: one without
/// layers or a config (here `{}`) fails `pbox load` with a message, not a
/// panic, and names nothing.
#[test]
fn a_bad_manifest_fails_the_load() {
    let store = own_store("bad-manifest");
    let manifest = b"{}";
    let hex = picobox_host::oci::sha256(manifest);
    let files = vec![(format!("blobs/sha256/{hex}"), manifest.to_vec())];
    let media_type = serde_json::json!("application/vnd.oci.image.manifest.v1+json");
    let loaded = load(&store, "localhost/bad", &docker_save(&media_type, &hex, 2, &files));
    let why = String::from_utf8_lossy(&loaded.stderr);
    assert_eq!(loaded.status.code(), Some(1), "{why}");
    assert!(why.contains("manifest without"), "{why}");
    assert_eq!(picobox_host::oci::resolve(&store, "localhost/bad").unwrap(), None, "named");
    std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
}

/// A load named with a digest (`name@sha256:...`) is of that manifest:
/// one of another fails and names nothing; the manifest's own is named.
#[test]
fn a_pinned_load_is_of_its_digest() {
    let store = own_store("pinned-load");
    let sha256 = picobox_host::oci::sha256;
    let config = br#"{"config":{}}"#;
    let manifest = format!(r#"{{"layers":[],"config":{{"digest":"sha256:{}"}}}}"#, sha256(config));
    let hex = sha256(manifest.as_bytes());
    let files = vec![
        (format!("blobs/sha256/{}", sha256(config)), config.to_vec()),
        (format!("blobs/sha256/{hex}"), manifest.clone().into_bytes()),
    ];
    let media_type = serde_json::json!("application/vnd.oci.image.manifest.v1+json");
    let save = docker_save(&media_type, &hex, manifest.len(), &files);
    let other = format!("localhost/pinned@sha256:{}", sha256(b"other"));
    let loaded = load(&store, &other, &save);
    let why = String::from_utf8_lossy(&loaded.stderr);
    assert_eq!(loaded.status.code(), Some(1), "{why}");
    assert!(why.contains(&format!("what was loaded is sha256:{hex}")), "{why}");
    assert_eq!(picobox_host::oci::resolve(&store, &other).unwrap(), None, "named");
    let own = format!("localhost/pinned@sha256:{hex}");
    let loaded = load(&store, &own, &save);
    assert!(loaded.status.success(), "{}", String::from_utf8_lossy(&loaded.stderr));
    assert_eq!(picobox_host::oci::resolve(&store, &own).unwrap(), Some(hex));
    std::fs::remove_dir_all(store.parent().unwrap()).unwrap();
}
