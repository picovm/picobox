//! `pbox build`: an image from a Dockerfile, built in pbox, with no
//! docker. Each instruction makes the next layer or changes the config:
//! FROM's image from the store (pulled if missing); a RUN in a new
//! environment of the image so far, its changes then a layer (`Env::changed`,
//! an earlier change's), its journal kept as the build's record; a COPY's layer made
//! on the host from the context. `docs/images.md` has what is supported.

mod dockerfile;

use crate::env;
use crate::journal::Header;
use crate::oci::{self, Manifest};
use crate::store;
use dockerfile::{Instruction, command, instructions, json_array, words};
use picobox_image::meta::{Meta, ROOT};
use picobox_image::{S_IFDIR, S_IFMT};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::error::Error;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Build the image `dockerfile` describes, its COPYs from `context`, the
/// ARGs `build_args` (`K=V`, or `K` for the host's variable) give; named
/// `tag` if one is given. Each RUN's journal is kept in
/// `builds/<manifest hex>/<line>.journal` of the data directory, beside
/// `from`, the FROM's reference and the digest it resolved to (a build
/// that fails keeps none). Returns the image's manifest digest (hex).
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
    // `K` alone is the host's K, and none (the ARG's default) if it has none.
    let given = build_args.iter().filter_map(|arg| match arg.split_once('=') {
        Some((k, v)) => Some((k.to_owned(), v.to_owned())),
        None => Some((arg.to_string(), std::env::var(arg).ok()?)),
    });
    let record = store::aside(&data.join("builds/build"));
    let mut b = Building {
        data,
        context,
        ignored: ignored(context)?,
        image: None,
        given: given.collect(),
        args: HashMap::new(),
        cmd_set: false,
        workdirs: Vec::new(),
        record,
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
    context: &'a Path,
    /// What the context's .dockerignore names, which COPY leaves out.
    ignored: Vec<PathBuf>,
    /// The image so far: none before FROM.
    image: Option<Manifest>,
    /// `--build-arg`s.
    given: HashMap<String, String>,
    /// The ARGs declared so far, with their values (given, or their
    /// defaults): one scope, before FROM and after.
    args: HashMap<String, String>,
    /// Whether a CMD was given, which a later ENTRYPOINT keeps.
    cmd_set: bool,
    /// The WORKDIRs given (layer paths), directories though no RUN made them.
    workdirs: Vec<String>,
    /// Where the RUNs' journals go until the image is made.
    record: PathBuf,
}

