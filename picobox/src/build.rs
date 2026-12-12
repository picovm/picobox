//! `pbox build`: an image from a Dockerfile, built in pbox, with no
//! docker. Each instruction makes the next layer or changes the config:
//! FROM's image from the store (pulled if missing); a RUN in a new
//! environment of the image so far, its changes then a layer (`Env::changed`,
//! an earlier change's), its journal kept as the build's record, from which `replay`
//! makes the layer again; a COPY's layer made on the host from the
//! context. `docs/running.md` has what is supported: the instructions and
//! forms the benchmarks' Dockerfiles use, the rest refused with a message.

mod dockerfile;

use crate::env;
use crate::journal::{self, Header};
use crate::oci::{self, Manifest};
use crate::store;
use dockerfile::{Instruction, command, instructions, words};
use picobox_image::meta::{Meta, ROOT};
use picobox_image::{S_IFDIR, S_IFMT};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Build the image `dockerfile` describes, its COPYs from `context`, the
/// ARGs `build_args` (`K=V`) give; named `tag` if one is given. Its record,
/// kept in `builds/<manifest hex>/` of the data directory (a build that
/// fails keeps none): `from`, the FROM's reference and the digest it
/// resolved to; each RUN's journal, `<line>.journal`; and `runs`, a line a
/// RUN, for `replay`. Returns the image's manifest digest (hex).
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
    let record = store::aside(&data.join("builds/build"));
    fs::create_dir_all(&record)?;
    let built = build_in(data, &all, context, given, &record).and_then(|mut b| {
        let hex = b.image.store(data)?;
        if let Some(tag) = &tag {
            oci::name_stored(data, tag, &hex)?;
        }
        fs::write(record.join("runs"), b.runs.concat())?;
        Ok(hex)
    });
    let hex = match built {
        Ok(hex) => hex,
        Err(e) => {
            let _ = fs::remove_dir_all(&record);
            return Err(e);
        }
    };
    let kept = data.join("builds").join(&hex);
    let _ = fs::remove_dir_all(&kept); // an earlier build's of the same image
    fs::rename(&record, &kept)?;
    Ok(hex)
}

/// The build of `all` up to its image's storing: the ARGs before FROM,
/// FROM, then each instruction a step, logged on stderr as it starts.
fn build_in<'a>(
    data: &'a Path,
    all: &[Instruction],
    context: &Path,
    given: HashMap<String, String>,
    record: &'a Path,
) -> Result<Building<'a>, Box<dyn Error>> {
    let mut args = HashMap::new();
    let mut all = all.iter().inspect(|i| {
        let first = i.args.lines().next().unwrap_or_default();
        eprintln!("pbox build: line {}: {} {first}", i.line, i.keyword);
    });
    let at = |i: &Instruction, e: Box<dyn Error>| format!("line {}: {}: {e}", i.line, i.keyword);
    let from = loop {
        let i = all.next().ok_or("no FROM")?;
        match i.keyword.as_str() {
            "ARG" => {
                let words = words(&i.args, &args)?;
                declare(&mut args, &given, &words)
            }
            "FROM" => break i,
            _ => return Err(at(i, "before FROM".into()).into()),
        }
    };
    let image = self::from(data, &words(&from.args, &args)?, record).map_err(|e| at(from, e))?;
    let context = fs::canonicalize(context)?;
    let mut b = Building {
        data,
        context,
        image,
        given,
        args,
        workdirs: Vec::new(),
        record,
        runs: Vec::new(),
    };
    for i in all {
        b.step(i).map_err(|e| at(i, e))?;
    }
    Ok(b)
}

/// FROM `words`: the image, from the store (pulled if missing), its
/// reference and digest in the record's `from`.
fn from(data: &Path, words: &[String], record: &Path) -> Result<Manifest, Box<dyn Error>> {
    let [reference] = words else {
        let why = "multi-stage builds are not supported, nor FROM's flags";
        return Err(format!("{}: {why}", words.join(" ")).into());
    };
    let (hex, _) = store::image(data, reference)?;
    eprintln!("pbox build: FROM {reference}: sha256:{hex}");
    fs::write(record.join("from"), format!("{reference} sha256:{hex}\n"))?;
    Manifest::read(data, &hex)
}

