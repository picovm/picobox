//! `pbox build`: an image from a Dockerfile, built in pbox, with no
//! docker. Each instruction makes the next layer or changes the config:
//! FROM's image from the store (pulled if missing); a RUN in a new
//! environment of the image so far, its changes then a layer
//! (`Env::changed`), cached as docker's are, with its journal to make the
//! layer again if the store lost it; a COPY's layer made on the host from
//! the context, or with `--from` from an earlier stage or another image.
//! `docs/running.md` has what is supported: the instructions and forms
//! agent benchmarks' Dockerfiles use, the rest refused with a message.

mod parse;

use crate::layer::{
    Hashing, Manifest, changes_then_stop, host_files, image_files, join, name_stored, store_tar,
};
use crate::sha256;
use parse::{Instruction, command, instructions, words};
use picobox_host::env;
use picobox_host::journal;
use picobox_host::oci::{forget, is_here, qualified};
use picobox_host::store::{aside, step_cache};
use picobox_image::meta::{MAX_SYMLINKS, Meta, ROOT};
use picobox_image::{S_IFDIR, S_IFLNK, S_IFMT};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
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
                    declare(&mut globals, &given, &HashMap::new(), &words);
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
        let hex = b.image.store(data)?;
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
/// global ARG's (`globals`, those before the first FROM), else empty.
fn declare(
    args: &mut HashMap<String, String>,
    given: &HashMap<String, String>,
    globals: &HashMap<String, String>,
    words: &[String],
) {
    for arg in words {
        let (name, default) = match arg.split_once('=') {
            Some((name, default)) => (name, Some(default)),
            None => (arg.as_str(), globals.get(arg).map(String::as_str)),
        };
        let value = given.get(name).map(String::as_str).or(default).unwrap_or_default();
        args.insert(name.into(), value.into());
    }
}

/// Our layer's paths over every image (`picobox_host::store::ours`): a stage's
/// metadata has them over the image's own, where docker's image has its
/// own, so a COPY --from through them is refused.
const OURS: [&str; 6] =
    ["dev", "proc", "sys", "etc/hosts", "etc/resolv.conf", picobox_image::INIT_NAME];

/// Whether layer path `path` is one of `OURS`, under one, or above one.
fn is_through_ours(path: &str) -> bool {
    let under = |a: &str, b: &str| a == b || a.starts_with(&format!("{b}/"));
    path.is_empty() || OURS.iter().any(|ours| under(path, ours) || under(ours, path))
}

/// A layer, the tar of what `write` appends, stored (`store_tar`).
fn store_layer(
    data: &Path,
    write: impl FnOnce(&mut tar::Builder<&mut BufWriter<File>>) -> Result<(), Box<dyn Error>>,
) -> Result<(String, u64), Box<dyn Error>> {
    store_tar(data, |out| {
        let mut tar = tar::Builder::new(out);
        write(&mut tar)?;
        Ok(tar.finish()?)
    })
}

/// A COPY --from's files into `tar`: each of `copies`, a path in
/// `image` (its files as `crate::layers` maps them) and its target
/// (`image_files`).
fn copy_files(
    image: &[picobox_host::ImageFile],
    copies: &[(String, String)],
    tar: &mut tar::Builder<impl Write>,
) -> Result<(), Box<dyn Error>> {
    for (path, target) in copies {
        image_files(image, path, target, tar)?;
    }
    Ok(())
}

/// A context COPY's files, each host path to its target, into `tar`
/// (`host_files`, with `mtime`).
fn context_files(
    files: &[(PathBuf, String)],
    mtime: Option<i64>,
    tar: &mut tar::Builder<impl Write>,
) -> Result<(), Box<dyn Error>> {
    for (real, target) in files {
        host_files(real, target, mtime, tar)?;
    }
    Ok(())
}

