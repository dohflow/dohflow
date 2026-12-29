//! Fixtures for the classifier and predicates of the source-scan guards (personal-cfo-1cltt).
//! Paths are built one component at a time, so the rows hold on every platform.
//!
//! The real scans read this file too. No line of it may start with `impl` and name the envelope
//! opener trait, so those fixture texts begin inside a string.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[path = "common/source_scan.rs"]
mod source_scan;

use source_scan::{
    block, constructs_snapshot_opener, envelope_opener_impls,
    gap_file_forwards_to_the_verified_open, hand_rolls_snapshot_opener, is_exempt,
    is_receiver_file, misuses_producer_window, normal_form, relative_components,
    vault_crypto_opener_lines, verified_open_has_two_pinned_callers,
    verified_open_is_named_once_in_vault_crypto, verified_open_is_pinned, SourceFile,
};

fn components(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

fn join(base: &Path, parts: &[&str]) -> PathBuf {
    parts
        .iter()
        .fold(base.to_path_buf(), |path, part| path.join(part))
}

fn test_roots() -> BTreeSet<Vec<String>> {
    [
        &["crates", "vault-crypto", "tests"][..],
        &["crates", "sync-core", "tests"],
        &["crates", "db-worker", "tests"],
        &["crates", "connectors", "simplefin-adapter", "tests"],
        &["apps", "desktop", "src-tauri", "tests"],
    ]
    .into_iter()
    .map(components)
    .collect()
}

/// The path of `parts` in a checkout at `checkout`, classified as the walk would.
fn relative_in(checkout: &[&str], parts: &[&str]) -> Vec<String> {
    let root = join(Path::new("/"), checkout);
    relative_components(&root, &join(&root, parts)).expect("below the root")
}

const NEAR_LOOKALIKE: [&str; 7] = [
    "crates",
    "db-worker",
    "src",
    "crates",
    "vault-crypto",
    "src",
    "sync_envelope.rs",
];

#[test]
fn paths_are_exempt_only_in_vault_crypto_and_in_test_roots() {
    let checkout = &["home", "dev", "dohflow"][..];
    let under_tests = &["srv", "tests", "dohflow"][..];
    let under_vault_crypto = &["srv", "crates", "vault-crypto", "dohflow"][..];
    let rows: [(&str, &[&str], &[&str], bool); 17] = [
        (
            "PF01",
            checkout,
            &["crates", "db-worker", "src", "sync_genesis_gap.rs"],
            false,
        ),
        (
            "PF02",
            checkout,
            &["crates", "vault-crypto", "src", "sync_snapshot.rs"],
            true,
        ),
        (
            "PF03",
            checkout,
            &["crates", "vault-crypto", "tests", "sync_snapshot.rs"],
            true,
        ),
        (
            "PF04",
            checkout,
            &["crates", "sync-core", "tests", "liveness.rs"],
            true,
        ),
        (
            "PF05",
            checkout,
            &["crates", "connectors", "simplefin-adapter", "tests", "a.rs"],
            true,
        ),
        (
            "PF06",
            checkout,
            &["apps", "desktop", "src-tauri", "tests", "a.rs"],
            true,
        ),
        (
            "PF07",
            checkout,
            &["apps", "desktop", "src-tauri", "src", "ipc", "commands.rs"],
            false,
        ),
        (
            "PF08",
            under_tests,
            &["crates", "db-worker", "src", "a.rs"],
            false,
        ),
        (
            "PF09",
            under_vault_crypto,
            &["crates", "db-worker", "src", "a.rs"],
            false,
        ),
        (
            "PF10",
            checkout,
            &[
                "crates",
                "db-worker",
                "src",
                "crates",
                "vault-crypto",
                "a.rs",
            ],
            false,
        ),
        (
            "PF11",
            checkout,
            &["crates", "vault-crypto-extras", "src", "a.rs"],
            false,
        ),
        (
            "PF12",
            checkout,
            &["crates", "db-worker", "src", "tests", "a.rs"],
            false,
        ),
        (
            "PF13",
            checkout,
            &["crates", "db-worker", "src", "rebase", "tests", "a.rs"],
            false,
        ),
        (
            "PF14",
            checkout,
            &["crates", "db-worker", "src", "tests.rs"],
            false,
        ),
        (
            "PF15",
            checkout,
            &["crates", "connectors", "tests", "a.rs"],
            false,
        ),
        ("PF16", checkout, &NEAR_LOOKALIKE, false),
        ("PF17", checkout, &["crates", "vault-crypto"], false),
    ];
    let roots = test_roots();
    for (id, checkout, parts, exempt) in rows {
        let rel = relative_in(checkout, parts);
        assert_eq!(rel, components(parts), "{id}");
        assert_eq!(is_exempt(&rel, &roots), exempt, "{id}");
    }
    assert!(!is_receiver_file(&components(&NEAR_LOOKALIKE)), "PF16");
}

#[test]
fn a_root_that_is_not_normalized_still_gives_repository_relative_paths() {
    let checkout = join(Path::new("/"), &["home", "dev", "dohflow"]);
    let root = join(&checkout, &["crates", "vault-crypto", "..", ".."]);
    let parts = ["crates", "db-worker", "src", "sync_genesis_gap.rs"];
    let rel = relative_components(&root, &join(&root, &parts)).expect("below the root");
    assert_eq!(rel, components(&parts), "PF01");
    assert!(!is_exempt(&rel, &test_roots()), "PF01");
    assert_eq!(
        relative_components(&root, &join(Path::new("/"), &["elsewhere", "a.rs"])),
        None
    );
}

#[test]
fn the_producer_window_opener_is_flagged_outside_vault_crypto_and_test_roots() {
    let text = "let opener = ReceiverOpener::for_producer(&key, &state);\n";
    let rows: [(&str, &[&str], bool); 4] = [
        ("GF12", &["crates", "db-worker", "src", "a.rs"], true),
        ("GF13", &["crates", "vault-crypto", "src", "a.rs"], false),
        (
            "GF14",
            &["crates", "vault-crypto", "tests", "sync_envelope.rs"],
            false,
        ),
        ("GF15", &["crates", "db-worker", "tests", "a.rs"], false),
    ];
    let roots = test_roots();
    for (id, parts, offends) in rows {
        assert_eq!(
            misuses_producer_window(&components(parts), &roots, text),
            offends,
            "{id}"
        );
    }
}

#[test]
fn an_envelope_opener_is_allowed_only_in_the_receiver_file_or_as_a_marked_test_double() {
    let unmarked = "impl EnvelopeOpener for Other {}\n";
    let marked = "// TEST DOUBLE\nimpl EnvelopeOpener for Other {}\n";
    let receiver = &["crates", "vault-crypto", "src", "sync_envelope.rs"][..];
    let liveness = &["crates", "sync-core", "tests", "liveness.rs"][..];
    let production = &["crates", "db-worker", "src", "a.rs"][..];
    let rows: [(&str, &[&str], &str, bool); 5] = [
        ("GF16", receiver, unmarked, true),
        ("GF17", liveness, marked, true),
        ("GF18", liveness, unmarked, false),
        ("GF19", production, marked, false),
        ("GF20", &NEAR_LOOKALIKE, unmarked, false),
    ];
    let roots = test_roots();
    for (id, parts, text, allowed) in rows {
        assert_eq!(
            envelope_opener_impls(&components(parts), &roots, text),
            [allowed],
            "{id}"
        );
    }
}

#[test]
fn the_snapshot_opener_rules_flag_guarded_files_only() {
    let ctor = "let plaintext = SnapshotOpener::new(proof.epoch_key, proof.chain)\n";
    let signature = "fn open(&self, container: &ParsedContainer<'_>) -> Option<Vec<u8>>;\n";
    let object = "const KIND: u8 = OBJECT_SNAPSHOT;\n";
    let hand_rolled = [signature, object].concat();
    let both = [ctor, signature, object].concat();
    let (hand_rolled, both) = (hand_rolled.as_str(), both.as_str());
    let gap = &GAP[..];
    let other = &["crates", "db-worker", "src", "a.rs"][..];
    let flow = &["crates", "vault-crypto", "src", "sync_snapshot_flow.rs"][..];
    let own_test = &["crates", "vault-crypto", "tests", "sync_snapshot.rs"][..];
    let worker_test = &["crates", "db-worker", "tests", "sync_genesis_gap.rs"][..];
    let in_src_tests = &["crates", "db-worker", "src", "tests", "a.rs"][..];
    let producer = &["crates", "sync-core", "src", "producer.rs"][..];
    let core_test = &["crates", "sync-core", "tests", "a.rs"][..];
    // (id, path, text, constructor rule, hand-rolled rule)
    let rows: [(&str, &[&str], &str, bool, bool); 11] = [
        ("GF01", gap, ctor, true, false),
        ("GF02", flow, ctor, false, false),
        ("GF03", own_test, ctor, false, false),
        ("GF04", worker_test, ctor, false, false),
        ("GF05", in_src_tests, ctor, true, false),
        ("GF06", other, hand_rolled, false, true),
        ("GF07", producer, signature, false, false),
        ("GF08", other, object, false, false),
        ("GF09", &SNAP, hand_rolled, false, false),
        ("GF10", core_test, hand_rolled, false, false),
        ("GF11", other, both, true, true),
    ];
    let roots = test_roots();
    for (id, parts, text, constructs, hand_rolls) in rows {
        let rel = components(parts);
        assert_eq!(
            constructs_snapshot_opener(&rel, &roots, text),
            constructs,
            "{id}"
        );
        assert_eq!(
            hand_rolls_snapshot_opener(&rel, &roots, text),
            hand_rolls,
            "{id}"
        );
    }
}

const GAP: [&str; 4] = ["crates", "db-worker", "src", "sync_genesis_gap.rs"];
const LOOKALIKE_GAP: [&str; 7] = [
    "crates",
    "db-worker",
    "src",
    "crates",
    "db-worker",
    "src",
    "sync_genesis_gap.rs",
];
const SNAP: [&str; 4] = ["crates", "vault-crypto", "src", "sync_snapshot.rs"];
const FLOW: [&str; 4] = ["crates", "vault-crypto", "src", "sync_snapshot_flow.rs"];
const LIB: [&str; 4] = ["crates", "vault-crypto", "src", "lib.rs"];
const DESKTOP: [&str; 5] = ["apps", "desktop", "src-tauri", "src", "lib.rs"];
const KERNEL: [&str; 4] = ["crates", "finance-kernel", "src", "lib.rs"];
const ENABLE: [&str; 4] = ["crates", "db-worker", "src", "sync_enable.rs"];

/// The verified open, as it is laid out in its own file.
const OPEN_FN: &str = r"pub fn open_verified_snapshot(
    key: &EpochKey,
    chain: &VerifiedState,
    container: &ParsedContainer<'_>,
) -> Result<(Verified, EngineVersion), VerifiedOpenError> {
    let plaintext = SnapshotOpener::new(key, chain)
        .open(container)
        .map_err(VerifiedOpenError::Open)?;
    let engine = EngineVersion::new(&container.header.engine_version)
        .map_err(|_| VerifiedOpenError::Open(SnapshotOpenFailure::NotASnapshot))?;
    Ok((verify_plaintext(&plaintext)?, engine))
}";

