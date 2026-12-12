//! `pbox-images`: the commands of images, `pbox pull`, `load`, `build`,
//! `gc`, `image` and `cp`, which `pbox` (pbox.rs) execs this binary
//! for, with its own arguments, and `pbox run` runs for a pull of an image
//! not here. Apart, so `pbox`, which serves every VM, links none of their
//! code: TLS, HTTP, archives (running.md).

mod args;

use args::{memory, reference, usage, value};
use picobox_host::env::Env;
use picobox_host::{oci, store};
use std::error::Error;
use std::io;
use std::path::Path;
use std::{env, process};

fn main() {
    if let Err(e) = images() {
        eprintln!("pbox: {e}");
        process::exit(1);
    }
}

fn images() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let data = &store::data_dir();
    match args.as_slice() {
        ["pull", image] => {
            let hex = oci::pull(data, reference(image))?;
            store::layers(data, &hex)?;
            println!("sha256:{hex}");
            Ok(())
        }
        // Not a user's: `pbox run`'s, for an image not here whole
        // (`store::local`): pulled if not named here, else its layers
        // converted from their blobs, as a load or build left them.
        ["local", image] => {
            store::image(data, reference(image))?;
            Ok(())
        }
        ["load", image] => oci::load(data, io::stdin().lock(), reference(image)),
        ["build", "--replay", digest] => {
            let hex =
                digest.strip_prefix("sha256:").ok_or(format!("{digest}: not sha256:<hex>"))?;
            picobox_host::build::replay(data, hex)
        }
        ["build", rest @ ..] => {
            let (mut tag, mut file, mut build_args) = (None, None, Vec::new());
            let mut no_cache = false;
            let mut memory = None;
            let mut rest = rest.iter().copied();
            let context = loop {
                match rest.next() {
                    Some("-t") => tag = Some(reference(value(&mut rest))),
                    Some("-f") => file = Some(value(&mut rest)),
                    Some("--build-arg") => build_args.push(value(&mut rest)),
                    Some("--no-cache") => no_cache = true,
                    Some("-m") => memory = Some(self::memory(value(&mut rest))?),
                    Some(context) if !context.starts_with('-') => break Path::new(context),
                    _ => usage(),
                }
            };
            if rest.next().is_some() {
                usage();
            }
            // As docker's: a -f from here, its Dockerfile from the context.
            let dockerfile = &file.map_or_else(|| context.join("Dockerfile"), Into::into);
            let ask = picobox_host::build::Ask {
                dockerfile,
                context,
                build_args: &build_args,
                tag,
                no_cache,
                memory,
            };
            let hex = picobox_host::build::build(data, &ask)?;
            println!("sha256:{hex}");
            Ok(())
        }
        ["gc", rest @ ..] => {
            const MIB: f64 = (1 << 20) as f64;
            let (flags, images): (Vec<&str>, Vec<&str>) =
                rest.iter().partition(|arg| arg.starts_with('-'));
            if flags.iter().any(|flag| !["--dry-run", "--blobs"].contains(flag)) {
                usage();
            }
            let dry_run = flags.contains(&"--dry-run");
            let blobs = flags.contains(&"--blobs");
            let gone = store::gc(data, &images, dry_run, blobs)?;
            for (path, size) in &gone {
                println!("{:>10.1} MiB  {}", *size as f64 / MIB, path.display());
            }
            let total: u64 = gone.iter().map(|(_, size)| size).sum();
            let gib = total as f64 / MIB / 1024.0;
            let done = if dry_run { "would go" } else { "removed" };
            println!("pbox gc: {} files or directories, {gib:.1} GiB, {done}", gone.len());
            Ok(())
        }
        ["image", name, image] => {
            println!("sha256:{}", Env::open(data, name)?.image(reference(image))?);
            Ok(())
        }
        ["cp", from, dest] => {
            let Some((env, path)) = from.split_once(':') else { usage() };
            // As docker cp: into a directory there under the path's name, but
            // a `dir/.`'s contents into it.
            let file_name = Path::new(path).file_name().unwrap_or_default();
            let dest = Path::new(dest);
            let into = dest.is_dir() && !path.ends_with("/.");
            let dest = if into { dest.join(file_name) } else { dest.to_owned() };
            Env::open(data, env)?.download(path, &dest)
        }
        _ => usage(),
    }
}
