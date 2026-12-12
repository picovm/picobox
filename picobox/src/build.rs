//! `pbox build`: an image from a Dockerfile, built in pbox, with no
//! docker. Each instruction makes the next layer or changes the config:
//! FROM's image from the store (pulled if missing); a RUN in a new
//! environment of the image so far, its changes then a layer (`Env::changed`,
//! an earlier change's), its journal kept as the build's record; a COPY's layer made
//! on the host from the context. `docs/running.md` has what is supported:
//! the instructions and forms the benchmarks' Dockerfiles use, the rest
//! refused with a message.

mod dockerfile;

use crate::env;
use crate::journal::Header;
use crate::oci::{self, Manifest};
use crate::store;
use dockerfile::{Instruction, command, instructions, words};
use picobox_image::meta::{Meta, ROOT};
use picobox_image::{S_IFDIR, S_IFMT};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Build the image `dockerfile` describes, its COPYs from `context`, the
/// ARGs `build_args` (`K=V`) give; named `tag` if one is given. Each RUN's
/// journal is kept in `builds/<manifest hex>/<line>.journal` of the data
/// directory, beside `from`, the FROM's reference and the digest it
/// resolved to (a build that fails keeps none). Returns the image's
/// manifest digest (hex).
pub fn build(
    data: &Path,
    dockerfile: &Path,
    context: &Path,
    tag: Option<&str>,
    build_args: &[&str],
) -> Result<String, Box<dyn Error>> {
    let tag = tag.map(oci::qualified).transpose()?;
    let text =
        fs::read_to_string(dockerfile).map_err(|e| format!("{}: {e}", dockerfile.display()))?;
    let all = instructions(&text)?;
    if context.join(".dockerignore").exists() {
        return Err(".dockerignore is not supported".into());
    }
    let mut given = HashMap::new();
    for arg in build_args {
        let (k, v) = arg.split_once('=').ok_or(format!("--build-arg {arg}: not K=V"))?;
        given.insert(k.to_owned(), v.to_owned());
    }
    let mut b = Building {
        data,
        context: fs::canonicalize(context)?,
        image: None,
        given,
        args: HashMap::new(),
        workdirs: Vec::new(),
        record: store::aside(&data.join("builds/build")),
    };
    fs::create_dir_all(&b.record)?;
    let built = all.iter().try_for_each(|i| {
        let first = i.args.lines().next().unwrap_or_default();
        eprintln!("pbox build: line {}: {} {first}", i.line, i.keyword);
        b.step(i).map_err(|e| format!("line {}: {}: {e}", i.line, i.keyword).into())
    });
    let named = built.and_then(|()| {
        let hex = b.image.as_mut().ok_or("no FROM")?.store(data)?;
        if let Some(tag) = &tag {
            oci::name_stored(data, tag, &hex)?;
        }
        Ok(hex)
    });
    let hex = match named {
        Ok(hex) => hex,
        Err(e) => {
            let _ = fs::remove_dir_all(&b.record);
            return Err(e);
        }
    };
    let kept = data.join("builds").join(&hex);
    let _ = fs::remove_dir_all(&kept); // an earlier build's of the same image
    fs::rename(&b.record, &kept)?;
    Ok(hex)
}

/// A build under way.
struct Building<'a> {
    data: &'a Path,
    /// The context, its symlinks resolved.
    context: PathBuf,
    /// The image so far: none before FROM.
    image: Option<Manifest>,
    /// `--build-arg`s.
    given: HashMap<String, String>,
    /// The ARGs declared so far, with their values (given, or their
    /// defaults): one scope, before FROM and after.
    args: HashMap<String, String>,
    /// The WORKDIRs given (layer paths), directories though no RUN made them.
    workdirs: Vec<String>,
    /// Where the RUNs' journals go until the image is made.
    record: PathBuf,
}

