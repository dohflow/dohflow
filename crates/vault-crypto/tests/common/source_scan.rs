#![allow(dead_code)]
//! The workspace source walk and the path classifier that the source-scan guards share
//! (personal-cfo-1cltt). A path is classified by its components relative to the workspace root,
//! never by a substring of the path as printed: the root is `CARGO_MANIFEST_DIR/../..`, so every
//! printed path runs through `crates/vault-crypto/`.
//!
//! The predicates are pure functions of (relative components, test roots, file text), so that the
//! real scans and their fixtures call the same code. There are no tests here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Fewer guarded files than this means a scan is exempting what it should read.
pub const MIN_GUARDED_FILES: usize = 100;

pub const PRODUCER_WINDOW_OPENER: &str = "ReceiverOpener::for_producer(";

const RECEIVER_FILE: [&str; 4] = ["crates", "vault-crypto", "src", "sync_envelope.rs"];

pub const SNAPSHOT_OPENER_CTOR: &str = "SnapshotOpener::new(";
const HAND_ROLLED_OPEN: &str = "fn open(&self, container: &ParsedContainer";
const SNAPSHOT_OBJECT_TYPE: &str = "OBJECT_SNAPSHOT";

/// The one function through which code outside `vault-crypto` may open a snapshot. Every
/// occurrence of the name counts, in code, comments and longer names.
pub const VERIFIED_OPEN: &str = "open_verified_snapshot";

const VERIFIED_OPEN_HEADER: &str = "pub fn open_verified_snapshot(";
const FORWARD_HEADER: &str = "pub fn fetch_genesis<";
const JOIN_HEADER: &str = "pub fn fetch_root<";

const GAP_FILE: [&str; 4] = ["crates", "db-worker", "src", "sync_genesis_gap.rs"];
const JOIN_FILE: [&str; 4] = ["crates", "db-worker", "src", "sync_join.rs"];
const SNAPSHOT_FILE: [&str; 4] = ["crates", "vault-crypto", "src", "sync_snapshot.rs"];

/// The whole of the function, in [`normal_form`].
pub const PINNED_VERIFIED_OPEN: &str = "pub fn open_verified_snapshot(key:&EpochKey,chain:&VerifiedState,container:&ParsedContainer<'_>)->Result<(Verified,EngineVersion),VerifiedOpenError>{let plaintext=SnapshotOpener::new(key,chain).open(container).map_err(VerifiedOpenError::Open)?;let engine=EngineVersion::new(&container.header.engine_version).map_err(|_|VerifiedOpenError::Open(SnapshotOpenFailure::NotASnapshot))?;Ok((verify_plaintext(&plaintext)?,engine))}";

/// The whole of its gap-repair caller, in [`normal_form`]: the call sits behind the bounded,
/// digest-checked copy and nothing follows it.
pub const PINNED_FORWARD: &str = "pub fn fetch_genesis<S:SnapshotService>(service:&S,vault_id:&[u8;16],snapshot_id:&[u8;16],container_sha256:&[u8;32],proof:&GenesisProof<'_>,dest:&Path)->Result<(Verified,EngineVersion),GapError>{{let mut reader=service.get_snapshot(vault_id,snapshot_id)?;let mut file=File::create(dest)?;copy_snapshot_container(&mut reader,&mut file,MAX_GENESIS_CONTAINER_BYTES,Some(container_sha256))?;file.sync_all()?;}let mut bytes=Vec::new();File::open(dest)?.read_to_end(&mut bytes)?;let parsed=parse_container(&bytes).map_err(|_|GapError::Open(SnapshotOpenFailure::NotASnapshot))?;vault_crypto::sync_snapshot::open_verified_snapshot(proof.epoch_key,proof.chain,&parsed).map_err(GapError::from)}";

/// The whole of its join caller, in [`normal_form`]: the call sits behind the bounded copy into
/// a fresh scratch file, and the header is checked against the service's claim after it.
pub const PINNED_JOIN: &str = "pub fn fetch_root<S:SnapshotService+?Sized>(service:&S,vault_id:&[u8;16],key:&EpochKey,chain:&VerifiedState,own_engine_version:&EngineVersion,dest:&Path,max_bytes:u64)->Result<FetchedRoot,RootError>{let latest=service.latest_snapshot(vault_id)?.ok_or(RootError::NoSnapshot)?;if latest.key_epoch!=key.key_epoch(){return Err(RootError::WrongEpoch);}if key.vault_id()!=vault_id||chain.vault_id()!=vault_id||chain.epoch_key_commitment(key.key_epoch())!=Some(key.commitment()){return Err(RootError::KeyChainMismatch);}let mut reader=service.get_snapshot(vault_id,&latest.snapshot_id)?;let file=OpenOptions::new().read(true).write(true).create_new(true).open(dest).map_err(|_|RootError::ScratchIo)?;let mut scratch=Scratch(Some(dest));let bytes=read_bounded(file,&mut reader,max_bytes);scratch.remove()?;let bytes=bytes?;let parsed=parse_container(&bytes).map_err(|_|RootError::Open(SnapshotOpenFailure::NotASnapshot))?;let(snapshot,engine_version)=vault_crypto::sync_snapshot::open_verified_snapshot(key,chain,&parsed)?;let header=&parsed.header;if header.object_id!=latest.snapshot_id{return Err(RootError::SnapshotIdMismatch);}if header.base_seq!=latest.base_seq{return Err(RootError::PositionMismatch);}if&engine_version!=own_engine_version{return Err(RootError::UpdateRequired);}Ok(FetchedRoot{vault_id:header.vault_id,snapshot_id:header.object_id,root:header.base_seq,snapshot,engine_version,})}";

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

