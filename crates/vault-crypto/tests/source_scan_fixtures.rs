//! Fixtures for the classifier and predicates of the source-scan guards (personal-cfo-1cltt).
//! Paths are built one component at a time, so the rows hold on every platform.
//!
//! The real scans read this file too. No line of it may start with `impl` and name the envelope
//! opener trait, so those fixture texts begin inside a string.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[path = "common/source_scan.rs"]
mod source_scan;

use source_scan::{
    envelope_opener_impls, is_exempt, is_receiver_file, misuses_producer_window,
    relative_components,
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
