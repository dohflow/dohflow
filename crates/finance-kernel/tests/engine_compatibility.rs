//! Frozen outgoing-engine corpora. Capture BEFORE changing the engine; consumers
//! always open new temporary copies through the production password path. There is one corpus
//! per engine generation the project has shipped (see [`GENERATIONS`]); each one is immutable
//! evidence and every generation's tests run against every build.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use finance_kernel::{
    Account, AccountFlags, AccountId, ActorType, AttachmentId, CashflowRole, CommandEnvelope,
    CommandMeta, CreateAccount, Currency, Kernel, LedgerAccountId, Money, RecordTransaction,
    TransactionId, VaultController, CURRENT_SCHEMA_VERSION, NO_RESET_WARNING_ACKNOWLEDGED,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, io::Write, path::Path};
use uuid::Uuid;

const PASSWORD: &[u8] = b"synthetic outgoing engine compatibility password";
const ATTACHMENT: &[u8] = b"%PDF-1.4\nsynthetic-engine-attachment\n%%EOF\n";

/// One shipped engine generation and the corpus frozen from it.
struct Generation {
    /// The linked engine the corpus was captured on (`PRAGMA cipher_version`, `sqlite_version()`).
    sqlcipher: &'static str,
    sqlite: &'static str,
    /// The frozen corpus, relative to this crate's `tests/fixtures`.
    fixture: &'static str,
    /// The schema version the corpus was frozen at (see [`at_current_schema`]).
    schema_version: i64,
    /// The synthetic password and attachment bytes the corpus was built with.
    password: &'static [u8],
    attachment: &'static [u8],
}

/// Oldest first. A generation is appended when the engine moves; none is ever edited or removed.
const GENERATIONS: [Generation; 2] = [
    Generation {
        sqlcipher: "4.5.7 community",
        sqlite: "3.45.3",
        fixture: "sqlcipher-4.5.7.json",
        schema_version: 53,
        password: PASSWORD,
        attachment: ATTACHMENT,
    },
    // Mechanically packaged from the synthetic v0.4.1 schema-68 test-overlay capture taken
    // before the move to SQLCipher 4.20.0 / SQLite 3.54.1 (see db-worker's fixtures README).
    Generation {
        sqlcipher: "4.14.0 community",
        sqlite: "3.51.3",
        fixture: "sqlcipher-4.14.0.json",
        schema_version: 68,
        password: b"synthetic v042 baseline password",
        attachment: b"%PDF-1.4\nsynthetic-v042-attachment\n%%EOF\n",
    },
];

#[derive(Serialize, Deserialize)]
struct Artifact {
    sha256: String,
    base64: String,
}

impl Artifact {
    fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            sha256: Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            base64: STANDARD.encode(bytes),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let bytes = STANDARD.decode(&self.base64).unwrap();
        assert_eq!(
            Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            self.sha256
        );
        bytes
    }
}

#[derive(Serialize, Deserialize)]
struct Corpus {
    provenance: Value,
    files: BTreeMap<String, Artifact>,
    settled: Value,
    committed_wal: Value,
    attachment_id: AttachmentId,
}

fn meta(index: u8) -> CommandMeta {
    CommandMeta {
        command_id: Uuid::from_bytes([index; 16]),
        correlation_id: Uuid::from_bytes([index; 16]),
        causation_id: None,
        actor_type: ActorType::User,
        actor_id: "synthetic-engine-fixture".into(),
        // Deterministic (a frozen fixture) and valid: a UUIDv4-shaped key from fixed bytes.
        idempotency_key: uuid::Builder::from_random_bytes([index; 16])
            .into_uuid()
            .to_string(),
        issued_at: finance_kernel::IssuedAt::now(),
    }
}