/// Its one caller, as it is laid out in the gap file.
const FORWARD: &str = r"pub fn fetch_genesis<S: SnapshotService>(
    service: &S,
    vault_id: &[u8; 16],
    snapshot_id: &[u8; 16],
    container_sha256: &[u8; 32],
    proof: &GenesisProof<'_>,
    dest: &Path,
) -> Result<(Verified, EngineVersion), GapError> {
    {
        let mut reader = service.get_snapshot(vault_id, snapshot_id)?;
        let mut file = File::create(dest)?;
        copy_snapshot_container(
            &mut reader,
            &mut file,
            MAX_GENESIS_CONTAINER_BYTES,
            Some(container_sha256),
        )?;
        file.sync_all()?;
    }
    let mut bytes = Vec::new();
    File::open(dest)?.read_to_end(&mut bytes)?;
    let parsed =
        parse_container(&bytes).map_err(|_| GapError::Open(SnapshotOpenFailure::NotASnapshot))?;
    vault_crypto::sync_snapshot::open_verified_snapshot(proof.epoch_key, proof.chain, &parsed)
        .map_err(GapError::from)
}";

const JOIN_PATH: [&str; 4] = ["crates", "db-worker", "src", "sync_join.rs"];
const LOOKALIKE_JOIN: [&str; 7] = [
    "crates",
    "db-worker",
    "src",
    "crates",
    "db-worker",
    "src",
    "sync_join.rs",
];