/// Whether this file constructs the snapshot opener where it may not.
pub fn constructs_snapshot_opener(
    rel: &[String],
    test_roots: &BTreeSet<Vec<String>>,
    text: &str,
) -> bool {
    !is_exempt(rel, test_roots) && text.contains(SNAPSHOT_OPENER_CTOR)
}

/// Whether this file implements a snapshot opener by hand where it may not.
pub fn hand_rolls_snapshot_opener(
    rel: &[String],
    test_roots: &BTreeSet<Vec<String>>,
    text: &str,
) -> bool {
    !is_exempt(rel, test_roots)
        && text.contains(HAND_ROLLED_OPEN)
        && text.contains(SNAPSHOT_OBJECT_TYPE)
}

/// `text` up to layout: runs of whitespace become one space, a space stays only between two word
/// characters, and a comma directly before `)` is dropped.
pub fn normal_form(text: &str) -> String {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::new();
    let mut spaced = false;
    for c in text.chars() {
        if c.is_whitespace() {
            spaced = true;
            continue;
        }
        if spaced && word(c) && out.chars().next_back().is_some_and(word) {
            out.push(' ');
        }
        spaced = false;
        if c == ')' && out.ends_with(',') {
            out.pop();
        }
        out.push(c);
    }
    out
}

/// The one line of `text` that starts with `header`, through the first later line that is exactly
/// `}`. No such line, two such lines or no closing line: `None`.
pub fn block(text: &str, header: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut headers = (0..lines.len()).filter(|&i| lines[i].starts_with(header));
    let (Some(start), None) = (headers.next(), headers.next()) else {
        return None;
    };
    let end = (start + 1..lines.len()).find(|&i| lines[i] == "}")?;
    Some(lines[start..=end].join("\n"))
}

fn holds_block(text: &str, header: &str, pinned: &str) -> bool {
    block(text, header).is_some_and(|found| normal_form(&found) == pinned)
}

/// Guarded code names the verified open exactly twice: once inside the pinned `fetch_genesis` of
/// the gap file and once inside the pinned `fetch_root` of the join file. On failure: every
/// guarded file that names it, with its count.
pub fn verified_open_has_two_pinned_callers(
    files: &[SourceFile],
    test_roots: &BTreeSet<Vec<String>>,
) -> Result<(), Vec<(String, usize)>> {
    let hits: Vec<(&SourceFile, usize)> = files
        .iter()
        .filter(|file| !is_exempt(&file.rel, test_roots))
        .map(|file| (file, file.text.matches(VERIFIED_OPEN).count()))
        .filter(|&(_, count)| count > 0)
        .collect();
    let pinned = |file: &SourceFile| {
        (file.rel == GAP_FILE && holds_block(&file.text, FORWARD_HEADER, PINNED_FORWARD))
            || (file.rel == JOIN_FILE && holds_block(&file.text, JOIN_HEADER, PINNED_JOIN))
    };
    match hits[..] {
        // Two different files, each a pinned one: the gap file and the join file.
        [(first, 1), (second, 1)] if first.rel != second.rel && pinned(first) && pinned(second) => {
            Ok(())
        }
        _ => Err(hits
            .iter()
            .map(|&(file, count)| (file.shown(), count))
            .collect()),
    }
}

fn vault_crypto_sources(files: &[SourceFile]) -> impl Iterator<Item = &SourceFile> {
    files
        .iter()
        .filter(|file| in_vault_crypto(&file.rel) && file.rel[2] == "src")
}

/// The lines that construct the snapshot opener in each file under `crates/vault-crypto/src`,
/// keyed by repository-relative path.
pub fn vault_crypto_opener_lines(files: &[SourceFile]) -> BTreeMap<String, usize> {
    vault_crypto_sources(files)
        .map(|file| {
            let lines = file.text.lines();
            let count = lines
                .filter(|line| line.contains(SNAPSHOT_OPENER_CTOR))
                .count();
            (file.shown(), count)
        })
        .filter(|&(_, count)| count > 0)
        .collect()
}

/// Under `crates/vault-crypto/src` the verified open is named once, by its definition: no
/// re-export, wrapper, macro or second definition.
pub fn verified_open_is_named_once_in_vault_crypto(files: &[SourceFile]) -> bool {
    let named: usize = vault_crypto_sources(files)
        .map(|file| file.text.matches(VERIFIED_OPEN).count())
        .sum();
    let defined = vault_crypto_sources(files)
        .flat_map(|file| file.text.lines())
        .filter(|line| line.starts_with(VERIFIED_OPEN_HEADER))
        .count();
    named == 1 && defined == 1
}

/// The verified open is, token for token, the pinned one.
pub fn verified_open_is_pinned(files: &[SourceFile]) -> bool {
    files.iter().any(|file| {
        file.rel == SNAPSHOT_FILE
            && holds_block(&file.text, VERIFIED_OPEN_HEADER, PINNED_VERIFIED_OPEN)
    })
}

/// The gap file's own half of the caller rule, for the crate that owns it: it names the verified
/// open once, and its `fetch_genesis` is the pinned one.
pub fn gap_file_forwards_to_the_verified_open(text: &str) -> bool {
    text.matches(VERIFIED_OPEN).count() == 1 && holds_block(text, FORWARD_HEADER, PINNED_FORWARD)
}