fn canonical(kernel: &Kernel) -> Value {
    json!({
        // Views intentionally have no serde contract. Freeze their complete
        // test-only Debug representation without changing production types.
        "accounts": format!("{:?}", kernel.account_views().unwrap()),
        "transactions": format!("{:?}", kernel.transactions(100).unwrap()),
        "operation_count": kernel.operation_count().unwrap(),
        "audit_count": kernel.audit_event_count(NO_RESET_WARNING_ACKNOWLEDGED).unwrap(),
        "metadata": format!("{:?}", kernel.vault_metadata().unwrap()),
        "projection_checksum": kernel.transaction_display_checksum().unwrap(),
    })
}

// Opening a corpus on a newer build runs the supported forward migrations, so the expected state
// is the frozen one with only `schema_version` advanced to the current version.
const _: () = assert!(CURRENT_SCHEMA_VERSION >= GENERATIONS[0].schema_version);
const _: () = assert!(CURRENT_SCHEMA_VERSION >= GENERATIONS[1].schema_version);

/// The frozen canonical state carried forward to the current schema: every
/// field must still match byte-for-byte, and `schema_version` must equal
/// [`CURRENT_SCHEMA_VERSION`] (proving the forward migrations ran on the
/// outgoing engine's vault rather than being skipped).
fn at_current_schema(generation: &Generation, frozen: &Value) -> Value {
    let corpus_schema_version = generation.schema_version;
    let mut expected = frozen.clone();
    let metadata = frozen["metadata"].as_str().unwrap();
    let captured = format!("schema_version: {corpus_schema_version},");
    assert_eq!(metadata.matches(&captured).count(), 1, "{metadata}");
    expected["metadata"] = Value::String(metadata.replace(
        &captured,
        &format!("schema_version: {CURRENT_SCHEMA_VERSION},"),
    ));
    expected
}

fn corpus(generation: &Generation) -> Corpus {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(generation.fixture);
    serde_json::from_slice(&fs::read(path).expect("frozen outgoing corpus must exist")).unwrap()
}

fn install(corpus: &Corpus, root: &Path, with_wal: bool) {
    for (name, artifact) in &corpus.files {
        if name == "backup-v2.pcfobk" || (name == "vault.db-wal" && !with_wal) {
            continue;
        }
        assert!(
            name == "vault.db"
                || name == "vault.db.envelope"
                || name == "vault.db-wal"
                || (name.starts_with("blobs/") && !name.contains(".."))
        );
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, artifact.bytes()).unwrap();
    }
}

