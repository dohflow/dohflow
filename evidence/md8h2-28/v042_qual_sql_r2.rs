//! DISPOSABLE v0.4.2 two-way qualification overlay (stored state). Never merged.
//! The same bytes are built at S and P. Every read is a read-only open of a temp copy.
//! The typed dump is copied from the frozen capture's `v042_baseline_sql.rs` so it compares
//! with its `state.json` without translation.
//!
//! Order: `s_baseline` (S on the frozen S bytes), `p_forward_sql` (the forward gate, before
//! any P write), then `p_sql` and `s_sql` on what P wrote.
//!
//! Expected deltas, declared before any run:
//! * P opening, restoring or reading a vault: none.
//! * P's one debit: the same nine tables and row counts that differ between the frozen S
//!   `settled` and `committed_wal` states (also one debit plus projection rebuild), with the
//!   new values fixed from the debit's inputs and the frozen starting state.
//! * Key rotation: `attachments.storage_id`, `.wrapped_content_key`, `.content_key_nonce`.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use core_ledger::{AccountId, TransactionId};
use core_money::{Currency, Money};
use db_worker::{project_transaction_display, DbWorker, TransactionDisplayInput};
use rusqlite::{types::ValueRef, Connection, OpenFlags};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};
use vault_crypto::{derive_kek, unwrap_dek, VaultEnvelope};

const PASSWORD: &[u8] = b"synthetic v042 baseline password";

struct Engine {
    cipher: &'static str,
    sqlite: &'static str,
    source_id: &'static str,
}

const S: Engine = Engine {
    cipher: "4.14.0 community",
    sqlite: "3.51.3",
    source_id:
        "2026-03-13 10:38:09 737ae4a34738ffa0c3ff7f9bb18df914dd1cad163f28fd6b6e114a344fe6alt1",
};
const P: Engine = Engine {
    cipher: "4.20.0 community",
    sqlite: "3.54.1",
    source_id:
        "2026-10-16 14:45:20 555e07ef33f69a0957d24d8e555b702464a131d6f1607f4c3c1e4551e8e6alt1",
};

fn dir_from(name: &str) -> PathBuf {
    PathBuf::from(env::var_os(name).unwrap_or_else(|| panic!("{name} is required")))
}