/// The other caller, as it is laid out in the join file.
const JOIN_FN: &str = r"pub fn fetch_root<S: SnapshotService + ?Sized>(
    service: &S,
    vault_id: &[u8; 16],
    key: &EpochKey,
    chain: &VerifiedState,
    own_engine_version: &EngineVersion,
    dest: &Path,
    max_bytes: u64,
) -> Result<FetchedRoot, RootError> {
    let latest = service
        .latest_snapshot(vault_id)?
        .ok_or(RootError::NoSnapshot)?;
    if latest.key_epoch != key.key_epoch() {
        return Err(RootError::WrongEpoch);
    }
    if key.vault_id() != vault_id
        || chain.vault_id() != vault_id
        || chain.epoch_key_commitment(key.key_epoch()) != Some(key.commitment())
    {
        return Err(RootError::KeyChainMismatch);
    }

    let mut reader = service.get_snapshot(vault_id, &latest.snapshot_id)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|_| RootError::ScratchIo)?;
    let mut scratch = Scratch(Some(dest));
    let bytes = read_bounded(file, &mut reader, max_bytes);
    scratch.remove()?;
    let bytes = bytes?;
    let parsed =
        parse_container(&bytes).map_err(|_| RootError::Open(SnapshotOpenFailure::NotASnapshot))?;
    let (snapshot, engine_version) =
        vault_crypto::sync_snapshot::open_verified_snapshot(key, chain, &parsed)?;
    let header = &parsed.header;
    if header.object_id != latest.snapshot_id {
        return Err(RootError::SnapshotIdMismatch);
    }
    if header.base_seq != latest.base_seq {
        return Err(RootError::PositionMismatch);
    }
    if &engine_version != own_engine_version {
        return Err(RootError::UpdateRequired);
    }
    Ok(FetchedRoot {
        vault_id: header.vault_id,
        snapshot_id: header.object_id,
        root: header.base_seq,
        snapshot,
        engine_version,
    })
}";

