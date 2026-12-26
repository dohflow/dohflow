//! DISPOSABLE v0.4.2 two-way qualification overlay (production paths). Never merged.
//! The same bytes are built at S (v0.4.1) and P (release-v0.4.2). Synthetic data only.
//! Every output is create-only; vaults are opened only on copies this file makes.
use finance_kernel::{
    AccountId, ActorType, AttachmentId, CommandEnvelope, CommandMeta, Currency, Kernel,
    KernelError, Money, RecordTransaction, TransactionId, VaultController,
    NO_RESET_WARNING_ACKNOWLEDGED,
};
use serde_json::{json, Value};
use sha2::Digest;
use sha2::Sha256;
use std::{
    env, fs,
    io::Write,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use uuid::Uuid;

const PASSWORD: &[u8] = b"synthetic v042 baseline password";
const WRONG: &[u8] = b"synthetic v042 wrong password";
const ATTACHMENT: &[u8] = b"%PDF-1.4\nsynthetic-v042-attachment\n%%EOF\n";

fn dir_from(name: &str) -> PathBuf {
    PathBuf::from(env::var_os(name).unwrap_or_else(|| panic!("{name} is required")))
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

/// A new directory: an existing one is a refusal, never reused.
fn fresh(path: PathBuf) -> PathBuf {
    fs::create_dir(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    path
}

fn meta(index: u8) -> CommandMeta {
    CommandMeta {
        command_id: Uuid::from_bytes([index; 16]),
        correlation_id: Uuid::from_bytes([index; 16]),
        causation_id: None,
        actor_type: ActorType::User,
        actor_id: "synthetic-v042-qualification".into(),
        idempotency_key: uuid::Builder::from_random_bytes([index; 16])
            .into_uuid()
            .to_string(),
        issued_at: finance_kernel::IssuedAt::now(),
    }
}

/// Identical to the frozen capture's projection of state.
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

/// The frozen S corpus manifest. The commands verify its digest and SHA256SUMS first.
fn manifest() -> Value {
    let raw = fs::read(dir_from("V042_FROZEN").join("corpus/corpus.json")).unwrap();
    serde_json::from_slice(&raw).unwrap()
}

fn attachment_id() -> AttachmentId {
    serde_json::from_value(manifest()["attachment_id"].clone()).unwrap()
}

/// Copy only vault.db, the envelope, the blobs and (when asked) the WAL. Never an SHM.
fn copy_vault(from: &Path, to: &Path, with_wal: bool) {
    let mut names = vec!["vault.db".to_owned(), "vault.db.envelope".to_owned()];
    if with_wal {
        names.push("vault.db-wal".to_owned());
    }
    for entry in fs::read_dir(from.join("blobs")).unwrap() {
        let name = entry.unwrap().file_name();
        names.push(format!("blobs/{}", name.to_str().unwrap()));
    }
    for name in names {
        write_new(&to.join(&name), &fs::read(from.join(&name)).unwrap());
    }
}

fn corpus_copy(to: &Path, with_wal: bool) {
    copy_vault(&dir_from("V042_FROZEN").join("corpus"), to, with_wal);
}

fn unlocked(dir: &Path) -> VaultController {
    let mut controller = VaultController::open(dir.join("vault.db"));
    controller.unlock(PASSWORD).unwrap();
    controller
}

fn check(controller: &VaultController, expected: &Value, what: &str) {
    let kernel = controller.kernel().unwrap();
    assert_eq!(&canonical(kernel), expected, "{what} state");
    assert_eq!(
        kernel.read_attachment_bytes(attachment_id()).unwrap(),
        ATTACHMENT,
        "{what} attachment"
    );
    assert!(controller.health_check().unwrap().is_healthy(), "{what}");
}

fn open_twice(dir: &Path, expected: &Value, what: &str) {
    for _ in 0..2 {
        let mut controller = unlocked(dir);
        check(&controller, expected, what);
        controller.lock().unwrap();
    }
}

fn refuses_wrong_password(dir: &Path) {
    let mut controller = VaultController::open(dir.join("vault.db"));
    assert!(matches!(
        controller.unlock(WRONG),
        Err(KernelError::VaultUnlockFailed)
    ));
    assert!(controller.kernel().is_none());
}

/// Wrong password creates nothing; the right one restores verified contents.
fn restore(package: &Path, to: &Path, expected: &Value) {
    let destination = to.join("vault.db");
    assert!(!to.exists());
    assert!(matches!(
        Kernel::restore_backup(package, WRONG, &destination),
        Err(KernelError::VaultUnlockFailed)
    ));
    assert!(!to.exists(), "a refused restore created the destination");
    fs::create_dir(to).unwrap();
    let restored = Kernel::restore_backup(package, PASSWORD, &destination).unwrap();
    assert_eq!(&canonical(&restored), expected, "restored state");
    assert_eq!(
        restored.read_attachment_bytes(attachment_id()).unwrap(),
        ATTACHMENT
    );
    restored.lock_checked().unwrap();
}

/// What P's debit must produce, built from the frozen S `committed_wal` state and not from
/// anything P reports. The checksum is recomputed independently by `p_sql`.
fn debited(base: &Value, checksum: u64) -> Value {
    let swap = |text: &str, from: &str, to: &str| {
        assert_eq!(text.matches(from).count(), 1, "{from}");
        text.replacen(from, to, 1)
    };
    let accounts = swap(
        base["accounts"].as_str().unwrap(),
        "minor_units: 244250,",
        "minor_units: 243473,",
    );
    // The new row is S's last debit (transaction 9) with P's id, date and amount.
    let transactions = base["transactions"].as_str().unwrap();
    let start = transactions
        .find("TransactionRow { transaction_id: TransactionId(09090909-")
        .unwrap();
    let end = start + transactions[start..].find(", TransactionRow {").unwrap();
    let row = swap(
        &transactions[start..end],
        "09090909-0909-0909-0909-090909090909",
        "15151515-1515-1515-1515-151515151515",
    );
    let row = swap(&row, "2026-06-06T00:00:00Z", "2026-06-07T00:00:00Z");
    let row = swap(&row, "minor_units: -1250,", "minor_units: -777,");
    // Newest first: it goes directly before transaction 9.
    let (newer, older) = transactions.split_at(start);
    assert_eq!(base["operation_count"], 3);
    assert_ne!(base["projection_checksum"], json!(checksum));
    let mut expected = base.clone();
    expected["accounts"] = json!(accounts);
    expected["transactions"] = json!(format!("{newer}{row}, {older}"));
    expected["operation_count"] = json!(4);
    expected["projection_checksum"] = json!(checksum);
    expected
}

/// The one synthetic debit P commits (command 20, transaction 21).
fn commit_debit(kernel: &Kernel) -> Value {
    kernel
        .dispatch(CommandEnvelope::new(
            meta(20),
            RecordTransaction::new(
                TransactionId::from_uuid(Uuid::from_bytes([21; 16])),
                AccountId::from_uuid(Uuid::from_bytes([1; 16])),
                Money::new(-777, Currency::Usd),
                "2026-06-07T00:00:00Z".parse().unwrap(),
            ),
        ))
        .unwrap();
    kernel.rebuild_transaction_display().unwrap();
    let written = canonical(kernel);
    let checksum = written["projection_checksum"].as_u64().unwrap();
    assert_eq!(
        written,
        debited(&manifest()["committed_wal"], checksum),
        "P debit"
    );
    written
}

fn export(kernel: &Kernel, path: &Path, id: u8) {
    kernel
        .export_unattended_new(
            path,
            "synthetic-v0.4.2",
            "2026-12-26T00:00:00Z".into(),
            Uuid::from_bytes([id; 16]),
        )
        .unwrap();
}

fn written_state() -> Value {
    serde_json::from_slice(&fs::read(dir_from("V042_P_DIR").join("expected.json")).unwrap())
        .unwrap()
}

/// P opens copies of the S corpus and restores the S backup, before any new write.
#[test]
#[ignore = "qualification only; run through qualify.md"]
fn p_forward() {
    let out = dir_from("V042_P_DIR");
    let manifest = manifest();
    for (name, state, wal) in [
        ("open-settled", "settled", false),
        ("open-wal", "committed_wal", true),
    ] {
        let dir = fresh(out.join(name));
        corpus_copy(&dir, wal);
        let envelope = fs::read(dir.join("vault.db.envelope")).unwrap();
        open_twice(&dir, &manifest[state], name);
        assert_eq!(fs::read(dir.join("vault.db.envelope")).unwrap(), envelope);
    }
    restore(
        &dir_from("V042_FROZEN").join("corpus/backup-v2.pcfobk"),
        &out.join("restored-s"),
        &manifest["settled"],
    );
}

/// P commits one debit, reopens to see it once, and exports the P backup.
#[test]
#[ignore = "qualification only; run through qualify.md"]
fn p_write() {
    let out = dir_from("V042_P_DIR");
    let dir = fresh(out.join("p-settled"));
    corpus_copy(&dir, true);
    let mut controller = unlocked(&dir);
    check(&controller, &manifest()["committed_wal"], "before write");
    let written = commit_debit(controller.kernel().unwrap());
    controller.lock().unwrap();
    let mut controller = unlocked(&dir);
    check(&controller, &written, "reopen after write");
    export(
        controller.kernel().unwrap(),
        &out.join("p-backup.pcfobk"),
        22,
    );
    controller.lock().unwrap();
    write_new(
        &out.join("expected.json"),
        &serde_json::to_vec_pretty(&written).unwrap(),
    );
}

/// A child process commits the debit and aborts before any checkpoint or close.
#[test]
#[ignore = "qualification only; run through qualify.md"]
fn p_interrupt() {
    const CHILD: &str = "V042_ABORT_CHILD";
    if let Some(dir) = env::var_os(CHILD) {
        let dir = PathBuf::from(dir);
        let controller = unlocked(&dir);
        let kernel = controller.kernel().unwrap();
        // Checkpoint what S left in the WAL, so the new WAL holds only P's commit.
        export(kernel, &dir.join("checkpoint.pcfobk"), 23);
        let written = commit_debit(kernel);
        write_new(
            &dir.join("child.json"),
            &serde_json::to_vec_pretty(&written).unwrap(),
        );
        std::process::abort();
    }
    let out = dir_from("V042_P_DIR");
    let live = fresh(out.join("interrupt-live"));
    corpus_copy(&live, true);
    let status = Command::new(env::current_exe().unwrap())
        .args(["--ignored", "--exact", "p_interrupt", "--test-threads=1"])
        .env(CHILD, &live)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(
        status.signal(),
        Some(6),
        "child must die by abort: {status}"
    );
    let written: Value =
        serde_json::from_slice(&fs::read(live.join("child.json")).unwrap()).unwrap();
    assert_eq!(written, written_state(), "interrupted write differs");
    assert!(fs::metadata(live.join("vault.db-wal")).unwrap().len() > 32);
    copy_vault(&live, &fresh(out.join("p-wal")), true);
}

/// Production key rotation on a disposable copy; the password does not change.
/// Also restores the P backup on P.
#[test]
#[ignore = "qualification only; run through qualify.md"]
fn p_rotate() {
    let out = dir_from("V042_P_DIR");
    let expected = written_state();
    let source = out.join("p-settled");
    let dir = fresh(out.join("p-rotated"));
    copy_vault(&source, &dir, false);
    let blobs = |dir: &Path| -> Vec<_> {
        fs::read_dir(dir.join("blobs"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect()
    };
    let mut controller = unlocked(&dir);
    controller.rotate_key(PASSWORD).unwrap();
    check(&controller, &expected, "after rotation");
    controller.lock().unwrap();
    open_twice(&dir, &expected, "rotated reopen");
    assert_ne!(
        fs::read(dir.join("vault.db.envelope")).unwrap(),
        fs::read(source.join("vault.db.envelope")).unwrap()
    );
    assert_eq!(blobs(&dir).len(), 1);
    assert_ne!(blobs(&dir), blobs(&source));
    for entry in fs::read_dir(&dir).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(!name.to_str().unwrap().contains("rekey"), "{name:?}");
    }
    restore(
        &out.join("p-backup.pcfobk"),
        &out.join("restored-p"),
        &expected,
    );
}

/// Run at P and again at S, each into its own fresh V042_READ_DIR.
#[test]
#[ignore = "qualification only; run through qualify.md"]
fn read_outputs() {
    let from = dir_from("V042_P_DIR");
    let out = dir_from("V042_READ_DIR");
    let expected = written_state();
    let digest = |dir: &Path| Sha256::digest(fs::read(dir.join("vault.db.envelope")).unwrap());
    for (name, wal) in [("p-settled", false), ("p-wal", true), ("p-rotated", false)] {
        let dir = fresh(out.join(name));
        copy_vault(&from.join(name), &dir, wal);
        open_twice(&dir, &expected, name);
        assert_eq!(digest(&dir), digest(&from.join(name)), "{name} envelope");
        let refused = fresh(out.join(format!("{name}-refused")));
        copy_vault(&from.join(name), &refused, wal);
        refuses_wrong_password(&refused);
    }
    restore(
        &from.join("p-backup.pcfobk"),
        &out.join("restored-p"),
        &expected,
    );
}
