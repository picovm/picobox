//! `pbox build`: an image from a Dockerfile, built in pbox, with no
//! docker. Each instruction makes the next layer or changes the config:
//! FROM's image from the store (pulled if missing); a RUN in a new
//! environment of the image so far, its changes then a layer
//! (`Env::changed`), cached as docker's are, with its journal to make the
//! layer again if the store lost it; a COPY the same, its sources put in
//! that environment from the context, or with `--from` from an
//! environment of an earlier stage or another image.
//! `docs/running.md` has what is supported: the instructions and forms
//! agent benchmarks' Dockerfiles use, the rest refused with a message.

mod parse;

use crate::layer::{Manifest, changes_then_stop, name_stored};
use crate::sha256;
use parse::{Instruction, command, instructions, words};
use picobox_runtime::Exec;
use picobox_runtime::env::{self, ExecOptions, Exited, Source};
use picobox_runtime::image::{forget, is_here, qualified};
use picobox_runtime::journal;
use picobox_runtime::store::{aside, step_cache};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{self, Stdio};

/// What `pbox build` is asked: the Dockerfile, the context its COPYs read,
/// the ARGs its `--build-arg`s give (`K=V`), the name `-t` gives it, and
/// whether `--no-cache` runs every RUN.
pub struct Ask<'a> {
    pub dockerfile: &'a Path,
    pub context: &'a Path,
    pub build_args: &'a [&'a str],
    pub tag: Option<&'a str>,
    pub no_cache: bool,
    /// `-m`: each RUN's RAM, in bytes (none: `pbox run`'s default).
    pub memory: Option<u64>,
}

/// Build the image `ask` describes: its manifest digest (hex). Each RUN's
/// journal, `<line>.journal`, goes in a directory of its own under
/// `builds/` until the build ends; a build that fails keeps it as
/// `builds/failed/<build>/`, a failed RUN's journal among it. Its RUNs
/// are the `pbox` beside this binary's, which keeps its environments in
/// `store::data_dir()`: `data` is that.
pub fn build(data: &Path, ask: &Ask) -> Result<String, Box<dyn Error>> {
    let tag = ask.tag.map(qualified).transpose()?;
    let dockerfile = ask.dockerfile;
    let text =
        fs::read_to_string(dockerfile).map_err(|e| format!("{}: {e}", dockerfile.display()))?;
    let all = instructions(&text)?;
    if ask.context.join(".dockerignore").exists() {
        return Err(".dockerignore is not supported".into());
    }
    let mut given = HashMap::new();
    for arg in ask.build_args {
        let (k, v) = arg.split_once('=').ok_or(format!("--build-arg {arg}: not K=V"))?;
        given.insert(k.to_owned(), v.to_owned());
    }
    let record = aside(&data.join("builds/build"));
    fs::create_dir_all(&record)?;
    // A build FROM scratch may be the data directory's first: no pull made it.
    fs::create_dir_all(data.join("oci/blobs/sha256"))?;
    // Each stage's image so far, named as each step makes it
    // (`Building::push`), so that no `pbox gc` at once takes it; forgotten
    // as the build ends.
    let build = record.file_name().unwrap().to_string_lossy().into_owned();
    let name = format!("localhost/pbox-build/{build}");
    let stages = all.iter().filter(|i| i.keyword == "FROM").count();
    let built = (|| -> Result<String, Box<dyn Error>> {
        let mut all = all.iter().inspect(|i| {
            let first = i.args.lines().next().unwrap_or_default();
            eprintln!("pbox build: line {}: {} {first}", i.line, i.keyword);
        });
        let at =
            |i: &Instruction, e: Box<dyn Error>| format!("line {}: {}: {e}", i.line, i.keyword);
        let mut globals = HashMap::new();
        let first = loop {
            let i = all.next().ok_or("no FROM")?;
            match i.keyword.as_str() {
                "ARG" => {
                    let words = words(&i.args, &globals)?;
                    let declared = declare(&mut globals, &given, &HashMap::new(), &words);
                    declared.map_err(|e| at(i, e))?;
                }
                "FROM" => break i,
                _ => return Err(at(i, "before FROM".into()).into()),
            }
        };
        let context = fs::canonicalize(ask.context)?;
        let mut b = Building {
            data,
            context,
            image: scratch(),
            stage: None,
            stages: Vec::new(),
            given,
            globals,
            args: HashMap::new(),
            workdirs: Vec::new(),
            record: &record,
            no_cache: ask.no_cache,
            memory: ask.memory,
            name: name.clone(),
        };
        b.from(&first.args).map_err(|e| at(first, e))?;
        for i in all {
            let done = match i.keyword.as_str() {
                "FROM" => b.end().and_then(|()| b.from(&i.args)),
                _ => b.step(i),
            };
            done.map_err(|e| at(i, e))?;
        }
        let (hex, _) = b.image.store(data)?;
        if let Some(tag) = &tag {
            name_stored(data, tag, &hex)?;
        }
        Ok(hex)
    })();
    for n in 0..stages {
        let _ = forget(data, &format!("{name}-{n}")); // the image tagged, or not wanted
    }
    let hex = built.inspect_err(|_| {
        // Kept, a failed RUN's journal among it: its replay is the failure.
        let failed = data.join("builds/failed").join(&build);
        let kept =
            fs::create_dir_all(failed.parent().unwrap()).and_then(|_| fs::rename(&record, failed));
        if kept.is_err() {
            let _ = fs::remove_dir_all(&record);
        }
    })?;
    // Each RUN's journal is the step cache's now (`remember`).
    let _ = fs::remove_dir_all(&record);
    Ok(hex)
}