/// A `fetch_genesis` that constructs the opener itself.
const OPENS_BY_ITSELF: &str = r"pub fn fetch_genesis<S: SnapshotService>() {
    let plaintext = SnapshotOpener::new(proof.epoch_key, proof.chain).open(&parsed);
}";

const CALL: &str =
    "vault_crypto::sync_snapshot::open_verified_snapshot(proof.epoch_key, proof.chain, &parsed)";
const ALIAS: &str = "use vault_crypto::sync_snapshot::open_verified_snapshot as ov;\n";
const MENTION: &str = "\nfn x() { vault_crypto::sync_snapshot::open_verified_snapshot; }\n";

fn source(parts: &[&str], text: &str) -> SourceFile {
    SourceFile {
        rel: components(parts),
        text: text.to_owned(),
    }
}

/// A small tree with the guarded shape: the function, its two callers and nothing else.
fn pinned_tree() -> Vec<SourceFile> {
    let construct = "fn a() { SnapshotOpener::new(k, c); }\n";
    let twice = [construct, construct].concat();
    let snapshot = [twice.as_str(), OPEN_FN, "\n"].concat();
    let gap = ["use uuid::Uuid;\n\n/// Fetch the genesis.\n", FORWARD, "\n"].concat();
    vec![
        source(&SNAP, &snapshot),
        source(&FLOW, &twice),
        source(&LIB, "pub mod sync_snapshot;\n"),
        source(&GAP, &gap),
        source(&JOIN_PATH, &[JOIN_FN, "\n"].concat()),
        source(&DESKTOP, "pub fn run() {}\n"),
        source(&KERNEL, "\n"),
    ]
}