/// ARG's `words` into `args`: each `K` or `K=default`, its value
/// `--build-arg`'s (`given`), else its default, else empty.
fn declare(args: &mut HashMap<String, String>, given: &HashMap<String, String>, words: &[String]) {
    for arg in words {
        let (name, default) = arg.split_once('=').unwrap_or((arg, ""));
        let value = given.get(name).map_or(default, String::as_str);
        args.insert(name.into(), value.into());
    }
}

/// A build after its FROM.
struct Building<'a> {
    data: &'a Path,
    /// The context, its symlinks resolved.
    context: PathBuf,
    /// The image so far.
    image: Manifest,
    /// `--build-arg`s.
    given: HashMap<String, String>,
    /// The ARGs declared so far, with their values: one scope, before FROM
    /// and after.
    args: HashMap<String, String>,
    /// The WORKDIRs given (layer paths), directories though no RUN made them.
    workdirs: Vec<String>,
    /// Where the RUNs' journals go until the image is made.
    record: &'a Path,
    /// The record's `runs`, a line a RUN: the journal index after its
    /// command, its layer's hex, and its journal's name.
    runs: Vec<String>,
}

impl Building<'_> {
    fn step(&mut self, i: &Instruction) -> Result<(), Box<dyn Error>> {
        let args = i.args.as_str();
        let vars = self.vars();
        let config = &mut self.image.config["config"];
        match i.keyword.as_str() {
            "FROM" => return Err("a second FROM: multi-stage builds are not supported".into()),
            "ARG" => declare(&mut self.args, &self.given, &words(args, &vars)?),
            "RUN" => return self.run(i.line, args, vars),
            "COPY" => return self.copy(&words(args, &vars)?),
            "ENV" => {
                for word in words(args, &vars)? {
                    let (key, value) = word.split_once('=').ok_or(format!("{word}: not K=V"))?;
                    set_env(config, key, value);
                }
            }
            "WORKDIR" => {
                let [dir] = &words(args, &vars)?[..] else { return Err("one directory".into()) };
                let dir = layer_path(config, dir);
                // Made by init if missing, at the next RUN's start or the image's.
                config["WorkingDir"] = format!("/{dir}").into();
                self.workdirs.push(dir);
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
        let env = self.image.config["config"]["Env"].as_array().into_iter().flatten();
        for (k, v) in env.filter_map(|e| e.as_str()?.split_once('=')) {
            vars.insert(k.into(), v.into());
        }
        vars
    }

    /// The image so far stored: its manifest's hex and its files, mapped.
    fn stored(&mut self) -> Result<(String, Vec<crate::Layer>), Box<dyn Error>> {
        let hex = self.image.store(self.data)?;
        let layers = store::layers(self.data, &hex)?;
        Ok((hex, layers))
    }

    /// RUN: `args` run in a new environment of the image so far, with
    /// `vars` (the ARGs and the config's ENV), as the config's USER by the
    /// image's `runuser` (which sets HOME and the rest from /etc/passwd);
    /// what it changed the next layer. Its journal is `<line>.journal` in
    /// the record. A step cached (the same image so far, command and
    /// variables: `builds/cache/<key>`, as docker's layer cache) runs
    /// nothing: its layer and journal are the earlier build's, the layer
    /// made again from the journal (`replay_run`) if it has left the store.
    fn run(
        &mut self,
        line: usize,
        args: &str,
        vars: HashMap<String, String>,
    ) -> Result<(), Box<dyn Error>> {
        if args.starts_with("--") {
            return Err("RUN's flags (--mount) are not supported".into());
        }
        let mut argv = command(args);
        let user = self.image.config["config"]["User"].as_str().unwrap_or_default();
        let user = user.split(':').next().unwrap_or_default();
        if !["", "root", "0"].contains(&user) {
            argv.splice(0..0, ["runuser", "-u", user, "--"].map(String::from));
        }
        let mut vars: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
        vars.sort(); // the same environment, in the same order, every build
        let key = oci::sha256(format!("{}\n{argv:?}\n{vars:?}", self.image.hex()?).as_bytes());
        let cached = self.data.join("builds/cache").join(&key);
        let name = format!("{line}.journal");
        let journal = self.record.join(&name);
        let (at, layer) = match fs::read_to_string(&cached) {
            Ok(entry) => {
                fs::hard_link(cached.with_extension("journal"), &journal)?;
                let fields: Vec<&str> = entry.split(' ').collect();
                let [at, hex, size] = fields[..] else { return Err("a cache entry".into()) };
                let layer = if oci::here(self.data, hex) {
                    eprintln!("pbox build: cached, sha256:{hex}");
                    (hex.to_owned(), size.parse()?)
                } else {
                    eprintln!("pbox build: cached, its layer made again from its journal");
                    self.stored()?; // the image the journal ran on
                    replay_run(self.data, &journal, at.parse()?, hex)?
                };
                (at.parse()?, layer)
            }
            Err(_) => {
                let (at, layer) = self.live(&argv, &vars, &journal)?;
                fs::create_dir_all(cached.parent().unwrap())?;
                // Another build's at once may have made it: the same journal's.
                let _ = fs::hard_link(&journal, cached.with_extension("journal"));
                let entry = format!("{at} {} {}", layer.0, layer.1);
                store::write_aside(&cached, |f| Ok(f.write_all(entry.as_bytes())?))?;
                (at, layer)
            }
        };
        self.runs.push(format!("{at} {} {name}\n", layer.0));
        self.image.push(layer)
    }

    /// `argv` run live in a new environment of the image so far, with
    /// `vars`, journaled to `journal`: the journal index after it, and its
    /// layer.
    fn live(
        &mut self,
        argv: &[String],
        vars: &[String],
        journal: &Path,
    ) -> Result<(u64, (String, u64)), Box<dyn Error>> {
        let (hex, layers) = self.stored()?;
        // Its own command: none needed, the RUN is an exec.
        let run = oci::config(self.data, &hex)?.run(vec!["true".into()]);
        let journal = journal.to_str().ok_or("a data directory not UTF-8")?;
        let opts = env::Options { journal: Some(journal), ..Default::default() };
        one_thread()?;
        let header = Header { image: hex.clone(), run };
        let env = env::start(self.data, &format!("sha256:{hex}"), &layers, header, &opts)?;
        let data = self.data;
        let made = (|| -> Result<_, Box<dyn Error>> {
            let out = &mut io::stderr(); // stdout is the image's digest
            let err = &mut io::stderr();
            let (code, at) = env.exec("", argv, vars, false, Box::new(io::empty()), out, err)?;
            if code != 0 {
                return Err(format!("exit code {code}").into());
            }
            let layer = env.changed(|dump, listing| oci::changes(data, &hex, dump, listing))?;
            Ok((at, layer))
        })();
        let stopped = env.stop();
        let made = made?;
        stopped?;
        Ok(made)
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
        let path = self.context.join(src.trim_start_matches('/'));
        let real = fs::canonicalize(&path).map_err(|e| format!("{src}: {e}"))?;
        if !real.starts_with(&self.context) {
            return Err(format!("{src}: outside the context").into());
        }
        let at = layer_path(&self.image.config["config"], dest);
        let slash = dest.ends_with('/') || dest == "." || dest.ends_with("/.");
        let named_dir = slash || self.workdirs.contains(&at);
        let is_file = !real.is_dir();
        let into = is_file && (named_dir || self.is_dir(&at)?);
        // A symlink copied by its own name, not its target's.
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let target = if into { join(&at, &name) } else { at };
        let mtime = oci::created(&self.image.config) as i64;
        let layer = oci::store_tar(self.data, |out| oci::host_files(&real, &target, mtime, out))?;
        self.image.push(layer)
    }

    /// Whether the image so far has a directory at `path` (a layer path).
    fn is_dir(&mut self, path: &str) -> Result<bool, Box<dyn Error>> {
        let (_, layers) = self.stored()?;
        let meta = Meta::new(layers.last().unwrap());
        let ino = meta.walk(ROOT, path.as_bytes());
        Ok(ino.is_some_and(|ino| meta.mode(ino) & S_IFMT == S_IFDIR))
    }
}

/// `pbox build --replay`: each RUN of the build of manifest `hex` made again
/// from its journal (an environment replayed to the end of its command,
/// `env::replay`, and its changes dumped), and checked to give the layer the
/// build made. So a build is reproduced exactly, its file times too,
/// whatever its commands fetched.
pub fn replay(data: &Path, hex: &str) -> Result<(), Box<dyn Error>> {
    let record = data.join("builds").join(hex);
    let runs = fs::read_to_string(record.join("runs"))?;
    for run in runs.lines() {
        let fields: Vec<&str> = run.split(' ').collect();
        let [at, layer, name] = fields[..] else { return Err(format!("runs: {run:?}").into()) };
        replay_run(data, &record.join(name), at.parse()?, layer)?;
        eprintln!("pbox build: {name}: the same layer, sha256:{layer}");
    }
    Ok(())
}

/// The layer of the RUN `journal` recorded, made again: an environment
/// replayed to journal index `at`, the end of its command (`env::replay`),
/// its changes dumped; an error unless it is `layer`, the build's. Its
/// image (the journal's) must be in the store.
fn replay_run(
    data: &Path,
    journal: &Path,
    at: usize,
    layer: &str,
) -> Result<(String, u64), Box<dyn Error>> {
    let (header, _) = journal::parse(&journal::read(journal)?)?;
    let journal = journal.to_str().ok_or("a data directory not UTF-8")?;
    one_thread()?;
    let env = env::replay(data, journal, at, None)?;
    let made = env.changed(|dump, listing| oci::changes(data, &header.image, dump, listing));
    let stopped = env.stop();
    // The replay's own journal, a branch of the build's.
    let _ = fs::remove_file(format!("{journal}.{}", env.name()));
    let again = made?;
    stopped?;
    if again.0 != layer {
        return Err(
            format!("{journal}: replayed, its layer is {}, the build's {layer}", again.0).into()
        );
    }
    Ok(again)
}

/// `dest` as a layer's path: from a config's WORKDIR if relative, `.` and
/// `..` resolved, without the root's slash.
fn layer_path(config: &Value, dest: &str) -> String {
    let workdir = config["WorkingDir"].as_str().filter(|d| !d.is_empty()).unwrap_or("/");
    let path: PathBuf = Path::new(workdir).join(dest).components().collect();
    path.to_string_lossy().trim_start_matches('/').to_owned()
}

/// `path`'s child `name`, as a layer's path.
fn join(path: &str, name: &str) -> String {
    if path.is_empty() { name.to_owned() } else { format!("{path}/{name}") }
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

/// `env::start` and `env::replay` fork, so this process must have one
/// thread: an exec's stdin thread (`Env::exec`'s) ends just after its
/// command, so wait for it.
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
            image: Manifest { manifest: json!({}), config },
            given: HashMap::from([("V".into(), "given".into())]),
            args: HashMap::new(),
            workdirs: Vec::new(),
            record: Path::new("/nowhere"),
            runs: Vec::new(),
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
        let config = &b.image.config["config"];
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
            ("FROM busybox", "a second FROM: multi-stage builds"),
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
            let e = steps(&mut building(&context), text).unwrap_err();
            assert!(e.contains(why), "{text}: {e}");
        }
        // Refused before FROM, which would pull: each before any store is made.
        let dockerfile = context.join("Dockerfile");
        let before = [
            ("FROM busybox AS build\n", "multi-stage builds are not supported"),
            ("ENV A=1\nFROM busybox\n", "line 1: ENV: before FROM"),
            ("ARG A\n", "no FROM"),
        ];
        for (text, why) in before {
            fs::write(&dockerfile, text).unwrap();
            let e = build(&base, &dockerfile, &context, None, &[]).unwrap_err().to_string();
            assert!(e.contains(why), "{text}: {e}");
        }
        fs::write(context.join(".dockerignore"), "x\n").unwrap();
        let e = build(&base, &dockerfile, &context, None, &[]).unwrap_err().to_string();
        assert!(e.contains(".dockerignore is not supported"), "{e}");
        fs::remove_dir_all(&base).unwrap();
    }
}
