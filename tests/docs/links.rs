//! The docs (the Markdown files at the root and in docs/) name only what
//! exists: every path they put in backticks is a file or directory, every
//! Rust item (`a::b`) is defined in `a` (or in the file defining `a`), and
//! every relative link is a file. What they say about it is for review to
//! check.

use std::fs;
use std::path::{Path, PathBuf};

/// The docs, with their text.
fn docs(root: &Path) -> Vec<(PathBuf, String)> {
    let mut docs = Vec::new();
    for dir in [root.to_owned(), root.join("docs")] {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "md") {
                let text = fs::read_to_string(&path).unwrap();
                docs.push((path, text));
            }
        }
    }
    docs
}

/// Files under `dir`, recursively, but for build output and data.
fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();
        if name.starts_with('.') || ["target", "data"].contains(&&*name) {
            continue;
        }
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// What the docs put in backticks.
fn quoted(text: &str) -> impl Iterator<Item = &str> {
    text.split("```")
        .step_by(2) // not code blocks
        .flat_map(|t| t.split('`').skip(1).step_by(2))
}

/// A brace path, `src/{a,b}.rs`, as the paths it names; anything else as
/// it is.
fn expand(q: &str) -> Vec<String> {
    let Some((head, rest)) = q.split_once('{') else { return vec![q.to_string()] };
    let Some((choices, tail)) = rest.split_once('}') else { return vec![q.to_string()] };
    choices.split(',').map(|c| format!("{head}{c}{tail}")).collect()
}

/// The targets of the docs' relative links, `[text](target#anchor)`,
/// without the anchor.
fn linked(text: &str) -> impl Iterator<Item = &str> {
    (text.split("](").skip(1))
        .map(|t| t.split(')').next().unwrap())
        .filter(|t| !t.contains("://") && !t.starts_with('#'))
        .map(|t| t.split('#').next().unwrap())
}

#[test]
fn docs_name_what_exists() {
    let root = Path::new("../..").canonicalize().unwrap();
    let mut all = Vec::new();
    files(&root, &mut all);
    let rust: Vec<(&PathBuf, String)> = (all.iter())
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .map(|p| (p, fs::read_to_string(p).unwrap()))
        .collect();
    let exists = |path: &str| {
        let path = path.trim_end_matches('/');
        root.join(path).exists() || all.iter().any(|f| f.ends_with(path))
    };
    // `name` as a whole word, after one of `before`.
    let has = |src: &str, before: &[&str], name: &str| {
        before.iter().any(|b| {
            let pattern = format!("{b}{name}");
            src.match_indices(&pattern).any(|(at, _)| {
                let next = src[at + pattern.len()..].chars().next();
                !next.is_some_and(|c| c.is_alphanumeric() || c == '_')
            })
        })
    };
    let items = ["fn ", "struct ", "enum ", "const ", "static ", "mod ", "type ", "trait "];
    let containers = ["mod ", "struct ", "enum ", "trait ", "type ", "impl "];
    let defines = |src: &str, name: &str| {
        // An enum variant (alone, with fields, or with its value) or a field.
        let member = ["(", ",", " {", " = ", ": "].map(|after| format!("    {name}{after}"));
        let public_field = format!("pub {name}: ");
        has(src, &items, name)
            || member.iter().any(|m| src.contains(m.as_str()))
            || src.contains(&public_field)
    };
    // `parent::name`: `name` is defined in the module `parent` (a crate, a
    // file, or a directory of files), or in a file that defines `parent`
    // (a module inline, or a type).
    let defined = |parent: &str, name: &str| {
        let crate_dir = parent.replace('_', "-");
        rust.iter().any(|(path, src)| {
            if !src.contains(name) {
                return false;
            }
            let path = path.strip_prefix(&root).unwrap();
            let in_module =
                (path.with_extension("").iter()).any(|c| c == parent || c == crate_dir.as_str());
            (in_module || has(src, &containers, parent)) && defines(src, name)
        })
    };
    let mut wrong = Vec::new();
    for (path, text) in docs(&root) {
        let doc = path.strip_prefix(&root).unwrap().display().to_string();
        for target in linked(&text) {
            if !path.parent().unwrap().join(target).exists() {
                wrong.push(format!("{doc}: no file {target} to link to"));
            }
        }
        for q in quoted(&text).flat_map(expand) {
            let q = q.trim_end_matches("()");
            let word = |c: char| c.is_alphanumeric() || "_/.-".contains(c);
            let is_path = q.chars().all(word)
                && !q.starts_with(['/', '-', '.'])
                && (q.contains('/')
                    || [".rs", ".md", ".sh", ".json", ".toml", ".py"]
                        .iter()
                        .any(|e| q.ends_with(e)));
            // Ours: under a top-level directory of the repo (not data/, made at
            // run time), or a source file; other projects' paths are not.
            let first = q.split('/').next().unwrap();
            let ours = if q.contains('/') {
                first != "data" && root.join(first).is_dir()
            } else {
                q.ends_with(".rs") || root.join(q).exists()
            };
            if is_path && ours && !exists(q) {
                wrong.push(format!("{doc}: no file {q}"));
            }
            let is_item = q.contains("::")
                && q.split("::")
                    .all(|s| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_'));
            if is_item {
                let (parent, name) = q.rsplit_once("::").unwrap();
                let parent = parent.rsplit("::").next().unwrap();
                if !defined(parent, name) {
                    wrong.push(format!("{doc}: nothing defines {q}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
