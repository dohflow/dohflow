//! DISPOSABLE capture-only overlay on v0.4.1 (schema 68). Never merged into the product.
//! Synthetic data only. Every output is create-only. Run through `capture.md commands`.
use finance_kernel::{
    Account, AccountFlags, AccountId, ActorType, AttachmentId, CashflowRole, CommandEnvelope,
    CommandMeta, CreateAccount, Currency, Kernel, KernelError, LedgerAccountId, Money,
    RecordTransaction, TransactionId, VaultController, CURRENT_SCHEMA_VERSION,
    NO_RESET_WARNING_ACKNOWLEDGED,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const SOURCE: &str = "3d4632191590b8c6f55520f56b815df23550053c";
const SCHEMA: i64 = 68;
const PASSWORD: &[u8] = b"synthetic v042 baseline password";
const ATTACHMENT: &[u8] = b"%PDF-1.4\nsynthetic-v042-attachment\n%%EOF\n";

fn required(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("{name} is required"))
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_new(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

fn meta(index: u8) -> CommandMeta {
    CommandMeta {
        command_id: Uuid::from_bytes([index; 16]),
        correlation_id: Uuid::from_bytes([index; 16]),
        causation_id: None,
        actor_type: ActorType::User,
        actor_id: "synthetic-v042-baseline".into(),
        idempotency_key: uuid::Builder::from_random_bytes([index; 16])
            .into_uuid()
            .to_string(),
        issued_at: finance_kernel::IssuedAt::now(),
    }
}

/// Views have no serde contract, so freeze their Debug form without touching production.
fn canonical(kernel: &Kernel) -> Value {
    json!({
        "accounts": format!("{:?}", kernel.account_views().unwrap()),
        "transactions": format!("{:?}", kernel.transactions(100).unwrap()),
        "operation_count": kernel.operation_count().unwrap(),
        "audit_count": kernel.audit_event_count(NO_RESET_WARNING_ACKNOWLEDGED).unwrap(),
        "metadata": format!("{:?}", kernel.vault_metadata().unwrap()),
        "projection_checksum": kernel.transaction_display_checksum().unwrap(),
    })
}

#[test]
#[ignore = "capture only; run through capture.md commands"]
fn capture_corpus() {
    let out = PathBuf::from(required("V042_CORPUS_DIR"));
    assert_eq!(CURRENT_SCHEMA_VERSION, SCHEMA, "source is not schema 68");
    fs::create_dir(&out).expect("corpus directory must not exist yet");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vault.db");
    let wal_path = dir.path().join("vault.db-wal");
    let kernel = Kernel::create_vault(&path, PASSWORD).unwrap();
    assert_eq!(kernel.cipher_version().unwrap(), "4.14.0 community");
    assert_eq!(finance_kernel::sqlite_version(), "3.51.3");

    let account = AccountId::from_uuid(Uuid::from_bytes([1; 16]));
    kernel
        .dispatch(CommandEnvelope::new(
            meta(2),
            CreateAccount::with_opening_balance(
                Account::new(
                    account,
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
    let first = TransactionId::from_uuid(Uuid::from_bytes([4; 16]));
    kernel
        .dispatch(CommandEnvelope::new(
            meta(5),
            RecordTransaction::new(
                first,
                account,
                Money::new(-4_500, Currency::Usd),
                "2026-06-05T00:00:00Z".parse().unwrap(),
            ),
        ))
        .unwrap();
    let attachment = kernel
        .attach_document(
            first,
            ATTACHMENT,
            Some("application/pdf"),
            Some("synthetic.pdf"),
        )
        .unwrap();
    kernel.acknowledge_no_reset_warning(&meta(6)).unwrap();
    kernel.rebuild_transaction_display().unwrap();
    // The export checkpoints the WAL with TRUNCATE, giving a settled main file.
    let backup = dir.path().join("backup-v2.pcfobk");
    kernel
        .export_unattended_new(
            &backup,
            "synthetic-v0.4.1",
            "2026-12-26T00:00:00Z".into(),
            Uuid::from_bytes([7; 16]),
        )
        .unwrap();
    let settled = canonical(&kernel);
    assert_eq!(
        fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0),
        0,
        "settled database still has WAL content"
    );

    let mut members: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for name in ["vault.db", "vault.db.envelope", "backup-v2.pcfobk"] {
        members.insert(name.into(), fs::read(dir.path().join(name)).unwrap());
    }
    let mut blobs = 0;
    for entry in fs::read_dir(dir.path().join("blobs")).unwrap() {
        let entry = entry.unwrap();
        assert!(entry.file_type().unwrap().is_file());
        let name = format!("blobs/{}", entry.file_name().to_str().unwrap());
        members.insert(name, fs::read(entry.path()).unwrap());
        blobs += 1;
    }
    assert_eq!(blobs, 1, "expected exactly one attachment blob");

    // Commit after the checkpoint and copy the WAL while the writer is still alive.
    kernel
        .dispatch(CommandEnvelope::new(
            meta(8),
            RecordTransaction::new(
                TransactionId::from_uuid(Uuid::from_bytes([9; 16])),
                account,
                Money::new(-1_250, Currency::Usd),
                "2026-06-06T00:00:00Z".parse().unwrap(),
            ),
        ))
        .unwrap();
    kernel.rebuild_transaction_display().unwrap();
    let committed_wal = canonical(&kernel);
    assert_ne!(settled, committed_wal);
    let wal = fs::read(&wal_path).unwrap();
    assert!(wal.len() > 32, "the last commit must be in the WAL");
    assert_eq!(
        fs::read(&path).unwrap(),
        members["vault.db"],
        "the last commit must live only in the WAL"
    );
    members.insert("vault.db-wal".into(), wal);

    let mut listed = serde_json::Map::new();
    for (name, bytes) in &members {
        write_new(&out.join(name), bytes);
        listed.insert(
            name.clone(),
            json!({"bytes": bytes.len(), "sha256": sha(bytes)}),
        );
    }
    let manifest = json!({
        "source": SOURCE,
        "schema_version": SCHEMA,
        "cipher_version": kernel.cipher_version().unwrap(),
        "sqlite_version": finance_kernel::sqlite_version(),
        "members": listed,
        "attachment_id": attachment.id,
        "attachment_plaintext_sha256": sha(ATTACHMENT),
        "settled": settled,
        "committed_wal": committed_wal,
    });
    // Written last: a capture that stopped early leaves no manifest to replay.
    write_new(
        &out.join("corpus.json"),
        &serde_json::to_vec_pretty(&manifest).unwrap(),
    );
    drop(kernel);
}

/// The bytes that were hashed are the bytes that get installed.
fn verified_corpus() -> (Value, BTreeMap<String, Vec<u8>>) {
    let root = PathBuf::from(required("V042_CORPUS_DIR"));
    let raw = fs::read(root.join("corpus.json")).unwrap();
    assert_eq!(
        sha(&raw),
        required("V042_CORPUS_SHA256"),
        "corpus digest mismatch"
    );
    let manifest: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(manifest["source"], SOURCE);
    assert_eq!(manifest["schema_version"], SCHEMA);
    let mut members = BTreeMap::new();
    for (name, expected) in manifest["members"].as_object().unwrap() {
        let bytes = fs::read(root.join(name)).unwrap_or_else(|_| panic!("missing member {name}"));
        assert_eq!(sha(&bytes), expected["sha256"].as_str().unwrap(), "{name}");
        members.insert(name.clone(), bytes);
    }
    for name in [
        "vault.db",
        "vault.db.envelope",
        "vault.db-wal",
        "backup-v2.pcfobk",
    ] {
        assert!(members.contains_key(name), "required member {name} absent");
    }
    (manifest, members)
}

fn install(members: &BTreeMap<String, Vec<u8>>, root: &Path, with_wal: bool) {
    for (name, bytes) in members {
        if name == "backup-v2.pcfobk" || (name == "vault.db-wal" && !with_wal) {
            continue;
        }
        assert!(!name.contains(".."));
        write_new(&root.join(name), bytes);
    }
}

#[test]
#[ignore = "replay only; run through capture.md commands"]
fn replay_production_paths() {
    let (manifest, members) = verified_corpus();
    let attachment: AttachmentId =
        serde_json::from_value(manifest["attachment_id"].clone()).unwrap();

    for (state, wal) in [("settled", false), ("committed_wal", true)] {
        let dir = tempfile::tempdir().unwrap();
        install(&members, dir.path(), wal);
        for _ in 0..2 {
            let mut controller = VaultController::open(dir.path().join("vault.db"));
            controller.unlock(PASSWORD).unwrap();
            assert_eq!(
                canonical(controller.kernel().unwrap()),
                manifest[state],
                "{state}"
            );
            assert_eq!(
                controller
                    .kernel()
                    .unwrap()
                    .read_attachment_bytes(attachment)
                    .unwrap(),
                ATTACHMENT
            );
            assert!(controller.health_check().unwrap().is_healthy());
            controller.lock().unwrap();
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("backup.pcfobk");
    write_new(&package, &members["backup-v2.pcfobk"]);
    let destination = dir.path().join("restored").join("vault.db");
    fs::create_dir(destination.parent().unwrap()).unwrap();
    assert!(matches!(
        Kernel::restore_backup(&package, b"wrong", &destination),
        Err(KernelError::VaultUnlockFailed)
    ));
    assert!(!destination.exists());
    let restored = Kernel::restore_backup(&package, PASSWORD, &destination).unwrap();
    assert_eq!(canonical(&restored), manifest["settled"]);
    assert_eq!(
        restored.read_attachment_bytes(attachment).unwrap(),
        ATTACHMENT
    );
}
