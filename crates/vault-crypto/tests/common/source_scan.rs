#![allow(dead_code)]
//! The workspace source walk and the path classifier that the source-scan guards share
//! (personal-cfo-1cltt). A path is classified by its components relative to the workspace root,
//! never by a substring of the path as printed: the root is `CARGO_MANIFEST_DIR/../..`, so every
//! printed path runs through `crates/vault-crypto/`.
//!
//! The predicates are pure functions of (relative components, test roots, file text), so that the
//! real scans and their fixtures call the same code. There are no tests here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Fewer guarded files than this means a scan is exempting what it should read.
pub const MIN_GUARDED_FILES: usize = 100;

pub const PRODUCER_WINDOW_OPENER: &str = "ReceiverOpener::for_producer(";

const RECEIVER_FILE: [&str; 4] = ["crates", "vault-crypto", "src", "sync_envelope.rs"];

pub struct SourceFile {
    pub rel: Vec<String>,
    pub text: String,
}

impl SourceFile {
    pub fn shown(&self) -> String {
        self.rel.join("/")
    }
}

#[derive(Default)]
pub struct Tree {
    /// Every `.rs` file under `crates` and `apps`.
    pub files: Vec<SourceFile>,
    /// Every directory named `tests` that sits beside a `Cargo.toml`.
    pub test_roots: BTreeSet<Vec<String>>,
}

impl Tree {
    pub fn guarded_files(&self) -> usize {
        self.files
            .iter()
            .filter(|file| !is_exempt(&file.rel, &self.test_roots))
            .count()
    }
}

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The components of `path` below `root`, or `None` if it is not below it.
pub fn relative_components(root: &Path, path: &Path) -> Option<Vec<String>> {
    let relative = path.strip_prefix(root).ok()?;
    Some(
        relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect(),
    )
}

fn must_be_relative(root: &Path, path: &Path) -> Vec<String> {
    relative_components(root, path)
        .unwrap_or_else(|| panic!("{} is not under {}", path.display(), root.display()))
}

pub fn walk(root: &Path) -> Tree {
    let mut tree = Tree::default();
    let mut stack = vec![root.join("crates"), root.join("apps")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut has_manifest = false;
        let mut has_tests = false;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                has_tests |= name == "tests";
                if name != "target" && name != "node_modules" && !name.starts_with('.') {
                    stack.push(path);
                }
            } else if name == "Cargo.toml" {
                has_manifest = true;
            } else if name.ends_with(".rs") {
                tree.files.push(SourceFile {
                    rel: must_be_relative(root, &path),
                    text: std::fs::read_to_string(&path).unwrap_or_default(),
                });
            }
        }
        if has_manifest && has_tests {
            let mut tests = must_be_relative(root, &dir);
            tests.push("tests".to_owned());
            tree.test_roots.insert(tests);
        }
    }
    tree
}

pub fn in_vault_crypto(rel: &[String]) -> bool {
    rel.len() > 2 && rel[0] == "crates" && rel[1] == "vault-crypto"
}

pub fn in_test_root(rel: &[String], test_roots: &BTreeSet<Vec<String>>) -> bool {
    test_roots
        .iter()
        .any(|root| rel.len() > root.len() && rel.starts_with(root))
}

pub fn is_receiver_file(rel: &[String]) -> bool {
    rel == RECEIVER_FILE
}

/// Where the producer-window and snapshot-opener literals are allowed.
pub fn is_exempt(rel: &[String], test_roots: &BTreeSet<Vec<String>>) -> bool {
    in_vault_crypto(rel) || in_test_root(rel, test_roots)
}

/// Whether this file uses the producer-window opener where it may not.
pub fn misuses_producer_window(
    rel: &[String],
    test_roots: &BTreeSet<Vec<String>>,
    text: &str,
) -> bool {
    !is_exempt(rel, test_roots) && text.contains(PRODUCER_WINDOW_OPENER)
}

/// One entry for each `impl ... EnvelopeOpener for` line in the file: whether it is allowed, as
/// the receiver path or as a marked test double in a test root.
pub fn envelope_opener_impls(
    rel: &[String],
    test_roots: &BTreeSet<Vec<String>>,
    text: &str,
) -> Vec<bool> {
    let lines: Vec<&str> = text.lines().collect();
    let mut allowed = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        if t.starts_with("impl") && t.contains("EnvelopeOpener for") {
            let preceding = lines[i.saturating_sub(4)..i].join("\n");
            let marked = preceding.contains("TEST DOUBLE");
            allowed.push(is_receiver_file(rel) || (in_test_root(rel, test_roots) && marked));
        }
    }
    allowed
}