/// `files` with `more` at the end of the file at `parts`, which is created if it is not there.
fn appended(mut files: Vec<SourceFile>, parts: &[&str], more: &str) -> Vec<SourceFile> {
    let rel = components(parts);
    match files.iter_mut().find(|file| file.rel == rel) {
        Some(file) => file.text.push_str(more),
        None => files.push(source(parts, more)),
    }
    files
}

/// `files` with `from` replaced in the file at `parts`. A row that changes nothing is an error.
fn replaced(mut files: Vec<SourceFile>, parts: &[&str], from: &str, to: &str) -> Vec<SourceFile> {
    let rel = components(parts);
    let file = files
        .iter_mut()
        .find(|file| file.rel == rel)
        .expect("the file");
    assert!(file.text.contains(from), "nothing to replace: {from}");
    assert_ne!(from, to);
    file.text = file.text.replace(from, to);
    files
}

/// The snapshot controls that fail on this tree, in a fixed order.
fn failing(files: &[SourceFile]) -> Vec<&'static str> {
    let roots = test_roots();
    let gap = files
        .iter()
        .find(|file| file.rel == GAP)
        .expect("the gap file");
    let opener_lines = [(SNAP.join("/"), 3), (FLOW.join("/"), 2)];
    [
        (
            "RU3",
            !files
                .iter()
                .any(|file| constructs_snapshot_opener(&file.rel, &roots, &file.text)),
        ),
        (
            "RU7",
            verified_open_has_two_pinned_callers(files, &roots).is_ok(),
        ),
        (
            "WC10",
            vault_crypto_opener_lines(files) == BTreeMap::from(opener_lines),
        ),
        ("WC11", verified_open_is_named_once_in_vault_crypto(files)),
        ("WC12", verified_open_is_pinned(files)),
        ("WC13", gap_file_forwards_to_the_verified_open(&gap.text)),
    ]
    .into_iter()
    .filter(|&(_, holds)| !holds)
    .map(|(name, _)| name)
    .collect()
}

#[test]
fn a_change_of_layout_or_a_call_in_a_test_root_passes_every_snapshot_control() {
    let one_line_parameters = replaced(
        pinned_tree(),
        &SNAP,
        "(\n    key: &EpochKey,\n    chain: &VerifiedState,\n    container: &ParsedContainer<'_>,\n)",
        "(key: &EpochKey, chain: &VerifiedState, container: &ParsedContainer<'_>)",
    );
    let one_line_copy = replaced(
        pinned_tree(),
        &GAP,
        "copy_snapshot_container(\n            &mut reader,\n            &mut file,\n            MAX_GENESIS_CONTAINER_BYTES,\n            Some(container_sha256),\n        )?;",
        "copy_snapshot_container(&mut reader, &mut file, MAX_GENESIS_CONTAINER_BYTES, Some(container_sha256))?;",
    );
    let test_call = appended(
        pinned_tree(),
        &["crates", "db-worker", "tests", "a.rs"],
        MENTION,
    );
    for (id, files) in [
        ("GF74", pinned_tree()),
        ("GF75", one_line_parameters),
        ("GF76", one_line_copy),
        ("GF77", test_call),
    ] {
        assert_eq!(failing(&files), Vec::<&str>::new(), "{id}");
    }
}

#[test]
fn a_changed_forward_fails_the_caller_controls() {
    let copy_block = &FORWARD[FORWARD.find("    {\n").expect("the copy block")
        ..FORWARD.find("    let mut bytes").expect("the read")];
    let changes = [
        (
            "GF78",
            "MAX_GENESIS_CONTAINER_BYTES,",
            "MAX_GENESIS_CONTAINER_BYTES + 1,",
        ),
        ("GF79", "Some(container_sha256),", "None,"),
        ("GF80", copy_block, ""),
        ("GF81", "        file.sync_all()?;\n", ""),
        ("GF82", "proof.chain, &parsed)", "proof.chain, &other)"),
        (
            "GF83",
            "        .map_err(GapError::from)\n",
            "        .map_err(GapError::from)?;\n    todo!()\n",
        ),
    ];
    for (id, from, to) in changes {
        let files = replaced(pinned_tree(), &GAP, from, to);
        assert_eq!(failing(&files), ["RU7", "WC13"], "{id}");
    }
}