/// Build the synthetic vault on the linked engine, which must be `generation`'s, and write the
/// corpus to a NEW file at `output` (never replacing one).
fn capture_corpus(generation: &Generation, output: std::ffi::OsString, provenance: Value) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vault.db");
    let kernel = Kernel::create_vault(&path, generation.password).unwrap();
    assert_eq!(kernel.cipher_version().unwrap(), generation.sqlcipher);
    assert_eq!(finance_kernel::sqlite_version(), generation.sqlite);
    assert_eq!(CURRENT_SCHEMA_VERSION, generation.schema_version);
    let id = AccountId::from_uuid(Uuid::from_bytes([1; 16]));
    kernel
        .dispatch(CommandEnvelope::new(
            meta(2),
            CreateAccount::with_opening_balance(
                Account::new(
                    id,
                    LedgerAccountId::from_uuid(Uuid::from_bytes([3; 16])),
                    "Synthetic Checking",
                    CashflowRole::LiquidCash,
                    Currency::Usd,
                    AccountFlags::default(),
                ),
                Money::new(250_000, Currency::Usd),
            ),
        ))
        .unwrap();
    let txn = TransactionId::from_uuid(Uuid::from_bytes([4; 16]));
    kernel
        .dispatch(CommandEnvelope::new(
            meta(5),
            RecordTransaction::new(
                txn,
                id,
                Money::new(-4_500, Currency::Usd),
                "2026-06-05T00:00:00Z".parse().unwrap(),
            ),
        ))
        .unwrap();
    let attachment = kernel
        .attach_document(
            txn,
            generation.attachment,
            Some("application/pdf"),
            Some("synthetic.pdf"),
        )
        .unwrap();
    kernel.acknowledge_no_reset_warning(&meta(6)).unwrap();
    kernel.rebuild_transaction_display().unwrap();
    kernel
        .export_unattended(
            &dir.path().join("backup-v2.pcfobk"),
            "synthetic-outgoing",
            "2026-09-28T00:00:00Z".into(),
            Uuid::from_bytes([7; 16]),
        )
        .unwrap();
    let settled = canonical(&kernel);
    let mut files = BTreeMap::new();
    for name in ["vault.db", "vault.db.envelope", "backup-v2.pcfobk"] {
        files.insert(
            name.into(),
            Artifact::from_bytes(&fs::read(dir.path().join(name)).unwrap()),
        );
    }
    for entry in fs::read_dir(dir.path().join("blobs")).unwrap() {
        let entry = entry.unwrap();
        files.insert(
            format!("blobs/{}", entry.file_name().to_str().unwrap()),
            Artifact::from_bytes(&fs::read(entry.path()).unwrap()),
        );
    }
    // Commit new canonical state AFTER the checkpoint. Capture while the
    // writer is alive, before Drop can checkpoint: a crash-style DB+WAL image.
    kernel
        .dispatch(CommandEnvelope::new(
            meta(8),
            RecordTransaction::new(
                TransactionId::from_uuid(Uuid::from_bytes([9; 16])),
                id,
                Money::new(-1_250, Currency::Usd),
                "2026-06-06T00:00:00Z".parse().unwrap(),
            ),
        ))
        .unwrap();
    kernel.rebuild_transaction_display().unwrap();
    let committed_wal = canonical(&kernel);
    assert_ne!(settled, committed_wal);
    assert_eq!(
        fs::read(&path).unwrap(),
        files["vault.db"].bytes(),
        "new commit must live only in WAL"
    );
    let wal = fs::read(dir.path().join("vault.db-wal")).unwrap();
    assert!(wal.len() > 32);
    files.insert("vault.db-wal".into(), Artifact::from_bytes(&wal));
    let corpus = Corpus {
        provenance,
        files,
        settled,
        committed_wal,
        attachment_id: attachment.id,
    };
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .unwrap();
    file.write_all(&serde_json::to_vec_pretty(&corpus).unwrap())
        .unwrap();
    file.sync_all().unwrap();
}

#[test]
#[ignore = "manual outgoing-engine capture; requires G3M5_CAPTURE_PATH, never replaces a corpus"]
fn capture_outgoing_engine_corpus() {
    let output = std::env::var_os("G3M5_CAPTURE_PATH").expect("explicit output path required");
    capture_corpus(
        &GENERATIONS[0],
        output,
        json!({
            "sqlcipher": "4.5.7 community", "sqlite": "3.45.3",
            "rusqlite": "0.32.1", "libsqlite3_sys": "0.30.1",
            "sqlite_source_id": "2024-04-15 13:34:05 8653b758870e6ef0c98d46b3ace27849054af85da891eb121e9aaa537f1ealt1",
            "amalgamation_sha256": "943812115199728aee17b9c0a740b692be9337b5e59693333158bf4755df18fe",
            "decision_commit": "e1bd6790ac8a3444d0a5beeecfec991f022101b6",
            "features": "bundled-sqlcipher-vendored-openssl,uuid",
            "wal_capture": "committed after backup checkpoint; before writer close; no SHM retained"
        }),
    );
}