/// A stage ended: its name (`AS`, lowercased) and its image's manifest hex.
struct Stage {
    name: Option<String>,
    hex: String,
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
    /// The ARGs the stage declared so far, with their values.
    args: HashMap<String, String>,
    /// The stage's WORKDIRs (layer paths), directories though no RUN made them.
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
        self.args.clear();
        self.workdirs.clear();
        Ok(())
    }

    /// The stage ended at the next FROM: its image stored, converted and
    /// named, for a later FROM or COPY --from.
    fn end(&mut self) -> Result<(), Box<dyn Error>> {
        let hex = self.image.store(self.data)?;
        name_stored(self.data, &self.stage_name()?, &hex)?;
        self.stages.push(Stage { name: self.stage.take(), hex });
        Ok(())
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
            "ARG" => declare(&mut self.args, &self.given, &self.globals, &words(args, &vars)?),
            "RUN" => return self.run(i.line, args, &vars),
            "COPY" => return self.copy(&words(args, &vars)?),
            "ENV" => {
                let mut env = serde_json::from_value(config["Env"].take()).unwrap_or_default();
                for word in words(args, &vars)? {
                    let (key, value) = word.split_once('=').ok_or(format!("{word}: not K=V"))?;
                    picobox_host::set_var(&mut env, key, value);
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

    /// The entry of the step cached at `cached`: none if `--no-cache`.
    fn entry(&self, cached: &Path) -> Option<String> {
        fs::read_to_string(cached.join("entry")).ok().filter(|_| !self.no_cache)
    }

    /// The image so far stored: its manifest's hex and its files, mapped.
    fn stored(&mut self) -> Result<(String, Vec<picobox_host::ImageFile>), Box<dyn Error>> {
        let hex = self.image.put(self.data)?;
        let layers = crate::layers(self.data, &hex)?;
        Ok((hex, layers))
    }

    /// The image with `layer` more (converted as `store_tar` stored
    /// it), its manifest and config stored and named as the stage's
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
        let journal = self.record.join(format!("{line}.journal"));
        let cached = step_cache(self.data).join(&key);
        let hit = self.cached(&cached, &journal)?;
        let layer = if let Some(layer) = hit {
            layer
        } else {
            let (at, layer) = self.live(&argv, &vars, &journal)?;
            remember(&cached, &format!("{at} {} {}", layer.0, layer.1), Some(&journal))?;
            layer
        };
        self.push(layer)
    }

    /// The RUN cached at `cached`: the layer, its journal linked at
    /// `journal`, its layer made again from it (`replay_run`) if the store
    /// lost it; a replay that fails fails the build. None if none is cached
    /// (or `--no-cache`).
    fn cached(
        &mut self,
        cached: &Path,
        journal: &Path,
    ) -> Result<Option<(String, u64)>, Box<dyn Error>> {
        let Some(entry) = self.entry(cached) else { return Ok(None) };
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
        Ok(Some(replay_run(self.data, journal, at as usize, hex)?))
    }

    /// `argv` run live in a new environment of the image so far, with
    /// `vars`, journaled to `journal`: the journal index after it, and its
    /// layer (`store_tar`'s hex and size).
    fn live(
        &mut self,
        argv: &[String],
        vars: &[String],
        journal: &Path,
    ) -> Result<(u64, (String, u64)), Box<dyn Error>> {
        let journal = journal.to_str().ok_or("a data directory not UTF-8")?;
        // Named as the stage's, for the `pbox run` of it.
        let hex = self.image.store(self.data)?;
        let image = self.stage_name()?;
        name_stored(self.data, &image, &hex)?;
        let owner = process::id().to_string();
        let memory = self.memory.map(|bytes| bytes.to_string());
        // Its own command: none needed, the RUN is an exec.
        let mut args = vec!["run", "-d", "--end-with", &owner, "--journal", journal];
        args.extend(["--entrypoint", "true"]);
        if let Some(bytes) = &memory {
            args.extend(["-m", bytes]);
        }
        args.push(&image);
        let (mut server, env) = pbox(self.data, &args)?;
        let out = &mut io::stderr(); // stdout is the image's digest
        let err = &mut io::stderr();
        let user = self.image.config["config"]["User"].as_str().unwrap_or_default();
        let ran = env.exec("", user, argv, vars, 0, None, None, out, err);
        let at = match ran {
            Ok((0, at, _)) => at,
            failed => {
                if env.stop().is_err() {
                    let _ = server.kill();
                }
                let _ = server.wait();
                let (code, ..) = failed?; // an exec's own error as it is
                // Where `build` keeps it, with the image it ran on.
                let build = self.record.file_name().unwrap();
                let name = Path::new(journal).file_name().unwrap();
                let kept = self.data.join("builds/failed").join(build).join(name);
                return Err(format!("exit code {code}; its journal: {}", kept.display()).into());
            }
        };
        let layer = changes_then_stop(self.data, &env, &hex);
        if layer.is_err() {
            let _ = server.kill(); // its stop perhaps among what failed
        }
        server.wait()?;
        Ok((at, layer?))
    }

    /// COPY `[--from=<source>] <src>... <dest>`, into a layer the host
    /// makes: from the context, or from `<source>`'s image (`copy_from`).
    /// More than one `<src>` needs a `<dest>` ending in `/`, as docker's.
    fn copy(&mut self, words: &[String]) -> Result<(), Box<dyn Error>> {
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
            Some(from) => self.copy_from(from, sources, dest),
            None => self.copy_context(sources, dest),
        }
    }

    /// Where COPY puts a source named `name` (a directory if `dir`) given
    /// `dest`: a directory's contents go into `dest`; a file goes to
    /// `dest`, or into it if it ends in `/` or `.`, or is a WORKDIR or a
    /// directory of the image. A relative `dest` is from WORKDIR, found
    /// through the image's symlinks (`real`): a file onto a link to a file
    /// is written through it, as docker's.
    fn target(&mut self, dest: &str, name: &str, dir: bool) -> Result<String, Box<dyn Error>> {
        let at = layer_path(&self.image.config["config"], dest);
        let slash = dest.ends_with('/') || dest == "." || dest.ends_with("/.");
        let named_dir = slash || self.workdirs.contains(&at);
        let into = !dir && (named_dir || self.is_dir(&at)?);
        let real = self.real(&at)?;
        Ok(if into { join(&real, name) } else { real })
    }

    /// Layer path `path` with each symlink on it in the image so far
    /// followed, as docker copies through one (`/bin/` where `/bin` links to
    /// `usr/bin`); past the image's names, as it is. Not `Meta::walk`, which
    /// gives none past a name the image lacks, where a COPY makes the rest.
    fn real(&mut self, path: &str) -> Result<String, Box<dyn Error>> {
        let (_, layers) = self.stored()?;
        let meta = Meta::new(layers.last().unwrap());
        // Names left to resolve, a stack: the first last.
        let names = |path: &str| -> Vec<String> {
            path.split('/')
                .rev()
                .filter(|n| !n.is_empty() && *n != ".")
                .map(str::to_owned)
                .collect()
        };
        let mut todo = names(path);
        let mut real: Vec<String> = Vec::new();
        let mut links = 0;
        while let Some(name) = todo.pop() {
            if name == ".." {
                real.pop();
                continue;
            }
            let dir = if real.is_empty() {
                Some(ROOT)
            } else {
                meta.walk(ROOT, real.join("/").as_bytes())
            };
            let dir = dir.filter(|&dir| meta.mode(dir) & S_IFMT == S_IFDIR);
            let children = dir.map_or_default(|dir| meta.children(&meta.inodes[dir as usize]));
            let found = meta.search(children, name.as_bytes()).ok().map(|i| &children[i]);
            let Some(link) = found.filter(|e| e.ty() == S_IFLNK) else {
                real.push(name);
                continue;
            };
            links += 1;
            if links > MAX_SYMLINKS {
                return Err(format!("/{path}: too many symlinks").into());
            }
            let target = String::from_utf8_lossy(meta.target(meta.inode(link))).into_owned();
            if target.starts_with('/') {
                real.clear();
            }
            todo.extend(names(&target));
        }
        Ok(real.join("/"))
    }

    /// COPY's `sources` from the context to `dest` (`host_files`).
    fn copy_context(&mut self, sources: &[String], dest: &str) -> Result<(), Box<dyn Error>> {
        let mut files = Vec::new();
        for src in sources {
            let path = self.context.join(src.trim_start_matches('/'));
            let real = fs::canonicalize(&path).map_err(|e| format!("{src}: {e}"))?;
            if !real.starts_with(&self.context) {
                return Err(format!("{src}: outside the context").into());
            }
            // A symlink copied by its own name, not its target's.
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let target = self.target(dest, &name, real.is_dir())?;
            files.push((real, target));
        }
        // Cached as BuildKit caches it: by the image so far and the files'
        // names, modes and contents, not their times, so a new checkout of
        // the same files is a hit.
        let mut content = tar::Builder::new(Hashing::new());
        context_files(&files, Some(0), &mut content)?;
        let content = content.into_inner()?.hex();
        let targets: Vec<&str> = files.iter().map(|(_, target)| target.as_str()).collect();
        let key = format!("{}\n{}\n{content}", self.image.hex()?, targets.join("\n"));
        let key = sha256(key.as_bytes());
        let layer = self.layer_cached(&key, |tar| context_files(&files, None, tar))?;
        self.push(layer)
    }

    /// COPY --from=`from`'s `sources` to `dest`: from an earlier stage's
    /// image (by name or number), or else the image `from` names, its
    /// files, owners and times as they are there. Cached by the image so
    /// far, the source image's digest, and what goes where.
    fn copy_from(
        &mut self,
        from: &str,
        sources: &[String],
        dest: &str,
    ) -> Result<(), Box<dyn Error>> {
        if sources.iter().any(|src| src.split('/').any(|part| part == "..")) {
            return Err("a source with `..` is not supported".into());
        }
        let paths: Vec<String> = sources.iter().map(|src| layer_path(&Value::Null, src)).collect();
        if let Some(path) = paths.iter().find(|path| is_through_ours(path)) {
            return Err(format!("/{path}: through pbox's own files, not supported").into());
        }
        let hex = if let Ok(n) = from.parse::<usize>() {
            let stage = self.stages.get(n).ok_or(format!("--from={n}: not an earlier stage"))?;
            stage.hex.clone()
        } else {
            let named = self.stages.iter().find(|s| s.name == Some(from.to_lowercase()));
            match named {
                Some(stage) => stage.hex.clone(),
                None => self.resolved(from)?,
            }
        };
        let image = crate::layers(self.data, &hex)?;
        let meta = Meta::new(image.last().unwrap());
        let mut copies = Vec::new();
        for path in paths {
            let ino = meta.walk(ROOT, path.as_bytes()).ok_or(format!("/{path}: not found"))?;
            let dir = meta.mode(ino) & S_IFMT == S_IFDIR;
            let name = path.rsplit('/').next().unwrap_or_default().to_owned();
            let target = self.target(dest, &name, dir)?;
            copies.push((path, target));
        }
        let key = format!("{}\nfrom {hex}\n{copies:?}", self.image.hex()?);
        let key = sha256(key.as_bytes());
        let layer = self.layer_cached(&key, |tar| copy_files(&image, &copies, tar))?;
        self.push(layer)
    }

    /// The COPY layer cached at `key`, or else the tar of what `write`
    /// appends stored and cached there: its `entry` the layer's hex and
    /// size; one whose layer has left the store is made again.
    fn layer_cached(
        &mut self,
        key: &str,
        write: impl FnOnce(&mut tar::Builder<&mut BufWriter<File>>) -> Result<(), Box<dyn Error>>,
    ) -> Result<(String, u64), Box<dyn Error>> {
        let cached = step_cache(self.data).join(key);
        let entry = self.entry(&cached);
        let hit = entry.as_deref().and_then(|entry| entry.split_once(' '));
        if let Some((hex, size)) = hit.filter(|(hex, _)| is_here(self.data, hex)) {
            eprintln!("pbox build: cached, sha256:{hex}");
            return Ok((hex.to_owned(), size.parse()?));
        }
        let layer = store_layer(self.data, write)?;
        if entry.is_some() {
            let _ = fs::remove_dir_all(&cached); // its layer gone from the store
        }
        remember(&cached, &format!("{} {}", layer.0, layer.1), None)?;
        Ok(layer)
    }

    /// Whether the image so far has a directory at `path` (a layer path).
    fn is_dir(&mut self, path: &str) -> Result<bool, Box<dyn Error>> {
        let (_, layers) = self.stored()?;
        let meta = Meta::new(layers.last().unwrap());
        let ino = meta.walk(ROOT, path.as_bytes());
        Ok(ino.is_some_and(|ino| meta.mode(ino) & S_IFMT == S_IFDIR))
    }
}

/// The layer of the RUN `journal` recorded, made again: an environment
/// branched from its replay to the end of its command, `at`, its changes
/// dumped; an error unless it is `layer`, the build's.
fn replay_run(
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
    let again = changes_then_stop(data, &env, &header.image);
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

/// Keep a step in the cache at `cached`: its `entry` and a RUN's `journal`,
/// written aside and renamed, so an entry is whole; one there stays.
fn remember(cached: &Path, entry: &str, journal: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let aside = aside(cached);
    fs::create_dir_all(&aside)?;
    if let Some(journal) = journal {
        fs::hard_link(journal, aside.join("journal"))?;
    }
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
    /// FROM begins a stage with none, nor its WORKDIRs; `scratch` has no
    /// layers.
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
            ("COPY --from=build /sys/x /x", "/sys/x: through pbox's own files"),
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
