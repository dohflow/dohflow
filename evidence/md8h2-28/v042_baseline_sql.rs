//! DISPOSABLE capture-only overlay on v0.4.1 (schema 68). Never merged into the product.
//! Reads only the digest-pinned corpus named by the environment. No legacy fixture,
//! no default path, no fallback. Run through `capture.md commands`.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use db_worker::DbWorker;
use rusqlite::{types::ValueRef, Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};
use vault_crypto::{derive_kek, unwrap_dek, VaultEnvelope};

const SOURCE: &str = "3d4632191590b8c6f55520f56b815df23550053c";
const SCHEMA: i64 = 68;
const PASSWORD: &[u8] = b"synthetic v042 baseline password";
const CIPHER: &str = "4.14.0 community";
const SQLITE: &str = "3.51.3";
const SOURCE_ID: &str =
    "2026-03-13 10:38:09 737ae4a34738ffa0c3ff7f9bb18df914dd1cad163f28fd6b6e114a344fe6alt1";

type Members = BTreeMap<String, Vec<u8>>;

fn required(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("{name} is required"))
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn require_schema(version: i64) -> Result<(), String> {
    if version == SCHEMA {
        Ok(())
    } else {
        Err(format!("schema {version}, expected {SCHEMA}"))
    }
}

fn files_under(root: &Path, dir: &Path, found: &mut BTreeSet<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            files_under(root, &entry.path(), found);
        } else {
            let relative = entry.path().strip_prefix(root).unwrap().to_owned();
            found.insert(relative.to_str().unwrap().to_owned());
        }
    }
}

/// Verify the manifest digest, the exact member set and every member; return the hashed bytes.
fn load(root: &Path, digest: &str) -> Result<(Value, Members), String> {
    let raw = fs::read(root.join("corpus.json")).map_err(|e| format!("manifest: {e}"))?;
    if sha(&raw) != digest {
        return Err("corpus digest mismatch".into());
    }
    let manifest: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if manifest["source"] != SOURCE {
        return Err("wrong source commit".into());
    }
    require_schema(manifest["schema_version"].as_i64().ok_or("no schema")?)?;
    let listed = manifest["members"].as_object().ok_or("no members")?;
    for name in [
        "vault.db",
        "vault.db.envelope",
        "vault.db-wal",
        "backup-v2.pcfobk",
    ] {
        if !listed.contains_key(name) {
            return Err(format!("required member {name} not listed"));
        }
    }
    let mut members = Members::new();
    for (name, expected) in listed {
        let bytes = fs::read(root.join(name)).map_err(|_| format!("missing member {name}"))?;
        if expected["sha256"] != sha(&bytes) || expected["bytes"] != bytes.len() {
            return Err(format!("member {name} mismatch"));
        }
        members.insert(name.clone(), bytes);
    }
    let mut found = BTreeSet::new();
    files_under(root, root, &mut found);
    found.remove("corpus.json");
    if found != members.keys().cloned().collect() {
        return Err("corpus directory holds unlisted files".into());
    }
    Ok((manifest, members))
}