#[test]
fn a_second_mention_or_a_moved_forward_fails_the_caller_controls() {
    let call_and_map = [CALL, "\n        .map_err(GapError::from)"].concat();
    let through_alias = "let _ = ov(proof.epoch_key, proof.chain, &parsed);\n    \
                         ov(proof.epoch_key, proof.chain, &parsed).map_err(GapError::from)";
    let import = ["use uuid::Uuid;\n", ALIAS].concat();
    let called_twice = replaced(pinned_tree(), &GAP, &call_and_map, through_alias);
    let restored = || replaced(pinned_tree(), &GAP, FORWARD, OPENS_BY_ITSELF);
    let moved = ["\n", FORWARD, "\n"].concat();
    let renamed = "\nuse vault_crypto::sync_snapshot::open_verified_snapshot as open_any;\n";
    let longer = "\nfn x() { vault_crypto::sync_snapshot::open_verified_snapshot_unchecked; }\n";
    let worker_src_tests = ["crates", "db-worker", "src", "tests", "a.rs"];
    let caller: &[&str] = &["RU7", "WC13"];
    let elsewhere: &[&str] = &["RU7"];
    let all: &[&str] = &["RU3", "RU7", "WC13"];
    let rows = [
        (
            "GF84",
            replaced(called_twice, &GAP, "use uuid::Uuid;\n", &import),
            caller,
        ),
        (
            "GF85",
            replaced(pinned_tree(), &GAP, "use uuid::Uuid;\n", &import),
            caller,
        ),
        (
            "GF86",
            appended(
                restored(),
                &GAP,
                "\nconst _: () = { let _ = vault_crypto::sync_snapshot::open_verified_snapshot; };\n",
            ),
            all,
        ),
        ("GF87", appended(pinned_tree(), &GAP, MENTION), caller),
        ("GF88", appended(pinned_tree(), &ENABLE, MENTION), elsewhere),
        ("GF89", appended(pinned_tree(), &DESKTOP, MENTION), elsewhere),
        ("GF90", appended(pinned_tree(), &KERNEL, renamed), elsewhere),
        (
            "GF91",
            appended(pinned_tree(), &worker_src_tests, MENTION),
            elsewhere,
        ),
        (
            "GF92",
            appended(pinned_tree(), &KERNEL, "\n// see open_verified_snapshot\n"),
            elsewhere,
        ),
        ("GF93", appended(pinned_tree(), &DESKTOP, longer), elsewhere),
        ("GF94", restored(), all),
        ("GF95", appended(restored(), &DESKTOP, &moved), all),
        ("GF96", appended(restored(), &LOOKALIKE_GAP, &moved), all),
    ];
    for (id, files, expected) in rows {
        assert_eq!(failing(&files), expected, "{id}");
    }
}

#[test]
fn a_changed_missing_moved_or_repeated_join_fails_the_caller_control() {
    let call = "vault_crypto::sync_snapshot::open_verified_snapshot(key, chain, &parsed)?";
    let changes = [
        ("GF105", ".create_new(true)", ".create(true)"),
        ("GF106", "&mut reader, max_bytes)", "&mut reader, u64::MAX)"),
        ("GF107", "    scratch.remove()?;\n", ""),
        ("GF108", "chain, &parsed)?;", "chain, &other)?;"),
        ("GF109", "header.base_seq != latest.base_seq", "false"),
        ("GF110", "&engine_version != own_engine_version", "false"),
    ];
    for (id, from, to) in changes {
        let files = replaced(pinned_tree(), &JOIN_PATH, from, to);
        assert_eq!(failing(&files), ["RU7"], "{id}");
    }

    let removed = || replaced(pinned_tree(), &JOIN_PATH, JOIN_FN, "");
    let moved = ["\n", JOIN_FN, "\n"].concat();
    let elsewhere: &[&str] = &["RU7"];
    let rows = [
        ("GF111", removed(), elsewhere),
        ("GF112", appended(removed(), &ENABLE, &moved), elsewhere),
        (
            "GF113",
            appended(removed(), &LOOKALIKE_JOIN, &moved),
            elsewhere,
        ),
        (
            "GF114",
            appended(removed(), &GAP, &moved),
            &["RU7", "WC13"][..],
        ),
        (
            "GF115",
            appended(pinned_tree(), &JOIN_PATH, MENTION),
            elsewhere,
        ),
        (
            "GF116",
            appended(pinned_tree(), &JOIN_PATH, "\npub fn fetch_root<S>() {\n}\n"),
            elsewhere,
        ),
        (
            "GF117",
            replaced(
                pinned_tree(),
                &JOIN_PATH,
                call,
                "SnapshotOpener::new(key, chain).open(&parsed)?",
            ),
            &["RU3", "RU7"][..],
        ),
    ];
    for (id, files, expected) in rows {
        assert_eq!(failing(&files), expected, "{id}");
    }
}

