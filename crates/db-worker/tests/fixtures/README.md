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
commit (`8e18e5cd`, the main commit before the engine moved) and the packaged engine
(`libsqlite3-sys` 0.38.2, amalgamation SHA-256
`ea0bf0b08f688ca5d9312b2e33e7f81b3f4ae54b5016fb062ae1f2632a30a1b9`).

Capture was performed on that commit with the 4.14.0 engine linked, before any dependency
changed. Reproduce on that commit only, never on the incoming engine:

```sh
G3M5_CAPTURE_PATH=/tmp/new-4.14.0-corpus.json G3M5_CAPTURE_BASE_COMMIT=<commit> cargo test -p finance-kernel --test engine_compatibility capture_outgoing_engine_corpus_4_14_0 -- --ignored --exact
G3M5_STATE_PATH=/tmp/new-4.14.0-state.json cargo test -p db-worker --test engine_contract capture_outgoing_sql_state_4_14_0 -- --ignored --exact
```

SHA-256 at capture:

- encrypted corpus JSON: `839bcc4f7f3cc4779b6d4c6d52a984493cdc2fdf9c0f84de4a6ad346395d92c9`
- logical state JSON: `04ee2751b4a652afb6c350225978172540bcd2bc53ddd1bf33d7085dca674a7b`

The tests open every generation's corpus on the linked engine and require identical canonical state
(`engine_compatibility.rs`, `engine_contract.rs`). Nothing here is a personal vault or export.