/// A fresh temp copy of the verified bytes, opened read-only.
fn open_copy(members: &Members, with_wal: bool) -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("vault.db"), &members["vault.db"]).unwrap();
    if with_wal {
        fs::write(dir.path().join("vault.db-wal"), &members["vault.db-wal"]).unwrap();
    }
    let envelope = VaultEnvelope::from_bytes(&members["vault.db.envelope"]).unwrap();
    let kek = derive_kek(PASSWORD, &envelope.salt, &envelope.kdf).unwrap();
    let dek = unwrap_dek(&kek, &envelope.wrapped).unwrap();
    let key: String = dek
        .expose_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let conn = Connection::open_with_flags(
        dir.path().join("vault.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    conn.pragma_update(None, "key", format!("x'{key}'"))
        .unwrap();
    (dir, conn)
}

fn text(conn: &Connection, sql: &str) -> String {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn rows(conn: &Connection, sql: &str) -> (Vec<String>, Vec<Value>) {
    let mut stmt = conn.prepare(sql).unwrap();
    let columns: Vec<String> = stmt
        .column_names()
        .iter()
        .map(|c| (*c).to_owned())
        .collect();
    let width = columns.len();
    let mut records: Vec<Value> = stmt
        .query_map([], |row| {
            let values: Vec<Value> = (0..width)
                .map(|i| match row.get_ref(i).unwrap() {
                    ValueRef::Null => json!(["null"]),
                    ValueRef::Integer(n) => json!(["integer", n]),
                    ValueRef::Real(n) => json!(["real_bits", format!("{:016x}", n.to_bits())]),
                    ValueRef::Text(b) => json!(["text", STANDARD.encode(b)]),
                    ValueRef::Blob(b) => json!(["blob", STANDARD.encode(b)]),
                })
                .collect();
            Ok(json!(values))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    records.sort_by_cached_key(Value::to_string);
    (columns, records)
}

fn schema_objects(conn: &Connection) -> Vec<Value> {
    rows(conn, "SELECT type, name, tbl_name, sql FROM sqlite_master").1
}

fn migrations(conn: &Connection) -> Vec<Value> {
    rows(
        conn,
        "SELECT version, name, content_hash FROM schema_migrations",
    )
    .1
}

/// Every table, including SQLite's own, with typed values.
fn sql_state(conn: &Connection) -> Value {
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut state = serde_json::Map::new();
    for table in tables {
        let quoted = table.replace('"', "\"\"");
        let (columns, records) = rows(conn, &format!("SELECT * FROM \"{quoted}\""));
        state.insert(table, json!({"columns": columns, "records": records}));
    }
    let pragma = |name: &str| -> i64 {
        conn.pragma_query_value(None, name, |row| row.get(0))
            .unwrap()
    };
    json!({
        "tables": state,
        "schema": schema_objects(conn),
        "user_version": pragma("user_version"),
        "application_id": pragma("application_id"),
    })
}

fn count(conn: &Connection, sql: &str, id: u8) -> i64 {
    conn.query_row(sql, [[id; 16].as_slice()], |row| row.get(0))
        .unwrap()
}

/// Engine, schema, migration, integrity and last-commit checks on both copies.
fn observe(members: &Members) -> Value {
    let reference_dir = tempfile::tempdir().unwrap();
    let worker = DbWorker::open(reference_dir.path().join("reference.db"), "reference").unwrap();
    let reference = worker.read_connection().unwrap();
    let expected_migrations = migrations(&reference);
    assert_eq!(expected_migrations.len(), SCHEMA as usize);
    let versions: BTreeSet<i64> = expected_migrations
        .iter()
        .map(|row| row[0][1].as_i64().unwrap())
        .collect();
    assert_eq!(versions, (1..=SCHEMA).collect::<BTreeSet<i64>>());

    let mut states = serde_json::Map::new();
    let mut engine = Value::Null;
    for (name, with_wal, last) in [("settled", false, 0), ("committed_wal", true, 1)] {
        let (_dir, conn) = open_copy(members, with_wal);
        assert_eq!(text(&conn, "SELECT sqlite_source_id()"), SOURCE_ID);
        assert_eq!(text(&conn, "SELECT sqlite_version()"), SQLITE);
        assert_eq!(rusqlite::version(), SQLITE);
        assert_eq!(text(&conn, "PRAGMA cipher_version"), CIPHER);
        assert_eq!(text(&conn, "PRAGMA cipher_provider"), "openssl");
        engine = json!({
            "sqlcipher": CIPHER,
            "sqlite": SQLITE,
            "sqlite_source_id": SOURCE_ID,
            "cipher_provider": "openssl",
            "cipher_provider_version": text(&conn, "PRAGMA cipher_provider_version"),
        });
        require_schema(
            conn.pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap(),
        )
        .unwrap();
        require_schema(
            conn.query_row(
                "SELECT schema_version FROM vault_metadata WHERE singleton=1",
                [],
                |r| r.get(0),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(migrations(&conn), expected_migrations, "{name} migrations");
        assert_eq!(
            schema_objects(&conn),
            schema_objects(&reference),
            "{name} schema"
        );
        assert_eq!(text(&conn, "PRAGMA integrity_check"), "ok");
        assert!(rows(&conn, "PRAGMA cipher_integrity_check").1.is_empty());
        assert!(rows(&conn, "PRAGMA foreign_key_check").1.is_empty());
        let transactions = "SELECT count(*) FROM ledger_transactions WHERE id=?1";
        let operations = "SELECT count(*) FROM operation_log WHERE command_id=?1";
        assert_eq!(count(&conn, transactions, 4), 1, "{name} first transaction");
        assert_eq!(count(&conn, operations, 5), 1, "{name} first operation");
        assert_eq!(
            count(&conn, transactions, 9),
            last,
            "{name} last transaction"
        );
        assert_eq!(count(&conn, operations, 8), last, "{name} last operation");
        // The writer's final commit is the projection rebuild that follows the operation.
        let shown =
            "SELECT count(*) FROM transaction_display_rows_read_model WHERE transaction_id=?1";
        assert_eq!(count(&conn, shown, 4), 1, "{name} first projection");
        assert_eq!(count(&conn, shown, 9), last, "{name} last projection");
        let number = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(
            number(
                "SELECT last_applied_op_seq FROM projection_cursors
                 WHERE read_model_name='transaction_display'"
            ),
            number("SELECT max(op_seq) FROM operation_log"),
            "{name} projection cursor"
        );
        assert_eq!(
            number(
                "SELECT count(*) FROM projection_cursors c JOIN read_model_checksums r
                 ON r.read_model_name=c.read_model_name
                 AND r.current_checksum=c.content_checksum
                 WHERE c.read_model_name='transaction_display'"
            ),
            1,
            "{name} projection checksum"
        );
        states.insert(name.into(), sql_state(&conn));
    }
    assert_ne!(states["settled"], states["committed_wal"]);
    json!({"engine": engine, "migrations": expected_migrations, "states": states})
}

fn corpus_from_env() -> (PathBuf, String) {
    (
        PathBuf::from(required("V042_CORPUS_DIR")),
        required("V042_CORPUS_SHA256"),
    )
}

fn binding_from_env() -> Value {
    serde_json::from_slice(&fs::read(required("V042_BINDING")).unwrap()).unwrap()
}

#[test]
#[ignore = "capture only; run through capture.md commands"]
fn capture_state() {
    let (root, digest) = corpus_from_env();
    let (_, members) = load(&root, &digest).unwrap();
    let mut state = observe(&members);
    state["corpus_sha256"] = json!(digest);
    state["binding"] = binding_from_env();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(required("V042_STATE"))
        .unwrap();
    file.write_all(&serde_json::to_vec_pretty(&state).unwrap())
        .unwrap();
    file.sync_all().unwrap();
}

#[test]
#[ignore = "replay only; run through capture.md commands"]
fn replay_state() {
    let raw = fs::read(required("V042_STATE")).unwrap();
    assert_eq!(
        sha(&raw),
        required("V042_STATE_SHA256"),
        "state digest mismatch"
    );
    let frozen: Value = serde_json::from_slice(&raw).unwrap();
    let (root, digest) = corpus_from_env();
    assert_eq!(frozen["corpus_sha256"], json!(digest));
    assert_eq!(frozen["binding"], binding_from_env(), "binding mismatch");
    let (_, members) = load(&root, &digest).unwrap();
    let observed = observe(&members);
    for key in ["engine", "migrations", "states"] {
        assert!(observed[key] == frozen[key], "replayed {key} differs");
    }
}

/// Negative controls on throwaway copies of the verified corpus.
#[test]
#[ignore = "replay only; run through capture.md commands"]
fn replay_refusals() {
    let (root, digest) = corpus_from_env();
    let (manifest, members) = load(&root, &digest).unwrap();
    let copy = |manifest: &Value| {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in &members {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let raw = serde_json::to_vec(manifest).unwrap();
        fs::write(dir.path().join("corpus.json"), &raw).unwrap();
        (dir, sha(&raw))
    };
    let refused = |root: &Path, digest: &str| load(root, digest).unwrap_err();

    let (dir, ok) = copy(&manifest);
    load(dir.path(), &ok).unwrap();
    assert_eq!(
        refused(dir.path(), &"0".repeat(64)),
        "corpus digest mismatch"
    );

    fs::remove_file(dir.path().join("vault.db-wal")).unwrap();
    assert_eq!(refused(dir.path(), &ok), "missing member vault.db-wal");

    let (dir, ok) = copy(&manifest);
    let mut bytes = members["vault.db"].clone();
    bytes[100] ^= 1;
    fs::write(dir.path().join("vault.db"), bytes).unwrap();
    assert_eq!(refused(dir.path(), &ok), "member vault.db mismatch");

    let (dir, ok) = copy(&manifest);
    fs::write(dir.path().join("vault.db-shm"), b"stray").unwrap();
    assert_eq!(
        refused(dir.path(), &ok),
        "corpus directory holds unlisted files"
    );

    for wrong in [53, 78] {
        let mut changed = manifest.clone();
        changed["schema_version"] = json!(wrong);
        let (dir, ok) = copy(&changed);
        assert_eq!(
            refused(dir.path(), &ok),
            format!("schema {wrong}, expected 68")
        );
        assert!(require_schema(wrong).is_err());
    }
}