impl Building<'_> {
    fn step(&mut self, i: &Instruction) -> Result<(), Box<dyn Error>> {
        let args = i.args.as_str();
        let vars = self.vars();
        if i.keyword == "FROM" {
            return self.from(&words(args, &vars)?);
        }
        if i.keyword == "ARG" {
            for arg in words(args, &vars)? {
                let (name, default) = arg.split_once('=').unwrap_or((&arg, ""));
                let value = self.given.get(name).map_or(default, String::as_str);
                self.args.insert(name.into(), value.into());
            }
            return Ok(());
        }
        let image = self.image.as_mut().ok_or("before FROM")?;
        let config = &mut image.config["config"];
        match i.keyword.as_str() {
            "RUN" => return self.run(i.line, args),
            "COPY" => return self.copy(&words(args, &vars)?),
            "ENV" => {
                for word in words(args, &vars)? {
                    let (key, value) = word.split_once('=').ok_or(format!("{word}: not K=V"))?;
                    set_env(config, key, value);
                }
            }
            "WORKDIR" => {
                let [dir] = &words(args, &vars)?[..] else { return Err("one directory".into()) };
                let dir: PathBuf = Path::new(workdir(config)).join(dir).components().collect();
                let dir = dir.to_string_lossy();
                // Made by init if missing, at the next RUN's start or the image's.
                config["WorkingDir"] = dir.as_ref().into();
                self.workdirs.push(dir.trim_start_matches('/').to_owned());
            }
            "USER" => config["User"] = args.into(),
            "ENTRYPOINT" => {
                config["Entrypoint"] = json!(command(args));
                config["Cmd"] = Value::Null; // the base image's goes, as docker's
            }
            _ => return Err("not supported by pbox build".into()),
        }
        Ok(())
    }

    /// The variables an instruction substitutes: the ARGs, the config's
    /// ENV over them.
    fn vars(&self) -> HashMap<String, String> {
        let mut vars = self.args.clone();
        if let Some(image) = &self.image {
            let env = image.config["config"]["Env"].as_array().into_iter().flatten();
            for (k, v) in env.filter_map(|e| e.as_str()?.split_once('=')) {
                vars.insert(k.into(), v.into());
            }
        }
        vars
    }

    fn from(&mut self, words: &[String]) -> Result<(), Box<dyn Error>> {
        let multi_stage = "multi-stage builds are not supported";
        if self.image.is_some() {
            return Err(format!("a second FROM: {multi_stage}").into());
        }
        let [reference] = words else {
            return Err(format!("{}: {multi_stage}, nor FROM's flags", words.join(" ")).into());
        };
        let (hex, _) = store::image(self.data, reference)?;
        eprintln!("pbox build: FROM {reference}: sha256:{hex}");
        fs::write(self.record.join("from"), format!("{reference} sha256:{hex}\n"))?;
        self.image = Some(Manifest::read(self.data, &hex)?);
        Ok(())
    }

    /// The image so far stored: its manifest's hex and its files, mapped.
    fn stored(&mut self) -> Result<(String, Vec<crate::Layer>), Box<dyn Error>> {
        let hex = self.image.as_mut().unwrap().store(self.data)?;
        let layers = store::layers(self.data, &hex)?;
        Ok((hex, layers))
    }

    /// RUN: `args` run in a new environment of the image so far, as its
    /// config's user (by the image's `runuser`), with its variables, the
    /// ARGs no ENV sets, and SOURCE_DATE_EPOCH; what it changed the next
    /// layer. Its journal is `<line>.journal` in the record.
    fn run(&mut self, line: usize, args: &str) -> Result<(), Box<dyn Error>> {
        if args.starts_with("--") {
            return Err("RUN's flags (--mount) are not supported".into());
        }
        let mut argv = command(args);
        let (hex, layers) = self.stored()?;
        let config = oci::config(self.data, &hex)?;
        // No file of its layer newer than the image was made (`oci::changes`),
        // and SOURCE_DATE_EPOCH saying so: Python's compileall then writes
        // .pycs checked by hash, not by their sources' (clamped) times.
        let created = config.created / 1_000_000_000;
        let set =
            |name: &str| config.env.iter().any(|e| e.split_once('=').unwrap_or_default().0 == name);
        let unset = self.args.iter().filter(|(name, _)| !set(name));
        let mut vars: Vec<String> = unset.map(|(k, v)| format!("{k}={v}")).collect();
        vars.push(format!("SOURCE_DATE_EPOCH={created}"));
        let user = self.image.as_ref().unwrap().config["config"]["User"].as_str();
        let user = user.unwrap_or_default().split(':').next().unwrap_or_default();
        if !["", "root", "0"].contains(&user) {
            argv.splice(0..0, ["runuser", "-u", user, "--"].map(String::from));
            // HOME is the user's, as docker sets it, unless an ENV sets it.
            if let Some(home) = home(&layers, user).filter(|_| !set("HOME")) {
                vars.push(format!("HOME={home}"));
            }
        }
        // Its own command: none needed, the RUN is an exec.
        let run = config.run(vec!["true".into()]);
        let journal = self.record.join(format!("{line}.journal"));
        let journal = journal.to_str().ok_or("a data directory not UTF-8")?;
        let opts = env::Options { journal: Some(journal), ..Default::default() };
        one_thread()?;
        let header = Header { image: hex.clone(), run };
        let env = env::start(self.data, &format!("sha256:{hex}"), &layers, header, &opts)?;
        let data = self.data;
        let made = (|| {
            let out = &mut io::stderr(); // stdout is the image's digest
            let err = &mut io::stderr();
            let (code, _) = env.exec("", &argv, &vars, false, Box::new(io::empty()), out, err)?;
            if code != 0 {
                return Err(format!("exit code {code}").into());
            }
            env.changed(|dump, listing| oci::changes(data, &hex, dump, listing, Some(created)))
        })();
        let stopped = env.stop();
        self.image.as_mut().unwrap().push(made?)?;
        Ok(stopped?)
    }

    /// COPY `<src> <dest>`, from the context into a layer the host makes
    /// (`oci::host_files`). A directory's contents go into `dest`; a file
    /// goes to `dest`, or into it if it ends in `/` or `.`, or is a WORKDIR
    /// or a directory of the image. A relative `dest` is from WORKDIR.
    fn copy(&mut self, words: &[String]) -> Result<(), Box<dyn Error>> {
        if words.iter().any(|w| w.starts_with("--")) {
            return Err("COPY's flags (--from: multi-stage builds) are not supported".into());
        }
        let [src, dest] = words else {
            return Err("more than one source is not supported".into());
        };
        let path = fs::canonicalize(self.context.join(src.trim_start_matches('/')))
            .map_err(|e| format!("{src}: {e}"))?;
        if !path.starts_with(&self.context) {
            return Err(format!("{src}: outside the context").into());
        }
        let config = &self.image.as_ref().unwrap().config["config"];
        // `.` and `..` resolved, the root's slash dropped: a layer's path.
        let at: PathBuf = Path::new(workdir(config)).join(dest).components().collect();
        let at = at.to_string_lossy().trim_start_matches('/').to_owned();
        let slash = dest.ends_with('/') || dest == "." || dest.ends_with("/.");
        let named_dir = slash || self.workdirs.contains(&at);
        let into = !path.is_dir() && (named_dir || self.is_dir(&at)?);
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let target = if into { format!("{at}/{name}") } else { at };
        let layer = oci::store_tar(self.data, |out| oci::host_files(&[(path, target)], out))?;
        self.image.as_mut().unwrap().push(layer)
    }

    /// Whether the image so far has a directory at `path` (from the root).
    fn is_dir(&mut self, path: &str) -> Result<bool, Box<dyn Error>> {
        let (_, layers) = self.stored()?;
        let meta = Meta::new(layers.last().unwrap());
        let ino = meta.walk(ROOT, path.as_bytes());
        Ok(ino.is_some_and(|ino| meta.mode(ino) & S_IFMT == S_IFDIR))
    }
}