fn read_json(path: PathBuf) -> Value {
    serde_json::from_slice(&fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
        .unwrap()
}

fn envelope(dir: &Path) -> VaultEnvelope {
    VaultEnvelope::from_bytes(&fs::read(dir.join("vault.db.envelope")).unwrap()).unwrap()
}

/// A temp copy of `dir`'s database (and WAL when asked), opened read-only.
fn open_copy(dir: &Path, with_wal: bool) -> (tempfile::TempDir, Connection) {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("vault.db"),
        fs::read(dir.join("vault.db")).unwrap(),
    )
    .unwrap();
    if with_wal && dir.join("vault.db-wal").exists() {
        fs::write(
            temp.path().join("vault.db-wal"),
            fs::read(dir.join("vault.db-wal")).unwrap(),
        )
        .unwrap();
    }
    let envelope = envelope(dir);
    let kek = derive_kek(PASSWORD, &envelope.salt, &envelope.kdf).unwrap();
    let dek = unwrap_dek(&kek, &envelope.wrapped).unwrap();
    let key: String = dek
        .expose_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let conn = Connection::open_with_flags(
        temp.path().join("vault.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    conn.pragma_update(None, "key", format!("x'{key}'"))
        .unwrap();
    (temp, conn)
}

fn text(conn: &Connection, sql: &str) -> String {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn rows(conn: &Connection, sql: &str) -> (Vec<String>, Vec<Value>) {
    let mut stmt = conn.prepare(sql).unwrap();
    let columns: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(str::to_owned)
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

struct Checker {
    engine: Engine,
    frozen: Value,
    _reference_dir: tempfile::TempDir,
    migrations: Vec<Value>,
    schema: Vec<Value>,
}

impl Checker {
    fn new(engine: Engine) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let worker = DbWorker::open(dir.path().join("reference.db"), "reference").unwrap();
        let reference = worker.read_connection().unwrap();
        let migrations = migrations(&reference);
        let schema = schema_objects(&reference);
        let frozen = read_json(dir_from("V042_FROZEN").join("state.json"));
        assert_eq!(migrations.len(), 68);
        assert_eq!(json!(migrations), frozen["migrations"]);
        drop(reference);
        drop(worker);
        Self {
            engine,
            frozen,
            _reference_dir: dir,
            migrations,
            schema,
        }
    }

    /// Engine, schema, format and integrity checks, then the full typed state.
    fn observe(&self, dir: &Path, with_wal: bool) -> (Value, Value) {
        let (_temp, conn) = open_copy(dir, with_wal);
        let at = dir.display();
        assert_eq!(rusqlite::version(), self.engine.sqlite);
        assert_eq!(text(&conn, "SELECT sqlite_version()"), self.engine.sqlite);
        assert_eq!(
            text(&conn, "SELECT sqlite_source_id()"),
            self.engine.source_id
        );
        assert_eq!(text(&conn, "PRAGMA cipher_version"), self.engine.cipher);
        assert_eq!(text(&conn, "PRAGMA cipher_provider"), "openssl");
        assert_eq!(migrations(&conn), self.migrations, "{at} migrations");
        assert_eq!(schema_objects(&conn), self.schema, "{at} schema");
        assert_eq!(text(&conn, "PRAGMA integrity_check"), "ok", "{at}");
        assert!(rows(&conn, "PRAGMA cipher_integrity_check").1.is_empty());
        assert!(rows(&conn, "PRAGMA foreign_key_check").1.is_empty());
        let version: i64 = conn
            .query_row(
                "SELECT schema_version FROM vault_metadata WHERE singleton=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, 68, "{at}");
        let mut format = serde_json::Map::new();
        for name in [
            "page_size",
            "cipher_page_size",
            "kdf_iter",
            "cipher_hmac_algorithm",
            "cipher_kdf_algorithm",
        ] {
            let value: rusqlite::types::Value = conn
                .query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
                .unwrap();
            format.insert(name.into(), json!(format!("{value:?}")));
        }
        // A keyed SQLCipher answers both page-size pragmas itself, as TEXT.
        for name in ["page_size", "cipher_page_size"] {
            assert_eq!(format[name], r#"Text("4096")"#, "{at} {name}");
        }
        let envelope = envelope(dir);
        format.insert("envelope_version".into(), json!(envelope.version));
        format.insert("envelope_kdf".into(), json!(format!("{:?}", envelope.kdf)));
        let state = sql_state(&conn);
        assert_eq!(state["user_version"], 68, "{at}");
        (state, Value::Object(format))
    }
}

fn records<'a>(state: &'a Value, table: &str) -> &'a Vec<Value> {
    state["tables"][table]["records"]
        .as_array()
        .unwrap_or_else(|| panic!("no table {table}"))
}

/// How many rows of `table` hold the 16-byte id `[id; 16]` in `column`.
fn count(state: &Value, table: &str, column: &str, id: u8) -> usize {
    let index = state["tables"][table]["columns"]
        .as_array()
        .unwrap()
        .iter()
        .position(|c| c == column)
        .unwrap_or_else(|| panic!("no column {table}.{column}"));
    let wanted = json!(["blob", STANDARD.encode([id; 16])]);
    records(state, table)
        .iter()
        .filter(|row| row[index] == wanted)
        .count()
}

/// Everything except the named tables is identical; table set and columns never move.
fn unchanged_except(base: &Value, now: &Value, allowed: &[&str], what: &str) {
    for key in ["schema", "user_version", "application_id"] {
        assert!(base[key] == now[key], "{what}: {key} differs");
    }
    let base = base["tables"].as_object().unwrap();
    let now = now["tables"].as_object().unwrap();
    assert!(base.keys().eq(now.keys()), "{what}: table set differs");
    for (name, table) in base {
        assert!(
            table["columns"] == now[name]["columns"],
            "{what}: {name} columns differ"
        );
        if !allowed.contains(&name.as_str()) {
            assert!(*table == now[name], "{what}: {name} differs");
        }
    }
}

fn assert_write_delta(base: &Value, now: &Value, what: &str) {
    let inserts = [
        ("command_idempotency_keys", 1),
        ("ledger_postings", 2),
        ("ledger_transactions", 1),
        ("operation_log", 1),
        ("provenance_links", 1),
        ("transaction_display_rows_read_model", 1),
    ];
    let updates = [
        "projection_cursors",
        "read_model_checksums",
        "sqlite_sequence",
    ];
    let mut allowed: Vec<&str> = inserts.iter().map(|(name, _)| *name).collect();
    allowed.extend(updates);
    unchanged_except(base, now, &allowed, what);
    for (name, added) in inserts {
        let (old, new) = (records(base, name), records(now, name));
        assert_eq!(new.len(), old.len() + added, "{what}: {name} count");
        assert!(
            old.iter().all(|row| new.contains(row)),
            "{what}: {name} lost or rewrote a row"
        );
    }
    for name in updates {
        let (old, new) = (records(base, name), records(now, name));
        assert_eq!(new.len(), old.len(), "{what}: {name} count");
        assert!(new != old, "{what}: {name} did not move");
    }
    assert_debit_rows(base, now, what);
    assert_eq!(count(now, "ledger_transactions", "id", 4), 1, "{what}");
    assert_eq!(count(now, "ledger_transactions", "id", 9), 1, "{what}");
    assert_eq!(count(now, "ledger_transactions", "id", 21), 1, "{what}");
    assert_eq!(count(now, "operation_log", "command_id", 20), 1, "{what}");
}

const DISPLAY: &str = "transaction_display_rows_read_model";

type Row = serde_json::Map<String, Value>;

fn text_cell(value: &str) -> Value {
    json!(["text", STANDARD.encode(value)])
}

fn blob_cell(bytes: &[u8]) -> Value {
    json!(["blob", STANDARD.encode(bytes)])
}

fn int_cell(value: i64) -> Value {
    json!(["integer", value])
}

fn null_cell() -> Value {
    json!(["null"])
}

fn bytes_of(cell: &Value) -> Vec<u8> {
    STANDARD.decode(cell[1].as_str().unwrap()).unwrap()
}

fn string_of(cell: &Value) -> String {
    assert_eq!(cell[0], "text", "{cell}");
    String::from_utf8(bytes_of(cell)).unwrap()
}

/// Every row of `table` as column name to typed cell.
fn named(state: &Value, table: &str) -> Vec<Row> {
    let columns = state["tables"][table]["columns"].as_array().unwrap();
    records(state, table)
        .iter()
        .map(|row| {
            columns
                .iter()
                .zip(row.as_array().unwrap())
                .map(|(column, cell)| (column.as_str().unwrap().to_owned(), cell.clone()))
                .collect()
        })
        .collect()
}

fn only(mut rows: Vec<Row>) -> Row {
    assert_eq!(rows.len(), 1);
    rows.remove(0)
}

/// The one row of `table` in `now` that `base` does not have.
fn added(base: &Value, now: &Value, table: &str) -> Row {
    let old = named(base, table);
    let mut rows = named(now, table);
    rows.retain(|row| !old.contains(row));
    only(rows)
}

fn row_of(cells: &[(&str, Value)]) -> Row {
    cells
        .iter()
        .map(|(column, cell)| ((*column).to_owned(), cell.clone()))
        .collect()
}

/// Production's read-model checksum (FNV-1a over the rows' `Debug` form), computed here from
/// stored display rows plus any expected new one.
fn projection_checksum(state: &Value, extra: Option<TransactionDisplayInput>) -> i64 {
    let uuid = |cell: &Value| uuid::Uuid::from_slice(&bytes_of(cell)).unwrap();
    let mut inputs: Vec<TransactionDisplayInput> = named(state, DISPLAY)
        .iter()
        .map(|row| {
            assert_eq!(string_of(&row["currency"]), "USD");
            TransactionDisplayInput {
                transaction_id: TransactionId::from_uuid(uuid(&row["transaction_id"])),
                account_id: AccountId::from_uuid(uuid(&row["account_id"])),
                occurred_at: chrono::DateTime::parse_from_rfc3339(&string_of(&row["occurred_at"]))
                    .unwrap()
                    .with_timezone(&chrono::Utc),
                amount: Money::new(row["minor_units"][1].as_i64().unwrap(), Currency::Usd),
                op_seq: row["last_projected_op_seq"][1].as_i64().unwrap(),
            }
        })
        .chain(extra)
        .collect();
    inputs.sort_by_key(|i| (i.transaction_id.as_uuid(), i.account_id.as_uuid()));
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for row in project_transaction_display(&inputs) {
        for byte in format!("{row:?}").bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash as i64
}

/// The debit's exact rows: command 20, transaction 21, -777 USD on 2026-06-07, against the
/// same two ledger accounts as S's last debit (command 8). `base` is frozen `committed_wal`.
fn assert_debit_rows(base: &Value, now: &Value, what: &str) {
    let command = blob_cell(&[20; 16]);
    let transaction = blob_cell(&[21; 16]);
    let account = blob_cell(&[1; 16]);
    // The key `meta(20)` sends: `uuid::Builder` sets the version and variant bits of [20; 16].
    let key = "14141414-1414-4414-9414-141414141414";

    // S's own last debit supplies the values a debit does not choose.
    let previous = only(
        named(base, "operation_log")
            .into_iter()
            .filter(|row| row["command_id"] == blob_cell(&[8; 16]))
            .collect(),
    );
    assert_eq!(previous["op_seq"], int_cell(3), "{what}");
    let offset = only(
        named(base, "ledger_postings")
            .into_iter()
            .filter(|row| {
                row["transaction_id"] == blob_cell(&[9; 16]) && row["minor_units"] == int_cell(1250)
            })
            .collect(),
    )["ledger_account_id"]
        .clone();

    assert_eq!(
        added(base, now, "ledger_transactions"),
        row_of(&[
            ("id", transaction.clone()),
            ("operation_id", command.clone()),
            ("occurred_at", text_cell("2026-06-07T00:00:00+00:00")),
            ("currency", text_cell("USD")),
            ("voided_at", null_cell()),
        ]),
        "{what}: transaction"
    );
    // The caller already requires exactly two new postings and every old one retained.
    let postings = named(now, "ledger_postings");
    for (ledger_account, minor) in [(blob_cell(&[3; 16]), -777), (offset, 777)] {
        let expected = row_of(&[
            ("transaction_id", transaction.clone()),
            ("ledger_account_id", ledger_account),
            ("minor_units", int_cell(minor)),
            ("currency", text_cell("USD")),
            ("currency_exponent", int_cell(2)),
            ("posting_date", text_cell("2026-06-07")),
        ]);
        assert!(postings.contains(&expected), "{what}: posting {minor}");
    }

    // Generated values are shape-checked, then carried into an otherwise exact row.
    let operation = added(base, now, "operation_log");
    assert!(
        operation["hlc_timestamp"][1].as_i64() > previous["hlc_timestamp"][1].as_i64(),
        "{what}: clock"
    );
    string_of(&operation["created_at"]);
    assert_eq!(operation["write_set_hash"][0], "blob", "{what}");
    assert_eq!(bytes_of(&operation["write_set_hash"]).len(), 32, "{what}");
    assert_ne!(
        operation["write_set_hash"], previous["write_set_hash"],
        "{what}"
    );
    assert_eq!(operation["payload"][0], "blob", "{what}");
    let payload: Value = serde_json::from_slice(&bytes_of(&operation["payload"])).unwrap();
    assert_eq!(
        payload,
        json!({"record_transaction": {
            "account_id": "01010101-0101-0101-0101-010101010101",
            "amount": {"currency": "USD", "currency_exponent": "2", "minor_units": "-777"},
            "occurred_at": "2026-06-07T00:00:00Z",
            "transaction_id": "15151515-1515-1515-1515-151515151515",
        }}),
        "{what}: payload"
    );
    let mut expected = previous.clone();
    for (column, cell) in [
        ("op_seq", int_cell(4)),
        ("command_id", command.clone()),
        ("correlation_id", command.clone()),
        ("actor_id", text_cell("synthetic-v042-qualification")),
        ("idempotency_key", text_cell(key)),
    ] {
        expected.insert(column.into(), cell);
    }
    for column in ["hlc_timestamp", "created_at", "payload", "write_set_hash"] {
        expected.insert(column.into(), operation[column].clone());
    }
    assert_eq!(operation, expected, "{what}: operation");

    let idempotency = added(base, now, "command_idempotency_keys");
    string_of(&idempotency["expires_at"]);
    assert_eq!(
        idempotency,
        row_of(&[
            ("idempotency_key", text_cell(key)),
            ("command_id", command),
            ("command_type", text_cell("record_transaction")),
            ("result_ref_json", text_cell(r#"{"op_seq":4}"#)),
            ("op_seq", int_cell(4)),
            ("expires_at", idempotency["expires_at"].clone()),
        ]),
        "{what}: idempotency"
    );
    assert_eq!(
        added(base, now, "provenance_links"),
        row_of(&[
            ("op_seq", int_cell(4)),
            ("entity_type", text_cell("account")),
            ("entity_id", account.clone()),
        ]),
        "{what}: provenance"
    );
    assert_eq!(
        added(base, now, DISPLAY),
        row_of(&[
            ("transaction_id", transaction),
            ("account_id", account),
            ("occurred_at", text_cell("2026-06-07T00:00:00+00:00")),
            ("minor_units", int_cell(-777)),
            ("currency", text_cell("USD")),
            ("merchant_identity_id", null_cell()),
            ("primary_category_id", null_cell()),
            ("category_confidence_bps", int_cell(0)),
            ("category_source", text_cell("uncategorized")),
            ("recurring_event_id", null_cell()),
            ("review_status", text_cell("needs_review")),
            ("last_projected_op_seq", int_cell(4)),
        ]),
        "{what}: projected row"
    );

    // The helper must reproduce S's own stored checksum before it is trusted for P's.
    assert_eq!(
        only(named(base, "projection_cursors"))["content_checksum"],
        int_cell(projection_checksum(base, None)),
        "{what}: checksum helper"
    );
    let checksum = projection_checksum(
        base,
        Some(TransactionDisplayInput {
            transaction_id: TransactionId::from_uuid(uuid::Uuid::from_bytes([21; 16])),
            account_id: AccountId::from_uuid(uuid::Uuid::from_bytes([1; 16])),
            occurred_at: "2026-06-07T00:00:00Z".parse().unwrap(),
            amount: Money::new(-777, Currency::Usd),
            op_seq: 4,
        }),
    );
    let cursor = only(named(now, "projection_cursors"));
    string_of(&cursor["last_rebuild_at"]);
    assert_eq!(
        cursor,
        row_of(&[
            ("read_model_name", text_cell("transaction_display")),
            ("last_applied_op_seq", int_cell(4)),
            ("last_rebuild_at", cursor["last_rebuild_at"].clone()),
            ("content_checksum", int_cell(checksum)),
        ]),
        "{what}: cursor"
    );
    assert_eq!(
        only(named(now, "read_model_checksums")),
        row_of(&[
            ("read_model_name", text_cell("transaction_display")),
            ("current_checksum", int_cell(checksum)),
            ("computed_at", cursor["last_rebuild_at"].clone()),
        ]),
        "{what}: stored checksum"
    );
    assert_eq!(
        only(named(now, "sqlite_sequence")),
        row_of(&[("name", text_cell("operation_log")), ("seq", int_cell(4))]),
        "{what}: sequence"
    );
}

fn assert_rotation_delta(base: &Value, now: &Value) {
    unchanged_except(base, now, &["attachments"], "rotation");
    let columns = base["tables"]["attachments"]["columns"].as_array().unwrap();
    let (old, new) = (records(base, "attachments"), records(now, "attachments"));
    assert_eq!((old.len(), new.len()), (1, 1));
    for (index, column) in columns.iter().enumerate() {
        let may_change = ["storage_id", "wrapped_content_key", "content_key_nonce"]
            .contains(&column.as_str().unwrap());
        assert_eq!(old[0][index] != new[0][index], may_change, "{column}");
    }
}

fn write_report(value: &Value) {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir_from("V042_REPORT"))
        .unwrap();
    file.write_all(&serde_json::to_vec_pretty(value).unwrap())
        .unwrap();
    file.sync_all().unwrap();
}

/// S's engine on the untouched S bytes: the format reference every later leg must match.
#[test]
#[ignore = "qualification only; run through qualify.md"]
fn s_baseline() {
    let check = Checker::new(S);
    let corpus = dir_from("V042_FROZEN").join("corpus");
    let (settled, format) = check.observe(&corpus, false);
    assert!(settled == check.frozen["states"]["settled"], "S settled");
    let (committed, wal_format) = check.observe(&corpus, true);
    assert!(
        committed == check.frozen["states"]["committed_wal"],
        "S WAL"
    );
    assert_eq!(wal_format, format, "S WAL format");
    write_report(&json!({ "format": format }));
}

/// The forward gate: P on the raw S bytes, then after P's production open and restore.
#[test]
#[ignore = "qualification only; run through qualify.md"]
fn p_forward_sql() {
    let check = Checker::new(P);
    let out = dir_from("V042_P_DIR");
    let baseline = read_json(dir_from("V042_S_BASELINE"));
    let settled = &check.frozen["states"]["settled"];
    let committed = &check.frozen["states"]["committed_wal"];
    let corpus = dir_from("V042_FROZEN").join("corpus");
    let mut observed = serde_json::Map::new();
    for (name, dir, with_wal, base) in [
        ("raw-settled", corpus.clone(), false, settled),
        ("raw-wal", corpus, true, committed),
        ("open-settled", out.join("open-settled"), true, settled),
        ("open-wal", out.join("open-wal"), true, committed),
        ("restored-s", out.join("restored-s"), true, settled),
    ] {
        let (state, format) = check.observe(&dir, with_wal);
        assert!(&state == base, "{name} state");
        assert_eq!(format, baseline["format"], "{name} format");
        observed.insert(name.into(), format);
    }
    write_report(&Value::Object(observed));
}

#[test]
#[ignore = "qualification only; run through qualify.md"]
fn p_sql() {
    let check = Checker::new(P);
    let out = dir_from("V042_P_DIR");
    let read = dir_from("V042_READ_DIR");
    let baseline = read_json(dir_from("V042_S_BASELINE"));
    let committed = &check.frozen["states"]["committed_wal"];

    let mut report = serde_json::Map::new();
    for name in ["p-settled", "p-wal", "p-rotated", "restored-p"] {
        let (state, format) = check.observe(&out.join(name), true);
        assert_eq!(format, baseline["format"], "{name} format");
        report.insert(name.into(), json!({"state": state, "format": format}));
    }
    assert_write_delta(committed, &report["p-settled"]["state"], "p-settled");
    assert_write_delta(committed, &report["p-wal"]["state"], "p-wal");
    assert_rotation_delta(&report["p-settled"]["state"], &report["p-rotated"]["state"]);
    assert!(report["restored-p"]["state"] == report["p-settled"]["state"]);
    let (before, after) = (
        envelope(&out.join("p-settled")),
        envelope(&out.join("p-rotated")),
    );
    assert_eq!(before.kdf, after.kdf);
    assert_ne!(before.salt.as_bytes(), after.salt.as_bytes());

    // The interrupted commit was in the WAL only.
    let main_only = check.observe(&out.join("p-wal"), false).0;
    assert_eq!(count(&main_only, "ledger_transactions", "id", 21), 0);
    assert_eq!(count(&main_only, "operation_log", "command_id", 20), 0);

    for name in ["p-settled", "p-wal", "p-rotated", "restored-p"] {
        let (reopened, format) = check.observe(&read.join(name), true);
        assert!(reopened == report[name]["state"], "P reopen of {name}");
        assert_eq!(format, baseline["format"], "P reopen of {name} format");
    }
    // The kernel-level expectation carries the same independently checked checksum.
    let written = read_json(out.join("expected.json"));
    let cursor = only(named(&report["p-settled"]["state"], "projection_cursors"));
    assert_eq!(
        int_cell(written["projection_checksum"].as_u64().unwrap() as i64),
        cursor["content_checksum"]
    );
    write_report(&Value::Object(report));
}

#[test]
#[ignore = "qualification only; run through qualify.md"]
fn s_sql() {
    let check = Checker::new(S);
    let out = dir_from("V042_P_DIR");
    let read = dir_from("V042_READ_DIR");
    let report = read_json(dir_from("V042_P_REPORT"));
    let mut observed = serde_json::Map::new();
    for name in ["p-settled", "p-wal", "p-rotated", "restored-p"] {
        // S's engine on P's bytes before S's production code, then after it.
        for (when, dir) in [("raw", out.join(name)), ("opened", read.join(name))] {
            let (state, format) = check.observe(&dir, true);
            assert!(state == report[name]["state"], "S {when} {name} state");
            assert_eq!(format, report[name]["format"], "S {when} {name} format");
            observed.insert(format!("{name}-{when}"), format);
        }
    }
    write_report(&Value::Object(observed));
}
