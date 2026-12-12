//! The docs (README.md, docs/*.md) name only what exists: every
//! path they put in backticks is a file or directory, every Rust item
//! (`a::b`) is defined, and every source file is named by some doc. What
//! they say about it is for review to check. Archived documents are not read: it
//! is history, and names what is gone; only its index is, for a row per
//! plan.

use picobox_tests::root;
use std::fs;
use std::path::{Path, PathBuf};

/// The docs, with their text.
fn docs() -> Vec<(PathBuf, String)> {
    let root = root();
    let mut paths = vec![root.join("README.md"), root.join("AGENTS.md"), root.join("TODO.md")];
    for entry in fs::read_dir(root.join("docs")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "md") {
            paths.push(path);
        }
    }
    (paths.into_iter())
        .map(|path| {
            let text = fs::read_to_string(&path).unwrap();
            (path, text)
        })
        .collect()
}

/// Files under `dir`, recursively, but for build output, data, and the
/// related-work notes, which name no source files.
fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();
        if name.starts_with('.') || ["target", "data", "related", "paper"].contains(&&*name) {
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
                || src.contains(&format!("    {name} = ")) // a variant with its value
        })
    };
    let mut wrong = Vec::new();
    for (doc, text) in docs() {
        let doc = doc.strip_prefix(&root).unwrap().display().to_string();
        for q in quoted(&text) {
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

/// Every plan, open or closed (a page
/// or a directory), has a row in the plan index.
#[test]
fn every_plan_has_a_row() {
    let root = root();
    let index = fs::read_to_string(root.join("docs/archive/README.md")).unwrap();
    let mut missing = Vec::new();
    for dir in ["docs/plans", "docs/archive"] {
        for entry in fs::read_dir(root.join(dir)).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let Some(rest) = name.strip_prefix('P') else { continue };
            let number: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if !number.is_empty() && !index.contains(&format!("| P{number} |")) {
                missing.push(format!("{dir}/{name}"));
            }
        }
    }
    assert!(missing.is_empty(), "no row in docs/archive/README.md for {missing:?}");
}

/// No merge or patch leftover is tracked: 2793a4ff committed a
/// `.merge_file_*` copy of the kernel's main.rs by mistake.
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
