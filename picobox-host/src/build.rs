//! `pbox build`: an image from a Dockerfile, built in pbox, with no
//! docker. Each instruction makes the next layer or changes the config:
//! FROM's image from the store (pulled if missing); a RUN in a new
//! environment of the image so far, its changes then a layer (`Env::changed`,
//! an earlier change's), its journal kept as the build's record, from which `replay`
//! makes the layer again, and cached as docker's are; a COPY's layer made
//! on the host from the context, or with `--from` from an earlier stage's
//! image or another image (each FROM starts a stage, the last one
//! the image). `docs/running.md` has what is supported:
//! the instructions and forms the benchmarks' Dockerfiles use, the rest
//! refused with a message.

mod dockerfile;

use crate::env;
use crate::journal::{self, Header};
use crate::oci::{self, Manifest, join};
use crate::store;
use dockerfile::{Instruction, command, instructions, words};
use picobox_image::meta::{MAX_SYMLINKS, Meta, ROOT};
use picobox_image::{S_IFDIR, S_IFLNK, S_IFMT};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// Build the image `ask` describes. Its record, kept in `builds/<manifest
/// hex>/` of the data directory (a build that fails keeps it in
/// `builds/failed/<build>/`, a failed RUN's journal among it): `from`, a
/// line for each image a FROM or COPY --from names, its line, reference
/// and the digest it resolved to; for each RUN its journal,
/// `<line>.journal`, and the image it ran on, `<line>.manifest` and
/// `<line>.config` (unnamed, so `pbox gc` may sweep it from the store);
/// for each COPY --from its source image so, and `<line>.copy`, what it
/// copied where; and `runs`, a line a RUN or COPY --from, for `replay`.
/// Returns the image's manifest digest (hex).
pub fn build(data: &Path, ask: &Ask) -> Result<String, Box<dyn Error>> {
    let tag = ask.tag.map(oci::qualified).transpose()?;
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
    let record = store::aside(&data.join("builds/build"));
    fs::create_dir_all(&record)?;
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
                    declare(&mut globals, &given, &HashMap::new(), &words)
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
            runs: Vec::new(),
            no_cache: ask.no_cache,
            memory: ask.memory,
            name: name.clone(),
        };
        b.from(first.line, &first.args).map_err(|e| at(first, e))?;
        for i in all {
            let done = match i.keyword.as_str() {
                "FROM" => b.end().and_then(|()| b.from(i.line, &i.args)),
                _ => b.step(i),
            };
            done.map_err(|e| at(i, e))?;
        }
        let hex = b.image.store(data)?;
        if let Some(tag) = &tag {
            oci::name_stored(data, tag, &hex)?;
        }
        fs::write(record.join("runs"), b.runs.concat())?;
        Ok(hex)
    })();
    for n in 0..stages {
        let _ = oci::forget(data, &format!("{name}-{n}")); // the image tagged, or not wanted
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
    let kept = data.join("builds").join(&hex);
    let _ = fs::remove_dir_all(&kept); // an earlier build's of the same image
    if fs::rename(&record, &kept).is_err() {
        // A build of the same image at once kept its record first.
        let _ = fs::remove_dir_all(&record);
    }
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

/// Our layer's paths over every image (`import::ours`): a stage's
/// metadata has them over the image's own, where docker's image has its
/// own, so a COPY --from through them is refused.
const OURS: [&str; 6] = ["dev", "proc", "sys", "etc/hosts", "etc/resolv.conf", "pbox-init"];

/// Whether layer path `path` is one of `OURS`, under one, or above one.
fn through_ours(path: &str) -> bool {
    let under = |a: &str, b: &str| a == b || a.starts_with(&format!("{b}/"));
    path.is_empty() || OURS.iter().any(|ours| under(path, ours) || under(ours, path))
}

/// A layer, the tar of what `write` appends, stored (`oci::store_tar`).
fn store_layer(
    data: &Path,
    write: impl FnOnce(&mut tar::Builder<&mut BufWriter<File>>) -> Result<(), Box<dyn Error>>,
) -> Result<(String, u64), Box<dyn Error>> {
    oci::store_tar(data, |out| {
        let mut tar = tar::Builder::new(out);
        write(&mut tar)?;
        Ok(tar.finish()?)
    })
}

/// A COPY --from's files into `tar`: each of `copies`, a path in
/// `image` (its files as `store::layers` maps them) and its target
/// (`oci::image_files`).
fn copy_files(
    image: &[crate::Layer],
    copies: &[(String, String)],
    tar: &mut tar::Builder<impl Write>,
) -> Result<(), Box<dyn Error>> {
    for (path, target) in copies {
        oci::image_files(image, path, target, tar)?;
    }
    Ok(())
}

/// A context COPY's files, each host path to its target, into `tar`
/// (`oci::host_files`, with `mtime`).
fn context_files(
    files: &[(PathBuf, String)],
    mtime: Option<i64>,
    tar: &mut tar::Builder<impl Write>,
) -> Result<(), Box<dyn Error>> {
    for (real, target) in files {
        oci::host_files(real, target, mtime, tar)?;
    }
    Ok(())
}

/// A stage ended: its name (`AS`, lowercased) and its image's manifest hex.
struct Stage {
    name: Option<String>,
    hex: String,
}

/// What a RUN made: the journal index after its command, and its layer
/// (`oci::store_tar`'s hex and size).
type RunMade = (u64, (String, u64));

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
    /// The record's `runs`, a line a RUN (the journal index after its
    /// command, its layer's hex, and its journal's name) or COPY --from
    /// (`copy`, its layer's hex, and its line).
    runs: Vec<String>,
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
    fn from(&mut self, line: usize, args: &str) -> Result<(), Box<dyn Error>> {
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
                let image = Manifest::read(self.data, &self.resolved(line, reference)?)?;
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
        oci::name_stored(self.data, &self.stage_name()?, &hex)?;
        self.stages.push(Stage { name: self.stage.take(), hex });
        Ok(())
    }

    /// The name of this stage's image so far, `<name>-<n>`.
    fn stage_name(&self) -> Result<String, Box<dyn Error>> {
        oci::qualified(&format!("{}-{}", self.name, self.stages.len()))
    }

    /// The image `reference` names, from the store (pulled if missing):
    /// its manifest hex, in the record's `from` with `line`.
    fn resolved(&self, line: usize, reference: &str) -> Result<String, Box<dyn Error>> {
        let (hex, _) = store::image(self.data, reference)?;
        eprintln!("pbox build: {reference}: sha256:{hex}");
        let mut from =
            fs::OpenOptions::new().create(true).append(true).open(self.record.join("from"))?;
        from.write_all(format!("{line} {reference} sha256:{hex}\n").as_bytes())?;
        Ok(hex)
    }

    fn step(&mut self, i: &Instruction) -> Result<(), Box<dyn Error>> {
        let args = i.args.as_str();
        let vars = self.vars();
        let config = &mut self.image.config["config"];
        match i.keyword.as_str() {
            "ARG" => declare(&mut self.args, &self.given, &self.globals, &words(args, &vars)?),
            "RUN" => return self.run(i.line, args, vars),
            "COPY" => return self.copy(i.line, &words(args, &vars)?),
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

    /// The entry of the step cached at `cached`: none if `--no-cache`.
    fn entry(&self, cached: &Path) -> Option<String> {
        fs::read_to_string(cached.join("entry")).ok().filter(|_| !self.no_cache)
    }

    /// The image so far stored: its manifest's hex and its files, mapped.
    fn stored(&mut self) -> Result<(String, Vec<crate::Layer>), Box<dyn Error>> {
        let hex = self.image.store(self.data)?;
        let layers = store::layers(self.data, &hex)?;
        Ok((hex, layers))
    }

    /// The image with `layer` more (converted as `oci::store_tar` stored
    /// it), its manifest and config stored and named as the stage's
    /// (`stage_name`), so that a `pbox gc` at once keeps them.
    fn push(&mut self, layer: (String, u64)) -> Result<(), Box<dyn Error>> {
        self.image.push(layer)?;
        let hex = self.image.put(self.data)?;
        oci::name_stored(self.data, &self.stage_name()?, &hex)
    }

    /// RUN: `args` run in a new environment of the image so far, with
    /// `vars` (the ARGs and the config's ENV), as the config's USER; what
    /// it changed the next layer. Its journal is `<line>.journal` in
    /// the record. Cached as BuildKit caches it: the key is the image so far
    /// (its every layer and its config), the command and its variables, not
    /// what the command fetches; a hit runs nothing (`cached`).
    fn run(
        &mut self,
        line: usize,
        args: &str,
        vars: HashMap<String, String>,
    ) -> Result<(), Box<dyn Error>> {
        if args.starts_with("--") {
            return Err("RUN's flags (--mount) are not supported".into());
        }
        let argv = command(args);
        let mut vars: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
        vars.sort(); // the same environment, in the same order, every build
        let key = oci::sha256(format!("{}\n{argv:?}\n{vars:?}", self.image.hex()?).as_bytes());
        // The image it runs on, which `replay_run` puts back in the store.
        let beside = |extension: &str| self.record.join(format!("{line}.{extension}"));
        fs::write(beside("manifest"), serde_json::to_vec(&self.image.manifest)?)?;
        fs::write(beside("config"), serde_json::to_vec(&self.image.config)?)?;
        let journal = beside("journal");
        let cached = self.data.join("builds/cache").join(&key);
        let hit = self.cached(&cached, &journal)?;
        let (at, layer) = match hit {
            Some(hit) => hit,
            None => {
                let (at, layer) = self.live(&argv, &vars, &journal)?;
                remember(&cached, &format!("{at} {} {}", layer.0, layer.1), Some(&journal))?;
                (at, layer)
            }
        };
        self.runs.push(format!("{at} {} {line}.journal\n", layer.0));
        self.push(layer)
    }

    /// The RUN cached at `cached` (`entry`, its journal index, layer hex and
    /// size, and `journal`): the index and layer, its journal linked at
    /// `journal`, its layer made again from it (`replay_run`) if the store
    /// lost it. None if none is cached (or `--no-cache`), or its replay
    /// failed (a kernel since that runs it otherwise): then it runs again.
    fn cached(&mut self, cached: &Path, journal: &Path) -> Result<Option<RunMade>, Box<dyn Error>> {
        let Some(entry) = self.entry(cached) else { return Ok(None) };
        let fields: Vec<&str> = entry.split(' ').collect();
        let [at, hex, size] = fields[..] else { return Err("a cache entry".into()) };
        let at: u64 = at.parse()?;
        fs::hard_link(cached.join("journal"), journal)?;
        if oci::here(self.data, hex) {
            eprintln!("pbox build: cached, sha256:{hex}");
            return Ok(Some((at, (hex.to_owned(), size.parse()?))));
        }
        eprintln!("pbox build: cached, its layer made again from its journal");
        match replay_run(self.data, journal, at as usize, hex) {
            Ok(layer) => Ok(Some((at, layer))),
            Err(e) => {
                eprintln!("pbox build: its replay failed ({e}): run again");
                fs::remove_file(journal)?;
                let _ = fs::remove_dir_all(cached);
                Ok(None)
            }
        }
    }

    /// `argv` run live in a new environment of the image so far, with
    /// `vars`, journaled to `journal`: the journal index after it, and its
    /// layer.
    fn live(
        &mut self,
        argv: &[String],
        vars: &[String],
        journal: &Path,
    ) -> Result<RunMade, Box<dyn Error>> {
        let (hex, layers) = self.stored()?;
        // Its own command: none needed, the RUN is an exec.
        let mut run = oci::config(self.data, &hex)?.run(vec!["true".into()]);
        if let Some(memory) = self.memory {
            // Whole 2 MiB pages, as `env::plan`'s.
            run.ram = memory.next_multiple_of(crate::HUGE_PAGE_SIZE);
        }
        let journal = journal.to_str().ok_or("a data directory not UTF-8")?;
        let opts = env::Options { journal: Some(journal), ..Default::default() };
        one_thread()?;
        let header = Header { image: hex.clone(), run };
        let env = env::start(self.data, &format!("sha256:{hex}"), &layers, header, &opts)?;
        let out = &mut io::stderr(); // stdout is the image's digest
        let err = &mut io::stderr();
        let user = self.image.config["config"]["User"].as_str().unwrap_or_default();
        let ran = env.exec("", user, argv, vars, 0, Box::new(io::empty()), out, err);
        let at = match ran {
            Ok((0, at, _)) => at,
            failed => {
                let _ = env.stop();
                let (code, ..) = failed?; // an exec's own error as it is
                // Where `build` keeps it, with the image it ran on.
                let build = self.record.file_name().unwrap();
                let name = Path::new(journal).file_name().unwrap();
                let kept = self.data.join("builds/failed").join(build).join(name);
                return Err(format!("exit code {code}; its journal: {}", kept.display()).into());
            }
        };
        Ok((at, env.changes_then_stop(&hex)?))
    }

    /// COPY `[--from=<source>] <src>... <dest>`, into a layer the host
    /// makes: from the context, or from `<source>`'s image (`copy_from`).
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
            None => self.copy_context(sources, dest),
        }
    }

    /// Where COPY puts a source named `name` (a directory if `dir`) given
    /// `dest`: a directory's contents go into `dest`; a file goes to
    /// `dest`, or into it if it ends in `/` or `.`, or is a WORKDIR or a
    /// directory of the image. A relative `dest` is from WORKDIR; the
    /// directory it goes into is found through the image's symlinks (`real`).
    fn target(&mut self, dest: &str, name: &str, dir: bool) -> Result<String, Box<dyn Error>> {
        let at = layer_path(&self.image.config["config"], dest);
        let slash = dest.ends_with('/') || dest == "." || dest.ends_with("/.");
        let named_dir = slash || self.workdirs.contains(&at);
        let into = !dir && (named_dir || self.is_dir(&at)?);
        if into {
            return Ok(join(&self.real(&at)?, name));
        }
        if dir {
            return self.real(&at);
        }
        let (parent, file) = at.rsplit_once('/').unwrap_or(("", &at));
        Ok(join(&self.real(parent)?, file))
    }

    /// Layer path `path` with each symlink on it in the image so far
    /// followed (an absolute target from the root, a relative one from its
    /// directory), as docker copies through one (`/bin/` where `/bin` links
    /// to `usr/bin`: Terminal-Bench 2's uv); past the image's names, as
    /// it is.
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
            let children =
                dir.map(|dir| meta.children(&meta.dinodes[dir as usize])).unwrap_or_default();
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

    /// COPY's `sources` from the context to `dest` (`oci::host_files`).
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
        // names, modes and contents (their tar with every time 0), not their
        // times, so a new checkout of the same files is a hit, its layer
        // the earlier build's, with the times its files had then.
        let mut content = tar::Builder::new(oci::Hashing::new());
        context_files(&files, Some(0), &mut content)?;
        let content = content.into_inner()?.hex();
        let targets: Vec<&str> = files.iter().map(|(_, target)| target.as_str()).collect();
        let key = format!("{}\n{}\n{content}", self.image.hex()?, targets.join("\n"));
        let key = oci::sha256(key.as_bytes());
        let layer = self.layer_cached(&key, |tar| context_files(&files, None, tar))?;
        self.push(layer)
    }

    /// COPY --from=`from`'s `sources` to `dest`: from an earlier stage's
    /// image (by name or number), or else the image `from` names
    /// (`resolved`). Each source a path from the image's root, its
    /// files, owners and times as they are there (`copied`). Cached by
    /// the image so far, the source image's manifest digest, and what goes
    /// where. Its source image goes in the record as a RUN's does, with
    /// `<line>.copy`, what it copied where, for `replay_copy`.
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
        if let Some(path) = paths.iter().find(|path| through_ours(path)) {
            return Err(format!("/{path}: through pbox's own files, not supported").into());
        }
        let hex = match from.parse::<usize>() {
            Ok(n) => {
                let stage =
                    self.stages.get(n).ok_or(format!("--from={n}: not an earlier stage"))?;
                stage.hex.clone()
            }
            Err(_) => {
                let named = self.stages.iter().find(|s| s.name == Some(from.to_lowercase()));
                match named {
                    Some(stage) => stage.hex.clone(),
                    None => self.resolved(line, from)?,
                }
            }
        };
        let image = store::layers(self.data, &hex)?;
        let meta = Meta::new(image.last().unwrap());
        let mut copies = Vec::new();
        for path in paths {
            let ino = meta.walk(ROOT, path.as_bytes()).ok_or(format!("/{path}: not found"))?;
            let dir = meta.mode(ino) & S_IFMT == S_IFDIR;
            let name = path.rsplit('/').next().unwrap_or_default().to_owned();
            let target = self.target(dest, &name, dir)?;
            copies.push((path, target));
        }
        let beside = |extension: &str| self.record.join(format!("{line}.{extension}"));
        let manifest = fs::read(oci::blob(self.data, &hex))?;
        let parsed: Value = serde_json::from_slice(&manifest)?;
        let config = oci::sha256_hex(oci::digest(&parsed["config"])?)?;
        fs::copy(oci::blob(self.data, config), beside("config"))?;
        fs::write(beside("manifest"), &manifest)?;
        fs::write(beside("copy"), serde_json::to_vec(&copies)?)?;
        let key = format!("{}\nfrom {hex}\n{copies:?}", self.image.hex()?);
        let key = oci::sha256(key.as_bytes());
        let layer = self.layer_cached(&key, |tar| copy_files(&image, &copies, tar))?;
        self.runs.push(format!("copy {} {line}\n", layer.0));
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
        let cached = self.data.join("builds/cache").join(key);
        let entry = self.entry(&cached);
        let hit = entry.as_deref().and_then(|entry| entry.split_once(' '));
        if let Some((hex, size)) = hit.filter(|(hex, _)| oci::here(self.data, hex)) {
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

/// `pbox build --replay`: each RUN of the build of manifest `hex` made again
/// from its journal (`replay_run`), and each COPY --from from its source
/// image (`replay_copy`), in the file's order, so a stage's RUNs come
/// before a COPY from it; each checked to give the layer the build made.
/// So a build is reproduced exactly, its file times too, whatever its
/// commands fetched.
pub fn replay(data: &Path, hex: &str) -> Result<(), Box<dyn Error>> {
    let record = data.join("builds").join(hex);
    let runs = fs::read_to_string(record.join("runs"))?;
    for run in runs.lines() {
        let fields: Vec<&str> = run.split(' ').collect();
        match fields[..] {
            ["copy", layer, line] => {
                replay_copy(data, &record.join(line), layer)?;
                eprintln!("pbox build: line {line}'s COPY: the same layer, sha256:{layer}");
            }
            [at, layer, name] => {
                replay_run(data, &record.join(name), at.parse()?, layer)?;
                eprintln!("pbox build: {name}: the same layer, sha256:{layer}");
            }
            _ => return Err(format!("runs: {run:?}").into()),
        }
    }
    Ok(())
}

/// The image a step ran on or copied from, put back in the store from
/// the record (`step`'s `.manifest` and `.config`, `step` a line's path
/// in it): its manifest's hex.
fn put_back(data: &Path, step: &Path) -> Result<String, Box<dyn Error>> {
    let mut hex = String::new();
    for extension in ["config", "manifest"] {
        let bytes = fs::read(step.with_extension(extension))?;
        hex = oci::sha256(&bytes);
        store::write_aside(&oci::blob(data, &hex), |f| Ok(f.write_all(&bytes)?))?;
    }
    Ok(hex)
}

/// The layer of the COPY --from at `step` (its line's path in the
/// record) made again: its source image put back in the store, its
/// files copied as `<line>.copy` says; an error unless it is `layer`.
fn replay_copy(data: &Path, step: &Path, layer: &str) -> Result<(), Box<dyn Error>> {
    let hex = put_back(data, step)?;
    let copies: Vec<(String, String)> =
        serde_json::from_slice(&fs::read(step.with_extension("copy"))?)?;
    let image = store::layers(data, &hex)?;
    let again = store_layer(data, |tar| copy_files(&image, &copies, tar))?;
    if again.0 != layer {
        let step = step.display();
        return Err(
            format!("{step}: copied again, its layer is {}, the build's {layer}", again.0).into()
        );
    }
    Ok(())
}

/// The layer of the RUN `journal` recorded, made again: the image it ran
/// on put back in the store (`<line>.manifest` and `<line>.config` beside
/// it), a snapshot replayed to journal index `at`, the end of its
/// command (`env::replay`), branched, its changes dumped; an error unless it is
/// `layer`, the build's.
fn replay_run(
    data: &Path,
    journal: &Path,
    at: usize,
    layer: &str,
) -> Result<(String, u64), Box<dyn Error>> {
    put_back(data, journal)?;
    let (header, _) = journal::parse(&journal::read(journal)?)?;
    let journal = journal.to_str().ok_or("a data directory not UTF-8")?;
    one_thread()?;
    let snapshot = env::replay(data, journal, at, None)?;
    let env = snapshot.branch();
    let stopped = snapshot.stop();
    let env = env?;
    let again = env.changes_then_stop(&header.image);
    stopped?;
    // The branch's own journal, a branch of the build's.
    let _ = fs::remove_file(format!("{journal}.{}", env.name()));
    let again = again?;
    if again.0 != layer {
        return Err(
            format!("{journal}: replayed, its layer is {}, the build's {layer}", again.0).into()
        );
    }
    Ok(again)
}

/// `dest` as a layer's path: from a config's WORKDIR if relative, `.` parts
/// dropped (`..` kept: `Path::components` keeps it), without the root's slash.
fn layer_path(config: &Value, dest: &str) -> String {
    let workdir = config["WorkingDir"].as_str().filter(|d| !d.is_empty()).unwrap_or("/");
    let path: PathBuf = Path::new(workdir).join(dest).components().collect();
    path.to_string_lossy().trim_start_matches('/').to_owned()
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

/// Keep a step in the cache at `cached`: its `entry` and a RUN's `journal`,
/// written aside and renamed, so an entry is whole; one there (another
/// build's at once, or --no-cache's) stays.
fn remember(cached: &Path, entry: &str, journal: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let aside = store::aside(cached);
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
            stage: None,
            stages: Vec::new(),
            given: HashMap::from([("V".into(), "given".into())]),
            globals: HashMap::from([("G".into(), "global".into())]),
            args: HashMap::new(),
            workdirs: Vec::new(),
            record: Path::new("/nowhere"),
            runs: Vec::new(),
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
        b.from(7, "scratch AS Next").unwrap();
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