#[test]
fn a_second_way_to_open_or_a_changed_function_fails_the_vault_crypto_controls() {
    let construct = "\nfn y() { SnapshotOpener::new(k, c); }\n";
    let engine_check = "    let engine = EngineVersion::new(&container.header.engine_version)\n        \
                        .map_err(|_| VerifiedOpenError::Open(SnapshotOpenFailure::NotASnapshot))?;\n";
    let plaintext_too = replaced(
        replaced(
            pinned_tree(),
            &SNAP,
            "(Verified, EngineVersion), VerifiedOpenError>",
            "(Verified, EngineVersion, Vec<u8>), VerifiedOpenError>",
        ),
        &SNAP,
        "Ok((verify_plaintext(&plaintext)?, engine))",
        "Ok((verify_plaintext(&plaintext)?, engine, plaintext))",
    );
    let second_definition = [
        "\n#[cfg(feature = \"x\")]\n",
        &OPEN_FN.replace("open_verified_snapshot(", "open_verified_snapshot ("),
        "\n",
    ]
    .concat();
    let rows: [(&str, Vec<SourceFile>, &[&str]); 8] = [
        (
            "GF97",
            appended(pinned_tree(), &ENABLE, construct),
            &["RU3"],
        ),
        ("GF98", plaintext_too, &["WC12"]),
        (
            "GF99",
            replaced(pinned_tree(), &SNAP, engine_check, ""),
            &["WC12"],
        ),
        (
            "GF100",
            replaced(
                pinned_tree(),
                &SNAP,
                "    key: &EpochKey,",
                "    key: EpochKey,",
            ),
            &["WC12"],
        ),
        (
            "GF101",
            appended(
                pinned_tree(),
                &LIB,
                "\npub use sync_snapshot::open_verified_snapshot as open_any;\n",
            ),
            &["WC11"],
        ),
        (
            "GF102",
            appended(
                pinned_tree(),
                &FLOW,
                "\npub fn open_any() { crate::sync_snapshot::open_verified_snapshot(k, c, p); }\n",
            ),
            &["WC11"],
        ),
        (
            "GF103",
            appended(pinned_tree(), &FLOW, construct),
            &["WC10"],
        ),
        (
            "GF104",
            appended(pinned_tree(), &SNAP, &second_definition),
            &["WC10", "WC11"],
        ),
    ];
    for (id, files, expected) in rows {
        assert_eq!(failing(&files), expected, "{id}");
    }
}

#[test]
fn the_normal_form_ignores_layout_and_nothing_else() {
    assert_ne!(
        normal_form("let mut reader"),
        normal_form("letmutreader"),
        "NF01"
    );
    assert_eq!(
        normal_form("f( a ,\n    b,\n)"),
        normal_form("f(a, b)"),
        "NF02"
    );
    assert_ne!(normal_form("MAX + 1,"), normal_form("MAX,"), "NF03");
    let header = "pub fn open_verified_snapshot(";
    let twice = [OPEN_FN, "\n", OPEN_FN].concat();
    assert_eq!(block(&twice, header), None, "NF04");
    assert_eq!(
        block("pub fn open_verified_snapshot(\n    a\n", header),
        None,
        "NF05"
    );
    let commented = ["// pub fn open_verified_snapshot(\n", OPEN_FN].concat();
    assert_eq!(block(&commented, header).as_deref(), Some(OPEN_FN), "NF06");
}