impl Building<'_> {
    fn step(&mut self, i: &Instruction) -> Result<(), Box<dyn Error>> {
        let args = i.args.as_str();
        let vars = self.vars();
        match i.keyword.as_str() {
            "FROM" => return self.from(&words(args, &vars)?),
            "ARG" => {
                for arg in words(args, &vars)? {
                    let (name, default) = match arg.split_once('=') {
                        Some((name, default)) => (name, Some(default.to_owned())),
                        None => (arg.as_str(), None),
                    };
                    if let Some(value) = self.given.get(name).cloned().or(default) {
                        self.args.insert(name.into(), value);
                    }
                }
                return Ok(());
            }
            "RUN" => return self.run(i.line, args),
            "COPY" => return self.copy(args, &vars, false),
            "ADD" => return self.copy(args, &vars, true),
            _ => {}
        }
        let config = &mut self.image.as_mut().ok_or("before FROM")?.config["config"];
        match i.keyword.as_str() {
            "ENV" => {
                let words = words(args, &vars)?;
                let pairs: Vec<(String, String)> = match words.first() {
                    // The old form, `ENV K the value`.
                    Some(first) if !first.contains('=') => {
                        vec![(first.clone(), words[1..].join(" "))]
                    }
                    _ => {
                        let pair = |w: &String| {
                            w.split_once('=').map(owned).ok_or(format!("{w}: not K=V"))
                        };
                        words.iter().map(pair).collect::<Result<_, _>>()?
                    }
                };
                for (key, value) in pairs {
                    set_env(config, &key, &value);
                }
            }
            "WORKDIR" => {
                let dir = words(args, &vars)?.join(" ");
                let dir: PathBuf = Path::new(workdir(config)).join(dir).components().collect();
                let dir = dir.to_string_lossy();
                // Made by init if missing, at the next RUN's start or the image's.
                config["WorkingDir"] = dir.as_ref().into();
                self.workdirs.push(dir.trim_start_matches('/').to_owned());
            }
            "USER" => config["User"] = words(args, &vars)?.join(" ").into(),
            "ENTRYPOINT" => {
                config["Entrypoint"] = json!(command(args));
                if !self.cmd_set {
                    config["Cmd"] = Value::Null; // the base image's goes, as docker's
                }
            }
            "CMD" => {
                config["Cmd"] = json!(command(args));
                self.cmd_set = true;
            }
            "LABEL" | "EXPOSE" | "MAINTAINER" | "VOLUME" | "STOPSIGNAL" => {
                eprintln!("pbox build: {} ignored: pbox's runs don't read it", i.keyword)
            }
            "ONBUILD" | "HEALTHCHECK" | "SHELL" => return Err("not supported by pbox build".into()),
            _ => return Err("not an instruction pbox build knows".into()),
        }
        Ok(())
    }

    /// The variables an instruction substitutes: the ARGs, the config's
    /// ENV over them.
    fn vars(&self) -> HashMap<String, String> {
        let mut vars = self.args.clone();
        if let Some(image) = &self.image {
            let env = image.config["config"]["Env"].as_array().into_iter().flatten();
            let pairs = env.filter_map(|e| e.as_str()?.split_once('='));
            vars.extend(pairs.map(owned));
        }
        vars
    }

    fn from(&mut self, words: &[String]) -> Result<(), Box<dyn Error>> {
        if self.image.is_some() {
            return Err("a second FROM: multi-stage builds are not supported".into());
        }
        let [reference] = words else {
            let why = "multi-stage builds (AS) and FROM's flags are not supported";
            return Err(format!("{}: {why}", words.join(" ")).into());
        };
        if reference == "scratch" {
            return Err("FROM scratch is not supported".into());
        }
        let (hex, _) = store::image(self.data, reference)?;
        eprintln!("pbox build: FROM {reference}: sha256:{hex}");
        fs::write(self.record.join("from"), format!("{reference} sha256:{hex}\n"))?;
        self.image = Some(Manifest::read(self.data, &hex)?);
        Ok(())
    }

    /// The image so far stored: its manifest's hex and its files, mapped.
    fn stored(&mut self) -> Result<(String, Vec<crate::Layer>), Box<dyn Error>> {
        let hex = self.image.as_mut().ok_or("before FROM")?.store(self.data)?;
        let layers = store::layers(self.data, &hex)?;
        Ok((hex, layers))
    }

    /// RUN: `args` run in a new environment of the image so far, as its
    /// config's user (by the image's `runuser`), with its variables, the
    /// ARGs that no ENV sets added; what it changed the next layer. Its
    /// journal is `<line>.journal` in the record.
    fn run(&mut self, line: usize, args: &str) -> Result<(), Box<dyn Error>> {
        if let Some(flag) = args.strip_prefix("--") {
            let flag = flag.split_whitespace().next().unwrap_or_default();
            return Err(format!("--{flag}: RUN's flags are not supported").into());
        }
        let mut argv = command(args);
        let (hex, layers) = self.stored()?;
        let config = oci::config(self.data, &hex)?;
        let set =
            |name: &str| config.env.iter().any(|e| e.split_once('=').unwrap_or_default().0 == name);
        let unset = self.args.iter().filter(|(name, _)| !set(name));
        let mut vars: Vec<String> = unset.map(|(k, v)| format!("{k}={v}")).collect();
        let image = self.image.as_ref().unwrap();
        let user = image.config["config"]["User"].as_str().unwrap_or_default();
        let user = user.split(':').next().unwrap_or_default();
        if !["", "root", "0"].contains(&user) {
            argv.splice(0..0, ["runuser", "-u", user, "--"].map(String::from));
            // HOME is the user's, as docker sets it, unless an ENV sets it.
            if let Some(home) = home(&layers, user).filter(|_| !set("HOME")) {
                vars.push(format!("HOME={home}"));
            }
        }
        // No file of its layer newer than the image was made (`oci::changes`).
        let newest = Some(config.created / 1_000_000_000);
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
            let ran =
                env.exec("", &argv, &vars, false, Box::new(io::empty()), out, &mut io::stderr());
            let (code, _) = ran?;
            if code != 0 {
                return Err(format!("exit code {code}").into());
            }
            env.changed(|dump, listing| oci::changes(data, &hex, dump, listing, newest))
        })();
        let stopped = env.stop();
        self.image.as_mut().unwrap().push(made?)?;
        Ok(stopped?)
    }

    /// COPY (and ADD, of what COPY copies): `args`, `[--chown=<uid>[:<gid>]]
    /// [--chmod=<octal>] <src>... <dest>`, each source from the context
    /// into a layer the host makes, owned by root unless `--chown` says.
    /// A directory's contents go into `dest`; a file goes to `dest`, or into
    /// it if it ends in `/`, there are several sources, or the image has a
    /// directory there. A relative `dest` is from WORKDIR.
    fn copy(
        &mut self,
        args: &str,
        vars: &HashMap<String, String>,
        add: bool,
    ) -> Result<(), Box<dyn Error>> {
        let mut rest = args;
        let mut how = How { uid: 0, gid: 0, mode: None };
        while let Some(flag) = rest.strip_prefix("--") {
            let (flag, after) = flag.split_once(char::is_whitespace).unwrap_or((flag, ""));
            match flag.split_once('=') {
                Some(("chown", owner)) => {
                    let (uid, gid) = owner.split_once(':').unwrap_or((owner, owner));
                    let number =
                        |n: &str| n.parse().map_err(|_| format!("--chown={owner}: by number only"));
                    (how.uid, how.gid) = (number(uid)?, number(gid)?);
                }
                Some(("chmod", given)) => {
                    let mode = u32::from_str_radix(given, 8).ok().filter(|&m| m <= 0o7777);
                    how.mode = Some(mode.ok_or(format!("--chmod={given}: not an octal mode"))?);
                }
                Some(("from", _)) => {
                    return Err("--from: multi-stage builds are not supported".into());
                }
                _ => return Err(format!("--{flag} is not supported").into()),
            }
            rest = after.trim_start();
        }
        let mut all = match json_array(rest) {
            Some(all) => all,
            None => words(rest, vars)?,
        };
        let dest = all.pop().filter(|_| !all.is_empty()).ok_or("a source and a destination")?;
        let config = &self.image.as_ref().ok_or("before FROM")?.config["config"];
        // `.` and `..` resolved, the root's slash dropped: a layer's path.
        let at: PathBuf = Path::new(workdir(config)).join(&dest).components().collect();
        let at = at.to_string_lossy().trim_start_matches('/').to_owned();
        // Each source, followed if a symlink, and inside the context.
        let context = fs::canonicalize(self.context)?;
        let mut sources = Vec::new();
        for src in &all {
            if src.contains(['*', '?', '[']) {
                return Err(format!("{src}: wildcards are not supported").into());
            }
            if add && src.contains("://") {
                return Err(format!("{src}: ADD of a URL is not supported").into());
            }
            let rel = Path::new(src);
            let path = self.context.join(rel.strip_prefix("/").unwrap_or(rel));
            let path = fs::canonicalize(&path).map_err(|e| format!("{src}: {e}"))?;
            if !path.starts_with(&context) {
                return Err(format!("{src}: outside the context").into());
            }
            let meta = fs::metadata(&path)?;
            if add && meta.is_file() && is_archive(&path)? {
                return Err(format!("{src}: ADD of an archive (unpacked) is not supported").into());
            }
            sources.push((path, meta));
        }
        let several = dest.ends_with('/') || dest.ends_with("/.") || dest == "." || all.len() > 1;
        let a_file = sources.iter().any(|(_, meta)| !meta.is_dir());
        // A WORKDIR's directory is one, though no RUN has made it yet.
        let into = several || self.workdirs.contains(&at) || (a_file && self.is_dir(&at)?);
        let layer = oci::store_tar(self.data, |out| {
            let mut tar = tar::Builder::new(out);
            for (path, meta) in &sources {
                if meta.is_dir() {
                    // A directory's contents, not itself: `dest` is made if missing.
                    self.contents(&mut tar, path, &at, &how)?;
                } else if into {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    self.append(&mut tar, path, meta, &join(&at, &name), &how)?;
                } else {
                    self.append(&mut tar, path, meta, &at, &how)?;
                }
            }
            tar.into_inner()?;
            Ok(())
        })?;
        self.image.as_mut().unwrap().push(layer)
    }

    /// Whether the image so far has a directory at `path` (from the root).
    fn is_dir(&mut self, path: &str) -> Result<bool, Box<dyn Error>> {
        let (_, layers) = self.stored()?;
        let meta = Meta::new(layers.last().unwrap());
        Ok(meta.walk(ROOT, path.as_bytes()).is_some_and(|ino| meta.mode(ino) & S_IFMT == S_IFDIR))
    }

    /// Into `tar` as `name`, the context's `path` (`meta` its metadata),
    /// owned and moded as `how` says: a file, a symlink, or a directory and
    /// all in it (`contents`); sockets,
    /// fifos and devices are left out, as is what .dockerignore names.
    fn append<W: Write>(
        &self,
        tar: &mut tar::Builder<W>,
        path: &Path,
        meta: &Metadata,
        name: &str,
        how: &How,
    ) -> Result<(), Box<dyn Error>> {
        if self.ignored.iter().any(|ignored| path.starts_with(ignored)) {
            return Ok(());
        }
        let mut header = tar::Header::new_ustar();
        header.set_mode(how.mode.unwrap_or(meta.mode() & 0o7777));
        header.set_uid(how.uid.into());
        header.set_gid(how.gid.into());
        header.set_mtime(meta.mtime().max(0) as u64);
        header.set_size(0);
        if meta.is_dir() {
            header.set_entry_type(tar::EntryType::Directory);
            tar.append_data(&mut header, format!("{name}/"), io::empty())?;
            self.contents(tar, path, name, how)?;
        } else if meta.is_symlink() {
            header.set_entry_type(tar::EntryType::Symlink);
            tar.append_link(&mut header, name, fs::read_link(path)?)?;
        } else if meta.is_file() {
            header.set_size(meta.len());
            tar.append_data(&mut header, name, File::open(path)?)?;
        }
        Ok(())
    }

    /// What is in the context's directory `dir`, into `tar` under `name`
    /// (`append`'s), by name, so the same files make the same layer.
    fn contents<W: Write>(
        &self,
        tar: &mut tar::Builder<W>,
        dir: &Path,
        name: &str,
        how: &How,
    ) -> Result<(), Box<dyn Error>> {
        let names = fs::read_dir(dir)?.map(|e| Ok(e?.file_name()));
        let mut names = names.collect::<io::Result<Vec<_>>>()?;
        names.sort();
        for child in names {
            let at = dir.join(&child);
            let meta = fs::symlink_metadata(&at)?;
            self.append(tar, &at, &meta, &join(name, &child.to_string_lossy()), how)?;
        }
        Ok(())
    }
}