/// Manual 4.14.0 / 3.51.3 corpus helper inherited from #371 (personal-cfo-5vto5). It did not
/// generate the checked-in corpus. Run only on a commit BEFORE the engine moved.
#[test]
#[ignore = "manual outgoing-engine capture; requires G3M5_CAPTURE_PATH, never replaces a corpus"]
fn capture_outgoing_engine_corpus_4_14_0() {
    let output = std::env::var_os("G3M5_CAPTURE_PATH").expect("explicit output path required");
    capture_corpus(
        &GENERATIONS[1],
        output,
        json!({
            "sqlcipher": "4.14.0 community", "sqlite": "3.51.3",
            "rusqlite": "0.40.2", "libsqlite3_sys": "0.38.2",
            "sqlite_source_id": "2026-03-13 10:38:09 737ae4a34738ffa0c3ff7f9bb18df914dd1cad163f28fd6b6e114a344fe6alt1",
            "amalgamation_sha256": "ea0bf0b08f688ca5d9312b2e33e7f81b3f4ae54b5016fb062ae1f2632a30a1b9",
            "capture_base_commit": std::env::var("G3M5_CAPTURE_BASE_COMMIT")
                .expect("G3M5_CAPTURE_BASE_COMMIT: the commit the capture runs on"),
            "schema_version": CURRENT_SCHEMA_VERSION,
            "features": "bundled-sqlcipher-vendored-openssl,uuid",
            "wal_capture": "committed after backup checkpoint; before writer close; no SHM retained"
        }),
    );
}

#[test]
fn outgoing_settled_vault_and_attachment_open_repeatedly() {
    for generation in &GENERATIONS {
        let corpus = corpus(generation);
        assert_eq!(corpus.provenance["sqlite"], generation.sqlite);
        let dir = tempfile::tempdir().unwrap();
        install(&corpus, dir.path(), false);
        for _ in 0..2 {
            let mut controller = VaultController::open(dir.path().join("vault.db"));
            controller.unlock(generation.password).unwrap();
            assert_eq!(
                canonical(controller.kernel().unwrap()),
                at_current_schema(generation, &corpus.settled),
                "{}",
                generation.sqlcipher
            );
            assert_eq!(
                controller
                    .kernel()
                    .unwrap()
                    .read_attachment_bytes(corpus.attachment_id)
                    .unwrap(),
                generation.attachment
            );
            assert!(controller.health_check().unwrap().is_healthy());
            controller.lock().unwrap();
        }
    }
}

#[test]
fn outgoing_committed_wal_recovers_without_a_shared_memory_index() {
    for generation in &GENERATIONS {
        let corpus = corpus(generation);
        let dir = tempfile::tempdir().unwrap();
        install(&corpus, dir.path(), true);
        assert!(!dir.path().join("vault.db-shm").exists());
        let path = dir.path().join("vault.db");
        let kernel = Kernel::unlock_vault(&path, generation.password).unwrap();
        assert_eq!(
            canonical(&kernel),
            at_current_schema(generation, &corpus.committed_wal),
            "{}",
            generation.sqlcipher
        );
        assert_eq!(
            kernel.read_attachment_bytes(corpus.attachment_id).unwrap(),
            generation.attachment
        );
        // The normal backup checkpoint must retain every recovered commit.
        let package = dir.path().join("checkpoint.pcfobk");
        kernel
            .export_unattended(
                &package,
                "synthetic-incoming",
                "2026-09-28T00:00:00Z".into(),
                Uuid::from_bytes([10; 16]),
            )
            .unwrap();
        drop(kernel);
        let reopened = Kernel::unlock_vault(&path, generation.password).unwrap();
        assert_eq!(
            canonical(&reopened),
            at_current_schema(generation, &corpus.committed_wal)
        );
        let target = tempfile::tempdir().unwrap();
        let restored = Kernel::restore_backup(
            &package,
            generation.password,
            &target.path().join("vault.db"),
        )
        .unwrap();
        assert_eq!(
            canonical(&restored),
            at_current_schema(generation, &corpus.committed_wal)
        );
    }
}