/// `FROM scratch`'s image: no layers, an empty config.
fn scratch() -> Manifest {
    let media = "application/vnd.oci.image.config.v1+json";
    let manifest = json!({ "schemaVersion": 2, "config": { "mediaType": media }, "layers": [] });
    let rootfs = json!({ "type": "layers", "diff_ids": [] });
    let config = json!({ "architecture": "amd64", "os": "linux", "config": {}, "rootfs": rootfs });
    Manifest { manifest, config }
}

/// ARG's `words` into `args`: each `K` or `K=default`, its value
/// `--build-arg`'s (`given`), else its default, else for `K` alone the
/// global ARG's (`globals`, those before the first FROM) unless empty,
/// else the value it has (declared before, here or in the stage this one
/// is FROM, kept as BuildKit's), else empty. BuildKit's platform ARGs
/// are refused.
fn declare(
    args: &mut HashMap<String, String>,
    given: &HashMap<String, String>,
    globals: &HashMap<String, String>,
    words: &[String],
) -> Result<(), Box<dyn Error>> {
    for arg in words {
        // A global ARG with no value is empty here, nil in BuildKit.
        let global = globals.get(arg).filter(|global| !global.is_empty());
        let (name, default) = match arg.split_once('=') {
            Some((name, default)) => (name, Some(default)),
            None => (arg.as_str(), global.or(args.get(arg)).map(String::as_str)),
        };
        // BuildKit gives these the build's platform; here they would be empty.
        if PLATFORM_ARGS.contains(&name) {
            return Err(format!("{name}: BuildKit's platform ARGs are not supported").into());
        }
        let value = given.get(name).map(String::as_str).or(default).unwrap_or_default();
        args.insert(name.into(), value.into());
    }
    Ok(())
}

const PLATFORM_ARGS: [&str; 8] = [
    "TARGETPLATFORM",
    "TARGETOS",
    "TARGETARCH",
    "TARGETVARIANT",
    "BUILDPLATFORM",
    "BUILDOS",
    "BUILDARCH",
    "BUILDVARIANT",
];

/// Whether layer path `path` is one of `ours` (`ours::paths`), under one,
/// or above one: a stage's metadata has our layer's files over the image's
/// own, where docker's image has its own, so a COPY --from through them is
/// refused.
fn is_through_ours(path: &str, ours: &[String]) -> bool {
    let under = |a: &str, b: &str| a == b || a.starts_with(&format!("{b}/"));
    path.is_empty() || ours.iter().any(|ours| under(path, ours) || under(ours, path))
}

/// A stage ended: its name (`AS`, lowercased), its image's manifest hex,
/// and its ARGs and WORKDIRs, which a stage FROM it starts with.
struct Stage {
    name: Option<String>,
    hex: String,
    args: HashMap<String, String>,
    workdirs: Vec<String>,
}

