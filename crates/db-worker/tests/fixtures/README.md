# Frozen SQLCipher logical state

`sqlcipher-4.5.7-state.json` is the complete logical state of all 70 application
tables (including migrations, audit/operation history and projections), plus
`user_version`, read from fresh copies of the synthetic outgoing-engine corpus
in `crates/finance-kernel/tests/fixtures/sqlcipher-4.5.7.json`. Rows are sorted
and SQLite values retain their type; text/blob bytes are base64 encoded. This
is test data, not a personal vault or export.

Capture was performed before upgrading, with linked SQLCipher `4.5.7 community`
and SQLite `3.45.3`. The corpus contains both a checkpointed database and a
commit existing only in WAL; no shared-memory index is retained. Tests verify
artifact hashes before decoding, then compare every logical row, run integrity
and foreign-key checks, and exercise the production password/backup paths.

Capture helpers are ignored, require explicit **new** output paths, and refuse
replacement. To reproduce using the outgoing engine, use the fixture checkpoint
commit (before the engine upgrade), not the incoming engine:

```sh
G3M5_CAPTURE_PATH=/tmp/new-outgoing-corpus.json cargo test -p finance-kernel --test engine_compatibility capture_outgoing_engine_corpus -- --ignored --exact
G3M5_STATE_PATH=/tmp/new-outgoing-state.json cargo test -p db-worker --test engine_contract capture_outgoing_sql_state -- --ignored --exact
```

The second command reads the checked-in corpus, not the first command's new
output. Random encryption salts/nonces and generated internal IDs mean a new
capture is not byte-identical. The checked-in capture is immutable evidence:
never regenerate expected state with the incoming engine to make a test pass.

SHA-256 at capture:

- encrypted corpus JSON: `3817d31fa86ef745eea4d9670874be555e6a4248ea2d951dcb3b00a6240db28a`
- logical state JSON: `977dd6866ef51558b3e792aa0d287c1990e0b0315dbf0d18bad555f4bebdba69`

The older frozen PCFOBK v1 fixture remains unchanged and is exercised by
`backup_v1_compat`; no real financial data is used in any of these fixtures.

## SQLCipher 4.14.0 / SQLite 3.51.3 generation (`personal-cfo-5vto5`)

The same two artifacts exist for the engine generation that shipped before the move to SQLCipher
4.20.0 / SQLite 3.54.1: `sqlcipher-4.14.0-state.json` here, read from the corpus in
`crates/finance-kernel/tests/fixtures/sqlcipher-4.14.0.json`. The corpus holds a checkpointed
vault, a commit that exists only in the WAL (no shared-memory index), the envelope, one encrypted
attachment and a v2 backup package, all synthetic. Its provenance block names the capture base
commit (`3d463219`, the v0.4.1 release commit, schema 68) and the packaged engine
(`libsqlite3-sys` 0.38.2, amalgamation SHA-256
`ea0bf0b08f688ca5d9312b2e33e7f81b3f4ae54b5016fb062ae1f2632a30a1b9`). Its synthetic password and
attachment bytes differ from the 4.5.7 generation's and are named per generation in the tests.

These two files were not written by the capture helpers. They are a mechanical conversion of a
capture taken and independently replayed on `3d463219` with the 4.14.0 engine linked, before the
engine moved. That capture is the archive `schema68.tar`, SHA-256
`0d0cceb218e2a019c9def6f669a0e6762af002cd4c699121acd67ab04cc258bc`, whose `frozen/SHA256SUMS`
has SHA-256 `bfd39044c9ec34322fce0d01d49d48bc176d07744a2fa561e292379484d43e67`.

The conversion base64-encodes the five captured files, adds the provenance block and drops
SQLite's own `sqlite_%` tables and the schema listing from the captured state. It was run in the
archive's `frozen/` directory, with `$S` a scratch directory and `$W` this repository's `crates`:

```sh
base64 -i corpus/vault.db -o "$S/db.b64"
base64 -i corpus/vault.db-wal -o "$S/wal.b64"
base64 -i corpus/vault.db.envelope -o "$S/env.b64"
base64 -i corpus/backup-v2.pcfobk -o "$S/bak.b64"
base64 -i corpus/blobs/d6f7b9c795c02ea835a2b1995875ab4a46bdc1251eb47a45e9e259c2240bbd64 -o "$S/blob.b64"

jq -S -n --slurpfile c corpus/corpus.json --slurpfile s state.json \
  --rawfile db "$S/db.b64" --rawfile wal "$S/wal.b64" --rawfile env "$S/env.b64" \
  --rawfile bak "$S/bak.b64" --rawfile blob "$S/blob.b64" \
  '$c[0] as $c | $s[0] as $s
  | def f($n; $b): {($n): {sha256: $c.members[$n].sha256, base64: ($b|rtrimstr("\n"))}};
  ($c.members|keys|map(select(startswith("blobs/")))) as $blobs
  | if ($blobs|length) != 1 or ($c.members|length) != 5 then error("member set") else . end
  | {attachment_id: $c.attachment_id, committed_wal: $c.committed_wal, settled: $c.settled,
     files: (f("vault.db"; $db) + f("vault.db-wal"; $wal) + f("vault.db.envelope"; $env) + f("backup-v2.pcfobk"; $bak) + f($blobs[0]; $blob)),
     provenance: {sqlcipher: $c.cipher_version, sqlite: $c.sqlite_version, rusqlite: "0.40.2", libsqlite3_sys: "0.38.2",
       sqlite_source_id: $s.engine.sqlite_source_id, amalgamation_sha256: $s.binding.amalgamation,
       capture_base_commit: $c.source, schema_version: $c.schema_version,
       features: "bundled-sqlcipher-vendored-openssl,uuid",
       wal_capture: "committed after backup checkpoint; before writer close; no SHM retained"}}' \
  > "$W/finance-kernel/tests/fixtures/sqlcipher-4.14.0.json"

jq -S '.states | with_entries(.value |= {tables: (.tables | with_entries(select(.key | startswith("sqlite_") | not))), user_version: .user_version})' \
  state.json > "$W/db-worker/tests/fixtures/sqlcipher-4.14.0-state.json"
```

SHA-256 of the source files:

- `corpus/corpus.json`: `37fcf9a9f98d7b0ac0b4bd81649b08c3db1b89cbefcdf1629ed86ae64d1b0703`
- `state.json`: `b06608c67be65969b5bee746c910e5e1518fd36ea1ac787450dddb136b96efb4`

SHA-256 of the checked-in conversion:

- encrypted corpus JSON: `1c47a153da612ede47e7d0d961200ee44602e27f3147b4028fe43cbd451b7b31`
- logical state JSON: `12d3b9cbbd0fadf4241a6fa81dd034e5505f6889b583ebab163570b509e30bfe`

The tests open every generation's corpus on the linked engine and require identical canonical state
(`engine_compatibility.rs`, `engine_contract.rs`). Nothing here is a personal vault or export.
