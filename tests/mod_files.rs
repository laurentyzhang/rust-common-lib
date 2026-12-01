//! Every `mod.rs` holds only `mod` declarations and `use` lines; code lives in named files.

use std::fs;
use std::path::{Path, PathBuf};

/// Collects every `mod.rs` under `dir`.
fn mod_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            mod_files(&path, found);
        } else if path.file_name().is_some_and(|name| name == "mod.rs") {
            found.push(path);
        }
    }
}

/// Returns the lines of `source` that are not `mod` or `use` items, comments or attributes.
fn code_lines(source: &str) -> Vec<&str> {
    let mut code = Vec::new();
    // Inside a `use` that spans lines, until its `;`.
    let mut in_use = false;
    for line in source.lines().map(str::trim) {
        if in_use {
            in_use = !line.ends_with(';');
            continue;
        }
        if line.is_empty() || line.starts_with("//") || line.starts_with('#') {
            continue;
        }
        // Drop any visibility: `pub`, or `pub(...)`.
        let item = match line.strip_prefix("pub") {
            Some(rest) if rest.starts_with('(') => rest[rest.find(')').unwrap() + 1..].trim_start(),
            Some(rest) => rest.trim_start(),
            None => line,
        };
        if item.starts_with("mod ") {
            continue;
        }
        if item.starts_with("use ") {
            in_use = !line.ends_with(';');
            continue;
        }
        code.push(line);
    }
    code
}

#[test]
fn mod_files_hold_only_mod_and_use() {
    let mut files = Vec::new();
    mod_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let offenders: Vec<String> = files
        .iter()
        .filter_map(|path| {
            let source = fs::read_to_string(path).unwrap();
            let code = code_lines(&source);
            (!code.is_empty()).then(|| format!("{}: {code:?}", path.display()))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "mod.rs files with code; move it into named files:\n{}",
        offenders.join("\n")
    );
}