/// A config's WORKDIR, `/` if it has none.
fn workdir(config: &Value) -> &str {
    config["WorkingDir"].as_str().filter(|d| !d.is_empty()).unwrap_or("/")
}

/// Set variable `key` in a config's Env, in its place if it has one.
fn set_env(config: &mut Value, key: &str, value: &str) {
    let env = &mut config["Env"];
    if !env.is_array() {
        *env = json!([]);
    }
    let list = env.as_array_mut().unwrap();
    let prefix = format!("{key}=");
    let new = format!("{key}={value}");
    match list.iter_mut().find(|e| e.as_str().is_some_and(|e| e.starts_with(&prefix))) {
        Some(old) => *old = new.into(),
        None => list.push(new.into()),
    }
}

/// `user`'s home in `image`'s /etc/passwd, if it has a line.
fn home(image: &[crate::Layer], user: &str) -> Option<String> {
    let passwd = oci::file(image, "etc/passwd")?;
    let passwd = String::from_utf8_lossy(&passwd);
    let line = passwd.lines().find(|line| line.split(':').next() == Some(user))?;
    Some(line.split(':').nth(5)?.to_owned())
}

/// `env::start` forks, so this process must have one thread: an exec's
/// stdin thread (`Env::exec`'s) ends just after its command, so wait for
/// it.
fn one_thread() -> io::Result<()> {
    while fs::read_dir("/proc/self/task")?.count() > 1 {
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

/// Each instruction's effect on the config, and each refused one's
/// message, with no store: a build begun on an image of a config alone.
#[cfg(test)]
mod tests {
    use super::*;

    fn building(context: &Path) -> Building<'_> {
        let config = json!({ "config": { "Env": ["PATH=/bin"], "Cmd": ["sh"] } });
        Building {
            data: Path::new("/nowhere"),
            context: context.to_owned(),
            image: Some(Manifest { manifest: json!({}), config }),
            given: HashMap::from([("V".into(), "given".into())]),
            args: HashMap::new(),
            workdirs: Vec::new(),
            record: PathBuf::new(),
        }
    }

    /// `text`'s instructions, each a step of `b`; the first error, with its keyword.
    fn steps(b: &mut Building, text: &str) -> Result<(), String> {
        for i in instructions(text)? {
            b.step(&i).map_err(|e| format!("{} {e}", i.keyword))?;
        }
        Ok(())
    }

    #[test]
    fn instructions_into_the_config() {
        let mut b = building(Path::new("/nowhere"));
        let text = "ARG V\nARG D=\"d e\"\nENV A=1 B=\"$V $D\" PATH=/x:${PATH}\n\
            WORKDIR /app\nWORKDIR sub/.\nUSER agent\nENTRYPOINT [\"/e\"]\n";
        steps(&mut b, text).unwrap();
        let config = &b.image.as_ref().unwrap().config["config"];
        assert_eq!(config["Env"], json!(["PATH=/x:/bin", "A=1", "B=given d e"]));
        let args = HashMap::from([("V".into(), "given".into()), ("D".into(), "d e".into())]);
        assert_eq!(b.args, args);
        assert_eq!(config["WorkingDir"], "/app/sub");
        assert_eq!(b.workdirs, ["app", "app/sub"], "directories, for a COPY into them");
        assert_eq!(config["User"], "agent");
        assert_eq!(config["Entrypoint"], json!(["/e"]));
        assert_eq!(config["Cmd"], Value::Null, "the base image's CMD, which ENTRYPOINT drops");
        assert!(steps(&mut b, "ENV A=1 B\n").unwrap_err().contains("B: not K=V"));
    }

    /// Each instruction or form pbox build doesn't support ends the build
    /// with a message naming it, before it reaches the store.
    #[test]
    fn refusals() {
        let base = std::env::temp_dir().join(format!("pbox-build-refusals-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let context = base.join("context");
        fs::create_dir_all(&context).unwrap();
        fs::write(base.join("outside"), b"o").unwrap();
        std::os::unix::fs::symlink("..", context.join("up")).unwrap();
        fs::write(context.join("f"), b"f").unwrap();
        let refused = [
            ("FROM busybox AS build", "multi-stage builds are not supported"),
            ("RUN --mount=type=cache,target=/c true", "RUN's flags (--mount)"),
            ("COPY --from=build /a /b", "COPY's flags (--from: multi-stage builds)"),
            ("COPY f g /x/", "more than one source"),
            ("COPY ../outside /x/", "outside the context"),
            ("COPY up/outside /x/", "outside the context"),
            ("COPY missing /x/", "missing: No such file"),
            ("WORKDIR /a /b", "one directory"),
            ("ADD f /x", "ADD not supported"),
            ("CMD [\"sh\"]", "CMD not supported"),
            ("HEALTHCHECK CMD true", "HEALTHCHECK not supported"),
            ("ENV A=${A:-x}", "only ${NAME} is supported"),
        ];
        for (text, why) in refused {
            let mut b = building(&context);
            if text.starts_with("FROM") {
                b.image = None;
            }
            let e = steps(&mut b, text).unwrap_err();
            assert!(e.contains(why), "{text}: {e}");
        }
        let e = steps(&mut building(&context), "FROM busybox").unwrap_err();
        assert!(e.contains("a second FROM: multi-stage builds"), "{e}");
        let mut b = building(&context);
        b.image = None;
        assert!(steps(&mut b, "ENV A=1").unwrap_err().contains("before FROM"));
        fs::write(context.join(".dockerignore"), "x\n").unwrap();
        let dockerfile = context.join("Dockerfile");
        fs::write(&dockerfile, "FROM busybox\n").unwrap();
        let e = build(&base, &dockerfile, &context, None, &[]).unwrap_err().to_string();
        assert!(e.contains(".dockerignore is not supported"), "{e}");
        fs::remove_dir_all(&base).unwrap();
    }
}
