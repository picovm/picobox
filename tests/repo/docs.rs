//! The docs (the Markdown files at the root and in docs/) name only what
//! exists: every path they put in backticks is a file or directory, every
//! Rust item (`a::b`) is defined, and every source file is named by some
//! doc. What they say about it is for review to check.

use picobox_tests::root;
use std::fs;
use std::path::{Path, PathBuf};

/// The docs, with their text.
fn docs() -> Vec<(PathBuf, String)> {
    let root = root();
    let mut paths = Vec::new();
    for dir in [root.clone(), root.join("docs")] {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "md") {
                paths.push(path);
            }
        }
    }
    (paths.into_iter())
        .map(|path| {
            let text = fs::read_to_string(&path).unwrap();
            (path, text)
        })
        .collect()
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
    let root = root();
    let mut all = Vec::new();
    files(&root, &mut all);
    let rust: Vec<String> = (all.iter())
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .map(|p| fs::read_to_string(p).unwrap())
        .collect();
    let exists = |path: &str| {
        let path = path.trim_end_matches('/');
        root.join(path).exists() || all.iter().any(|f| f.ends_with(path))
    };
    let defined = |name: &str| {
        let kinds = ["fn", "struct", "enum", "const", "static", "mod", "type", "trait"];
        rust.iter().any(|src| {
            kinds.iter().any(|k| src.contains(&format!("{k} {name}")))
                || src.contains(&format!("    {name}(")) // an enum variant
                || src.contains(&format!("    {name},"))
                || src.contains(&format!("    {name} {{")) // a variant with fields
                || src.contains(&format!("    {name} = ")) // a variant with its value
        })
    };
    let mut wrong = Vec::new();
    for (path, text) in docs() {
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
            if is_item && !defined(q.rsplit("::").next().unwrap()) {
                wrong.push(format!("{doc}: nothing defines {q}"));
            }
        }
    }
    // And every source file (not a test) is some doc's business.
    let text: String = docs().into_iter().map(|(_, t)| t).collect();
    for f in all.iter().filter(|p| p.extension().is_some_and(|e| e == "rs")) {
        let rel = f.strip_prefix(&root).unwrap();
        let in_src = rel.components().any(|c| c.as_os_str() == "src");
        if !rel.to_string_lossy().starts_with("picobox")
            || !in_src
            || ["lib.rs", "main.rs", "build.rs"]
                .contains(&&*f.file_name().unwrap().to_string_lossy())
        {
            continue;
        }
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        if !text.contains(&name) {
            wrong.push(format!("no doc names {}", rel.display()));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// No merge or patch leftover is tracked: a `.merge_file_*` copy of the
/// kernel's main.rs was once committed by mistake.
#[test]
fn no_merge_leftovers_tracked() {
    let out = std::process::Command::new("git").args(["ls-files"]).current_dir(root()).output();
    let listed = String::from_utf8(out.unwrap().stdout).unwrap();
    let leftover = |path: &&str| {
        let name = path.rsplit('/').next().unwrap();
        name.starts_with(".merge_file_") || name.ends_with(".orig") || name.ends_with(".rej")
    };
    let found: Vec<&str> = listed.lines().filter(leftover).collect();
    assert!(found.is_empty(), "tracked leftovers: {found:?}");
}