/// COPY's owner and mode for what it copies (`--chown`, `--chmod`; the
/// file's own mode without one).
struct How {
    uid: u32,
    gid: u32,
    mode: Option<u32>,
}

/// A config's WORKDIR, `/` if it has none.
fn workdir(config: &Value) -> &str {
    config["WorkingDir"].as_str().filter(|d| !d.is_empty()).unwrap_or("/")
}

fn owned((k, v): (&str, &str)) -> (String, String) {
    (k.to_owned(), v.to_owned())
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

/// `path`'s child `name`, as a layer's path.
fn join(path: &str, name: &str) -> String {
    if path.is_empty() { name.to_owned() } else { format!("{path}/{name}") }
}

/// `user`'s home in `image`'s /etc/passwd, if it has a line.
fn home(image: &[crate::Layer], user: &str) -> Option<String> {
    let passwd = oci::file(image, "etc/passwd")?;
    let passwd = String::from_utf8_lossy(&passwd);
    let line = passwd.lines().find(|line| line.split(':').next() == Some(user))?;
    Some(line.split(':').nth(5)?.to_owned())
}

/// What the context's .dockerignore names (paths alone: a pattern is
/// refused), as paths in the context.
fn ignored(context: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let Ok(text) = fs::read_to_string(context.join(".dockerignore")) else {
        return Ok(Vec::new());
    };
    let lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
    let mut paths = Vec::new();
    for line in lines {
        if line.contains(['*', '?', '[', '!']) {
            return Err(format!(".dockerignore: {line}: only plain paths are supported").into());
        }
        paths.push(context.join(line.trim_matches('/')));
    }
    Ok(paths)
}

/// Whether `path` is an archive ADD would unpack: tar, gzip, bzip2, or xz.
fn is_archive(path: &Path) -> io::Result<bool> {
    let mut head = Vec::new();
    File::open(path)?.take(262).read_to_end(&mut head)?;
    let magic: [&[u8]; 3] = [b"\x1f\x8b", b"BZh", b"\xfd7zXZ\0"];
    let tar = head.get(257..262) == Some(b"ustar");
    Ok(tar || magic.iter().any(|m| head.starts_with(m)))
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
            context,
            ignored: Vec::new(),
            image: Some(Manifest { manifest: json!({}), config }),
            given: HashMap::from([("V".into(), "given".into())]),
            args: HashMap::new(),
            cmd_set: false,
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
        let text = "ARG V\nARG D=def\nARG UNSET\nENV A=1 B=\"$V $D\" PATH=/x:$PATH\nENV OLD the value\n\
            WORKDIR /app\nWORKDIR sub\nUSER agent:agent\nENTRYPOINT [\"/e\"]\nLABEL a=b\n";
        steps(&mut b, text).unwrap();
        let config = &b.image.as_ref().unwrap().config["config"];
        let env = json!(["PATH=/x:/bin", "A=1", "B=given def", "OLD=the value"]);
        assert_eq!(config["Env"], env);
        assert_eq!(
            b.args,
            HashMap::from([("V".into(), "given".into()), ("D".into(), "def".into())])
        );
        assert_eq!(config["WorkingDir"], "/app/sub");
        assert_eq!(b.workdirs, ["app", "app/sub"], "directories, for a COPY into them");
        assert_eq!(config["User"], "agent:agent");
        assert_eq!(config["Entrypoint"], json!(["/e"]));
        assert_eq!(config["Cmd"], Value::Null, "the base image's CMD, which ENTRYPOINT drops");
        // A CMD given before an ENTRYPOINT stays.
        steps(&mut b, "CMD run it\nENTRYPOINT e2 $A\n").unwrap();
        let config = &b.image.as_ref().unwrap().config["config"];
        assert_eq!(config["Cmd"], json!(["/bin/sh", "-c", "run it"]));
        assert_eq!(config["Entrypoint"], json!(["/bin/sh", "-c", "e2 $A"]));
        assert!(steps(&mut b, "ENV A=1 B\n").unwrap_err().contains("B: not K=V"));
    }

    /// Each instruction pbox build doesn't support ends the build with a
    /// message naming it, before it reaches the store.
    #[test]
    fn refusals() {
        let base = std::env::temp_dir().join(format!("pbox-build-refusals-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let context = base.join("context");
        fs::create_dir_all(&context).unwrap();
        fs::write(base.join("outside"), b"o").unwrap();
        std::os::unix::fs::symlink("..", context.join("up")).unwrap();
        fs::write(context.join("a.tar.gz"), b"\x1f\x8b\x08rest").unwrap();
        fs::write(context.join("f"), b"f").unwrap();
        let refused = [
            ("FROM busybox AS build", "multi-stage builds (AS)"),
            ("FROM scratch", "FROM scratch is not supported"),
            ("RUN --mount=type=cache,target=/c true", "--mount=type=cache,target=/c: RUN's flags"),
            ("COPY --from=build /a /b", "--from: multi-stage builds are not supported"),
            ("COPY --link f /x/", "--link is not supported"),
            ("COPY --chmod=17777 f /x/", "--chmod=17777: not an octal mode"),
            ("ADD https://example.com/x /x", "ADD of a URL is not supported"),
            ("ADD a.tar.gz /x/", "ADD of an archive (unpacked) is not supported"),
            ("COPY *.txt /x/", "wildcards are not supported"),
            ("COPY ../outside /x/", "outside the context"),
            ("COPY up/outside /x/", "outside the context"),
            ("COPY --chown=agent f /x/", "--chown=agent: by number only"),
            ("ONBUILD RUN true", "ONBUILD not supported"),
            ("HEALTHCHECK CMD true", "HEALTHCHECK not supported"),
            ("SHELL [\"/bin/bash\", \"-c\"]", "SHELL not supported"),
            ("FROB x", "FROB not an instruction"),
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
        fs::write(context.join(".dockerignore"), "plain/path\n*.log\n").unwrap();
        let e = ignored(&context).unwrap_err().to_string();
        assert!(e.contains("*.log: only plain paths"), "{e}");
        fs::remove_dir_all(&base).unwrap();
    }
}