#[test]
fn outgoing_v2_package_restores_with_original_key_and_state() {
    for generation in &GENERATIONS {
        let corpus = corpus(generation);
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("outgoing.pcfobk");
        fs::write(&package, corpus.files["backup-v2.pcfobk"].bytes()).unwrap();
        let destination = dir.path().join("restored").join("vault.db");
        assert!(matches!(
            Kernel::restore_backup(&package, b"wrong", &destination),
            Err(finance_kernel::KernelError::VaultUnlockFailed)
        ));
        assert!(!destination.exists());
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        let restored = Kernel::restore_backup(&package, generation.password, &destination).unwrap();
        assert_eq!(
            canonical(&restored),
            at_current_schema(generation, &corpus.settled),
            "{}",
            generation.sqlcipher
        );
        assert_eq!(
            restored
                .read_attachment_bytes(corpus.attachment_id)
                .unwrap(),
            generation.attachment
        );
        assert_eq!(
            fs::read(destination.with_extension("db.envelope")).unwrap(),
            corpus.files["vault.db.envelope"].bytes()
        );
    }
}

/// Child half of [`incoming_engine_recovers_committed_wal_after_an_abrupt_exit`]:
/// builds a vault on the linked engine, checkpoints it, commits one more
/// transaction that lives only in the WAL, records the expected canonical state,
/// and aborts without closing anything (no Drop, no checkpoint).
fn abrupt_child(path: &Path) -> ! {
    let kernel = Kernel::create_vault(path, PASSWORD).unwrap();
    let id = AccountId::from_uuid(Uuid::from_bytes([11; 16]));
    kernel
        .dispatch(CommandEnvelope::new(
            meta(12),
            CreateAccount::with_opening_balance(
                Account::new(
                    id,
                    LedgerAccountId::from_uuid(Uuid::from_bytes([13; 16])),
                    "Synthetic Abrupt",
                    CashflowRole::LiquidCash,
                    Currency::Usd,
                    AccountFlags::default(),
                ),
                Money::new(100_000, Currency::Usd),
            ),
        ))
        .unwrap();
    // The backup export checkpoints the WAL (TRUNCATE) — a known-settled base.
    kernel
        .export_unattended(
            &path.with_file_name("checkpoint.pcfobk"),
            "synthetic-abrupt",
            "2026-10-04T00:00:00Z".into(),
            Uuid::from_bytes([14; 16]),
        )
        .unwrap();
    kernel
        .dispatch(CommandEnvelope::new(
            meta(15),
            RecordTransaction::new(
                TransactionId::from_uuid(Uuid::from_bytes([16; 16])),
                id,
                Money::new(-2_500, Currency::Usd),
                "2026-10-03T00:00:00Z".parse().unwrap(),
            ),
        ))
        .unwrap();
    kernel.rebuild_transaction_display().unwrap();
    let expected = serde_json::to_vec(&canonical(&kernel)).unwrap();
    let mut file = fs::File::create(path.with_file_name("expected.json")).unwrap();
    file.write_all(&expected).unwrap();
    file.sync_all().unwrap();
    std::process::abort();
}

/// Crash/reopen on the incoming engine: a process that dies abruptly with
/// committed-but-uncheckpointed WAL frames loses no commit, and the vault
/// reopens healthy with exactly the state the dead process last committed.
#[test]
fn incoming_engine_recovers_committed_wal_after_an_abrupt_exit() {
    const CHILD: &str = "G3M5_ABRUPT_CHILD_VAULT";
    if let Some(path) = std::env::var_os(CHILD) {
        abrupt_child(Path::new(&path));
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vault.db");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "incoming_engine_recovers_committed_wal_after_an_abrupt_exit",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, &path)
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "the child must die abruptly, not exit cleanly"
    );
    let expected: Value =
        serde_json::from_slice(&fs::read(dir.path().join("expected.json")).unwrap()).unwrap();
    let wal = fs::read(dir.path().join("vault.db-wal")).unwrap();
    assert!(wal.len() > 32, "the last commit must still be WAL-only");
    for _ in 0..2 {
        let mut controller = VaultController::open(&path);
        controller.unlock(PASSWORD).unwrap();
        assert_eq!(canonical(controller.kernel().unwrap()), expected);
        assert!(controller.health_check().unwrap().is_healthy());
        controller.lock().unwrap();
    }
}