/// A build after its FROM.
struct Building<'a> {
    data: &'a Path,
    /// The context, its symlinks resolved.
    context: PathBuf,
    /// The stage's image so far.
    image: Manifest,
    /// The stage's name (`AS`, lowercased).
    stage: Option<String>,
    /// The stages ended, numbered from 0.
    stages: Vec<Stage>,
    /// `--build-arg`s.
    given: HashMap<String, String>,
    /// The ARGs declared before the first FROM, with their values: FROM's
    /// alone, and a stage's once it declares them.
    globals: HashMap<String, String>,
    /// The ARGs the stage declared so far, or the stage it is FROM, with
    /// their values.
    args: HashMap<String, String>,
    /// The stage's WORKDIRs (layer paths), its own or the stage's it is
    /// FROM: directories though no RUN made them.
    workdirs: Vec<String>,
    /// Where the RUNs' journals go until the image is made.
    record: &'a Path,
    /// `--no-cache`: every step is made again (and cached for the next build).
    no_cache: bool,
    /// `-m`: each RUN's RAM.
    memory: Option<u64>,
    /// `localhost/pbox-build/<build>`, whose `-<n>` names stage `n`'s
    /// image so far until the build ends (`stage_name`).
    name: String,
}

impl Building<'_> {
    /// FROM `args`, a stage begun: its base an earlier stage's image (by
    /// name), none (`scratch`), or an image from the store, pulled if
    /// missing (`resolved`). Its words see the global ARGs alone.
    fn from(&mut self, args: &str) -> Result<(), Box<dyn Error>> {
        let words = words(args, &self.globals)?;
        let (reference, stage) = match &words[..] {
            [reference] => (reference, None),
            [reference, as_, name] if as_.eq_ignore_ascii_case("as") => {
                (reference, Some(name.to_lowercase()))
            }
            _ => return Err(format!("{}: FROM's flags are not supported", words.join(" ")).into()),
        };
        if stage.is_some() && self.stages.iter().any(|s| s.name == stage) {
            return Err(format!("{}: a duplicate stage name", words[2]).into());
        }
        let earlier = self.stages.iter().find(|s| s.name == Some(reference.to_lowercase()));
        self.args = earlier.map_or_default(|earlier| earlier.args.clone());
        self.workdirs = earlier.map_or_default(|earlier| earlier.workdirs.clone());
        self.image = match earlier {
            Some(earlier) => Manifest::read(self.data, &earlier.hex)?,
            None if reference == "scratch" => scratch(),
            None => {
                let image = Manifest::read(self.data, &self.resolved(reference)?)?;
                let onbuild = image.config["config"]["OnBuild"].as_array();
                if onbuild.is_some_and(|triggers| !triggers.is_empty()) {
                    return Err(format!("{reference}: ONBUILD triggers are not supported").into());
                }
                image
            }
        };
        self.stage = stage;
        Ok(())
    }

    /// The stage ended at the next FROM: its image stored, converted and
    /// named, for a later FROM or COPY --from.
    fn end(&mut self) -> Result<(), Box<dyn Error>> {
        let hex = self.store_named()?;
        let args = std::mem::take(&mut self.args);
        let workdirs = std::mem::take(&mut self.workdirs);
        self.stages.push(Stage { name: self.stage.take(), hex, args, workdirs });
        Ok(())
    }

    /// The image so far stored and converted (`Manifest::store`), and
    /// named as the stage's (`stage_name`): its manifest's hex.
    fn store_named(&mut self) -> Result<String, Box<dyn Error>> {
        let (hex, _) = self.image.store(self.data)?;
        name_stored(self.data, &self.stage_name()?, &hex)?;
        Ok(hex)
    }

    /// The name of this stage's image so far, `<name>-<n>`.
    fn stage_name(&self) -> Result<String, Box<dyn Error>> {
        qualified(&format!("{}-{}", self.name, self.stages.len()))
    }

    /// The image `reference` names, from the store (pulled if missing):
    /// its manifest hex.
    fn resolved(&self, reference: &str) -> Result<String, Box<dyn Error>> {
        let (hex, _) = crate::image(self.data, reference)?;
        eprintln!("pbox build: {reference}: sha256:{hex}");
        Ok(hex)
    }

    fn step(&mut self, i: &Instruction) -> Result<(), Box<dyn Error>> {
        let args = i.args.as_str();
        let vars = self.vars();
        let config = &mut self.image.config["config"];
        match i.keyword.as_str() {
            "ARG" => declare(&mut self.args, &self.given, &self.globals, &words(args, &vars)?)?,
            "RUN" => return self.run(i.line, args, &vars),
            "COPY" => return self.copy(i.line, &words(args, &vars)?),
            "ENV" => {
                let mut env = serde_json::from_value(config["Env"].take()).unwrap_or_default();
                for word in words(args, &vars)? {
                    let (key, value) = word.split_once('=').ok_or(format!("{word}: not K=V"))?;
                    picobox_runtime::set_var(&mut env, key, value);
                }
                config["Env"] = json!(env);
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

    /// The image with `layer` more (as `store_layer`
    /// gives it), its manifest and config stored and named as the stage's
    /// (`stage_name`), so that a `pbox gc` at once keeps them.
    fn push(&mut self, layer: (String, u64)) -> Result<(), Box<dyn Error>> {
        self.image.push(layer)?;
        let hex = self.image.put(self.data)?;
        name_stored(self.data, &self.stage_name()?, &hex)
    }

    /// RUN: `args` run in a new environment of the image so far, with
    /// `vars`, as the config's USER; what it changed the next layer, its
    /// journal `<line>.journal` in the record. Cached as BuildKit caches it:
    /// by the image so far, the command and its variables, not what the
    /// command fetches; a hit runs nothing (`cached`).
    fn run(
        &mut self,
        line: usize,
        args: &str,
        vars: &HashMap<String, String>,
    ) -> Result<(), Box<dyn Error>> {
        if args.starts_with("--") {
            return Err("RUN's flags (--mount) are not supported".into());
        }
        let argv = command(args);
        let mut vars: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
        vars.sort(); // the same environment, in the same order, every build
        let key = sha256(format!("{}\n{argv:?}\n{vars:?}", self.image.hex()?).as_bytes());
        let user = self.image.config["config"]["User"].as_str().unwrap_or_default().to_owned();
        let command = Exec { cwd: String::new(), user, argv, env: vars };
        // Where `build` keeps its journal if it fails, with the image it ran on.
        let record = self.record.file_name().unwrap();
        let kept = self.data.join("builds/failed").join(record).join(journal_name(line));
        self.in_vm(line, &key, |_, env| {
            let out = &mut io::stderr(); // stdout is the image's digest
            let err = &mut io::stderr();
            match env.exec(&command, ExecOptions::default(), out, err)? {
                Exited { code: 0, index, .. } => Ok(index),
                Exited { code, .. } => {
                    Err(format!("exit code {code}; its journal: {}", kept.display()).into())
                }
            }
        })
    }

    /// A step's layer, pushed: the one cached at `key` (`cached`), or else
    /// what `put` does in a new environment of the image so far, journaled
    /// to `journal_name(line)` in the record (`put` gives the journal's index
    /// after it), its changes the layer (`changes_then_stop`), cached with
    /// the journal and that index, so a layer the store lost is replayed.
    fn in_vm(
        &mut self,
        line: usize,
        key: &str,
        put: impl FnOnce(&Self, &env::Env) -> Result<u64, Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        let journal = self.record.join(journal_name(line));
        let cached = step_cache(self.data).join(key);
        if let Some(layer) = self.cached(&cached, &journal)? {
            return self.push(layer);
        }
        self.store_named()?;
        let journal_arg = journal.to_str().ok_or("a data directory not UTF-8")?;
        let (mut server, env) = self.start(&self.stage_name()?, Some(journal_arg))?;
        let layer = match put(self, &env) {
            Ok(at) => changes_then_stop(self.data, &env).map(|layer| (at, layer)),
            Err(e) => {
                let _ = env.stop();
                Err(e)
            }
        };
        if layer.is_err() {
            let _ = server.kill(); // its stop perhaps among what failed
        }
        server.wait()?;
        let (at, layer) = layer?;
        remember(&cached, &format!("{at} {} {}", layer.0, layer.1), &journal)?;
        self.push(layer)
    }

    /// The step cached at `cached`: the layer, its journal linked at
    /// `journal`, its layer made again from it (`replay_step`) if the store
    /// lost it; a replay that fails fails the build. None if none is cached
    /// (or `--no-cache`).
    fn cached(
        &mut self,
        cached: &Path,
        journal: &Path,
    ) -> Result<Option<(String, u64)>, Box<dyn Error>> {
        let entry = fs::read_to_string(cached.join("entry")).ok().filter(|_| !self.no_cache);
        let Some(entry) = entry else { return Ok(None) };
        let fields: Vec<&str> = entry.split(' ').collect();
        let [at, hex, size] = fields[..] else { panic!("a cache entry: {entry}") };
        let at: u64 = at.parse()?;
        fs::hard_link(cached.join("journal"), journal)?;
        if is_here(self.data, hex) {
            eprintln!("pbox build: cached, sha256:{hex}");
            return Ok(Some((hex.to_owned(), size.parse()?)));
        }
        eprintln!("pbox build: cached, its layer made again from its journal");
        self.image.put(self.data)?; // the image it ran on, which a `pbox gc` may have taken
        Ok(Some(replay_step(self.data, journal, at as usize, hex)?))
    }

    /// A new environment of `image` (the stage's so far by its name, as
    /// `store_named` names it), journaled to `journal` if given, with the
    /// build's `-m`: its server, to wait for, and the environment.
    fn start(
        &self,
        image: &str,
        journal: Option<&str>,
    ) -> Result<(process::Child, env::Env), Box<dyn Error>> {
        let owner = process::id().to_string();
        let memory = self.memory.map(|bytes| bytes.to_string());
        // Its own command: none needed, each step an exec.
        let mut args = vec!["run", "-d", "--end-with", &owner, "--entrypoint", "true"];
        if let Some(journal) = journal {
            args.extend(["--journal", journal]);
        }
        if let Some(bytes) = &memory {
            args.extend(["-m", bytes]);
        }
        args.push(image);
        pbox(self.data, &args)
    }

    /// COPY `[--from=<source>] <src>... <dest>`, put in an environment of
    /// the image so far (`in_vm`): from the context, or from `<source>`'s
    /// image (`copy_from`).
    /// More than one `<src>` needs a `<dest>` ending in `/`, as docker's.
    fn copy(&mut self, line: usize, words: &[String]) -> Result<(), Box<dyn Error>> {
        let (from, words) = match words.split_first() {
            Some((flag, rest)) if flag.starts_with("--from=") => {
                (Some(&flag["--from=".len()..]), rest)
            }
            _ => (None, words),
        };
        if words.iter().any(|w| w.starts_with("--")) {
            return Err(
                "COPY's flags but --from (--chown, --chmod, --link, ...) are not supported".into(),
            );
        }
        let Some((dest, sources)) = words.split_last() else { return Err("no destination".into()) };
        if sources.is_empty() {
            return Err("no source".into());
        }
        if sources.len() > 1 && !dest.ends_with('/') {
            return Err("more than one source needs a destination ending in /".into());
        }
        if sources.iter().any(|s| s.contains(['*', '?', '['])) {
            return Err("wildcards in a source are not supported".into());
        }
        match from {
            Some(from) => self.copy_from(line, from, sources, dest),
            None => self.copy_context(line, sources, dest),
        }
    }

    /// Where COPY puts its sources given `dest`, a path in `upload`'s
    /// terms: a directory's contents go into `dest`; a file goes to `dest`,
    /// or inside it if `dest` ends in `/` or `.`, or is a WORKDIR (made if
    /// missing), or is a directory of the image. A relative `dest` is from
    /// WORKDIR; the kernel follows the image's symlinks on the way, so a
    /// COPY writes through them, as docker's does.
    fn target(&self, dest: &str) -> Result<String, Box<dyn Error>> {
        let at = layer_path(&self.image.config["config"], dest);
        // Linux's NAME_MAX, the most an image's dirent holds (`Dirent::new`).
        if let Some(long) = at.split('/').find(|name| name.len() > 255) {
            return Err(format!("{long}: a name past 255 bytes").into());
        }
        let slash = dest.ends_with('/') || dest == "." || dest.ends_with("/.");
        let is_dir = slash || self.workdirs.contains(&at);
        Ok(if is_dir { format!("/{at}/") } else { format!("/{at}") })
    }

    /// COPY's `sources` from the context to `dest`, uploaded into an
    /// environment of the image so far (`in_vm`).
    fn copy_context(
        &mut self,
        line: usize,
        sources: &[String],
        dest: &str,
    ) -> Result<(), Box<dyn Error>> {
        let target = self.target(dest)?;
        // Cached as BuildKit caches it: by the image so far, the files'
        // names, modes and contents, not their times, so a new checkout of
        // the same files is a hit, and where they go.
        let mut key = format!("{}\n{target}\n", self.image.hex()?).into_bytes();
        let mut packs = Vec::new();
        for src in sources {
            let path = self.context.join(src.trim_start_matches('/'));
            let real = fs::canonicalize(&path).map_err(|e| format!("{src}: {e}"))?;
            if !real.starts_with(&self.context) {
                return Err(format!("{src}: outside the context").into());
            }
            let packed = env::Packed::of(&path).map_err(|e| format!("{src}: {e}"))?;
            key.extend(packed.key().map_err(|e| format!("{src}: {e}"))?);
            packs.push(packed);
        }
        let key = sha256(&key);
        self.in_vm(line, &key, |_, env| {
            let mut at = 0;
            for packed in packs {
                at = env.upload(packed, &target)?;
            }
            Ok(at)
        })
    }

    /// COPY --from=`from`'s `sources` to `dest`: from an earlier stage's
    /// image (by name or number), or else the image `from` names, its
    /// files, owners and times as they are there, each source followed if
    /// a symlink, resolved in an environment of that image. Cached by the
    /// image so far, the source image's digest, and what goes where.
    fn copy_from(
        &mut self,
        line: usize,
        from: &str,
        sources: &[String],
        dest: &str,
    ) -> Result<(), Box<dyn Error>> {
        if sources.iter().any(|src| src.split('/').any(|part| part == "..")) {
            return Err("a source with `..` is not supported".into());
        }
        let paths: Vec<String> = sources.iter().map(|src| layer_path(&Value::Null, src)).collect();
        let ours = crate::ours::paths()?;
        if let Some(path) = paths.iter().find(|path| is_through_ours(path, &ours)) {
            return Err(format!("/{path}: through pbox's own files, not supported").into());
        }
        // The source image's name, to run, and its digest.
        let stage = match from.parse::<usize>() {
            Ok(n) if n < self.stages.len() => Some(n),
            Ok(_) => return Err(format!("--from={from}: not an earlier stage").into()),
            Err(_) => self.stages.iter().position(|s| s.name == Some(from.to_lowercase())),
        };
        let (image, hex) = match stage {
            Some(n) => (qualified(&format!("{}-{n}", self.name))?, self.stages[n].hex.clone()),
            None => (from.to_owned(), self.resolved(from)?),
        };
        let target = self.target(dest)?;
        let key = format!("{}\nfrom {hex}\n{paths:?}\n{target}", self.image.hex()?);
        let key = sha256(key.as_bytes());
        self.in_vm(line, &key, |build, env| {
            let (mut server, source) = build.start(&image, None)?;
            let copy_all = || {
                let mut at = 0;
                for path in &paths {
                    at = source.copy_to(&format!("/{path}"), env, &target)?;
                }
                Ok(at)
            };
            let copied = copy_all();
            let stopped = source.stop();
            if stopped.is_err() {
                let _ = server.kill();
            }
            server.wait()?;
            stopped?;
            copied
        })
    }
}

/// The layer of the step `journal` recorded, made again: an environment
/// branched from its replay to the end of its command, `at`, its changes
/// dumped; an error unless it is `layer`, the build's.
fn replay_step(
    data: &Path,
    journal: &Path,
    at: usize,
    layer: &str,
) -> Result<(String, u64), Box<dyn Error>> {
    let (header, _) = journal::parse(&journal::read(journal)?)?;
    // The image it ran on with our files of it, which `pbox` writes none of.
    crate::layers(data, &header.image)?;
    let journal = journal.to_str().ok_or("a data directory not UTF-8")?;
    // Its server is the replay's fork; the `pbox` that made it has ended.
    let at = at.to_string();
    let owner = process::id().to_string();
    let (mut branching, env) = pbox(data, &["branch", journal, "--at", &at, "--end-with", &owner])?;
    // Its exit: whether the replay's snapshot stopped.
    let branched = branching.wait()?;
    let again = changes_then_stop(data, &env);
    // The branch's own journal, a branch of the build's.
    let _ = fs::remove_file(format!("{journal}.{}", env.name()));
    let again = again?;
    if !branched.success() {
        return Err(format!("{journal}: pbox branch failed").into());
    }
    if again.0 != layer {
        return Err(
            format!("{journal}: replayed, its layer is {}, the build's {layer}", again.0).into()
        );
    }
    Ok(again)
}

/// `pbox <args>`, `--end-with` this process among them, the `pbox` beside
/// this binary (as it execs this one: running.md), and the name of the
/// environment it printed once it was up, opened: so this process boots no
/// VM, and a build killed mid-RUN (SIGKILL, or a ^C, which misses the
/// server's process group) takes the RUN's environment with it. Its errors
/// on this process's stderr. Its process, to be waited for: a `run -d`'s
/// serves the environment until it is stopped.
fn pbox(data: &Path, args: &[&str]) -> Result<(process::Child, env::Env), Box<dyn Error>> {
    let pbox = std::env::current_exe()?.with_file_name("pbox");
    let mut pbox = process::Command::new(pbox);
    let mut child = pbox.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).spawn()?;
    // Its stdout to its end: the name once up (then /dev/null), or nothing.
    let mut name = String::new();
    child.stdout.take().unwrap().read_to_string(&mut name)?;
    let opened = match name.trim() {
        "" => Err(format!("pbox {} failed", args[0]).into()),
        name => env::Env::open(data, name).map_err(Box::from),
    };
    match opened {
        Ok(env) => Ok((child, env)),
        Err(e) => {
            let _ = child.kill();
            child.wait()?;
            Err(e)
        }
    }
}

/// `dest` as a layer's path: from a config's WORKDIR if relative, `.` parts
/// dropped (`..` kept: `Path::components` keeps it), without the root's slash.
fn layer_path(config: &Value, dest: &str) -> String {
    let workdir = config["WorkingDir"].as_str().filter(|d| !d.is_empty()).unwrap_or("/");
    let path: PathBuf = Path::new(workdir).join(dest).components().collect();
    path.to_string_lossy().trim_start_matches('/').to_owned()
}

/// A step's journal's name in the build's record.
fn journal_name(line: usize) -> String {
    format!("{line}.journal")
}

/// Keep a step in the cache at `cached`: its `entry` and its `journal`,
/// written aside and renamed, so an entry is whole; one there stays.
fn remember(cached: &Path, entry: &str, journal: &Path) -> Result<(), Box<dyn Error>> {
    let aside = aside(cached);
    fs::create_dir_all(&aside)?;
    fs::hard_link(journal, aside.join("journal"))?;
    fs::write(aside.join("entry"), entry)?;
    if fs::rename(&aside, cached).is_err() {
        let _ = fs::remove_dir_all(&aside);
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
            stage: None,
            stages: Vec::new(),
            given: HashMap::from([("V".into(), "given".into())]),
            globals: HashMap::from([("G".into(), "global".into())]),
            args: HashMap::new(),
            workdirs: Vec::new(),
            record: Path::new("/nowhere"),
            no_cache: false,
            memory: None,
            name: "localhost/pbox-build/test".into(),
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

    /// A stage's ARGs, docker's scope: a global ARG (before the first
    /// FROM) is seen only once the stage declares it, given its value
    /// there, a default of its own over it; `--build-arg` over both. A
    /// FROM begins a stage with none, nor its WORKDIRs, but a FROM of an
    /// earlier stage, with that one's, and an ARG declared again with no
    /// default keeps its value; `scratch` has no layers.
    #[test]
    fn a_stage_s_args() {
        let mut b = building(Path::new("/nowhere"));
        let text = "ENV A=[$G]\nARG G\nENV B=$G\nARG G=own V=default\nENV C=$G D=$V\nWORKDIR /w\n";
        steps(&mut b, text).unwrap();
        let env = &b.image.config["config"]["Env"];
        assert_eq!(*env, json!(["PATH=/bin", "A=[]", "B=global", "C=own", "D=given"]));
        b.from("scratch AS Next").unwrap();
        assert_eq!(b.stage.as_deref(), Some("next"), "a stage's name, lowercased");
        assert!(b.args.is_empty() && b.workdirs.is_empty());
        assert_eq!(b.image.manifest["layers"], json!([]));
        assert_eq!(b.image.config["rootfs"]["diff_ids"], json!([]));
        // A stage FROM an earlier one keeps that one's ARGs and WORKDIRs,
        // as BuildKit.
        let data =
            std::env::temp_dir().join(format!("pbox-build-stage-args-{}", std::process::id()));
        fs::create_dir_all(data.join("oci/blobs/sha256")).unwrap();
        let hex = scratch().put(&data).unwrap();
        let args = ["FLAVOR", "G", "E"].map(|name| (name.into(), "debug".into()));
        let args = HashMap::from(args);
        let workdirs = vec!["app".into()];
        b.stages.push(Stage { name: Some("base".into()), hex, args, workdirs });
        b.data = &data;
        b.globals.insert("E".into(), String::new());
        b.from("base").unwrap();
        let text = "ENV MODE=$FLAVOR\nARG FLAVOR G E\nENV AGAIN=$FLAVOR G=$G E=$E\n";
        steps(&mut b, text).unwrap();
        // Declared again, its value kept, but a global's over it, as BuildKit's.
        let env = json!(["MODE=debug", "AGAIN=debug", "G=global", "E=debug"]);
        assert_eq!(b.image.config["config"]["Env"], env);
        assert_eq!(b.target("/app").unwrap(), "/app/", "a COPY into the earlier WORKDIR");
        fs::remove_dir_all(&data).unwrap();
    }

    /// COPY --from refuses our layer's paths, what is under them and the
    /// directories above them, and nothing else: /sys holds our CPU lists
    /// beside the image's own files.
    #[test]
    fn through_ours_is_our_layer_s_paths() {
        let ours = crate::ours::paths().unwrap();
        let refused = [
            "",
            "sys",
            "sys/devices/system/cpu",
            "sys/devices/system/cpu/online",
            "etc",
            "etc/hosts",
            "dev/null",
            "dev/x",
            "proc/x",
            "pbox-init",
        ];
        for path in refused {
            assert!(is_through_ours(path, &ours), "{path}");
        }
        let copied =
            ["sys/x", "sys/devices/system/cpu/cpu0", "etc/passwd", "devices", "pbox-init.d"];
        for path in copied {
            assert!(!is_through_ours(path, &ours), "{path}");
        }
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
            ("RUN --mount=type=cache,target=/c true", "RUN's flags (--mount)"),
            ("COPY --chown=1 f /x/", "COPY's flags but --from"),
            ("COPY --from=build --chmod=644 /a /b", "COPY's flags but --from"),
            ("COPY f g /x", "more than one source needs a destination ending in /"),
            ("COPY f", "no source"),
            ("COPY f* /x/", "wildcards in a source"),
            ("COPY --from=0 /a /b", "--from=0: not an earlier stage"),
            ("COPY --from=build /etc/hosts /h", "/etc/hosts: through pbox's own files"),
            ("COPY --from=build / /", "/: through pbox's own files"),
            ("COPY --from=build /etc /etc/", "/etc: through pbox's own files"),
            ("COPY --from=build /tmp/.. /x/", "a source with `..`"),
            (
                "COPY --from=build /sys/devices/system/cpu/online /x",
                "/sys/devices/system/cpu/online: through pbox's own files",
            ),
            ("COPY ../outside /x/", "outside the context"),
            ("COPY up/outside /x/", "outside the context"),
            ("COPY missing /x/", "missing: No such file"),
            ("WORKDIR /a /b", "one directory"),
            ("ADD f /x", "ADD not supported"),
            ("CMD [\"sh\"]", "CMD not supported"),
            ("HEALTHCHECK CMD true", "HEALTHCHECK not supported"),
            ("ENV A=${A:-x}", "only ${NAME} is supported"),
            ("ARG TARGETARCH", "TARGETARCH: BuildKit's platform ARGs are not supported"),
        ];
        for (text, why) in refused {
            let e = steps(&mut building(&context), text).unwrap_err();
            assert!(e.contains(why), "{text}: {e}");
        }
        // Refused before FROM, which would pull: each before any store is made.
        let dockerfile = context.join("Dockerfile");
        let refusal = || {
            let ask = Ask {
                dockerfile: &dockerfile,
                context: &context,
                build_args: &[],
                tag: None,
                no_cache: false,
                memory: None,
            };
            build(&base, &ask).unwrap_err().to_string()
        };
        let before = [
            ("FROM --platform=linux/amd64 busybox\n", "FROM's flags are not supported"),
            ("FROM busybox AS\n", "FROM's flags are not supported"),
            ("ENV A=1\nFROM busybox\n", "line 1: ENV: before FROM"),
            ("ARG A\n", "no FROM"),
            ("ARG TARGETOS\nFROM busybox\n", "line 1: ARG: TARGETOS: BuildKit's platform"),
        ];
        for (text, why) in before {
            fs::write(&dockerfile, text).unwrap();
            let e = refusal();
            assert!(e.contains(why), "{text}: {e}");
        }
        fs::write(context.join(".dockerignore"), "x\n").unwrap();
        let e = refusal();
        assert!(e.contains(".dockerignore is not supported"), "{e}");
        fs::remove_dir_all(&base).unwrap();
    }
}
