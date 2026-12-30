# Vault format

This is the public format authority for DohFlow data. It has shipped and
specified content, kept apart on purpose:

- **Part A** describes the formats the application writes and reads today: the
  local vault, its key hierarchy, the schema, and the `.pcfobk` backup.
- **Part B** specifies what the portable export and the Sync genesis snapshot
  carry. Both are **not implemented**.
- **Part C** specifies the cryptographic framing, the canonical encodings and the
  Sync wire formats behind them. It is **not implemented** either.
- **Part D** specifies the device-local record that keeps an unshared import on
  its device. Local recording is implemented; the full sharing policy is not.

# Part A — Local vault and backup (shipped)

Part A describes only formats that the current application writes or reads. Do
not treat a SQLCipher database image or a `.pcfobk` backup as a Sync snapshot or
as a portable export.

The version pins below are checked against production code by
`crates/db-worker/tests/vault_format_spec.rs` and the backup integration tests.
Changing a persisted schema or envelope without updating this specification
fails CI. The [table-class manifest](../../crates/db-worker/table_classes.toml)
and its real-SQLCipher test are the exhaustive table and field inventory; this
document defines the meaning and compatibility of those bytes.

<!-- vault-format: spec-version=57 -->
<!-- vault-format: schema-version=82 -->
<!-- vault-format: envelope-version=1 -->
<!-- vault-format: backup-write-version=2 -->
<!-- vault-format: backup-read-versions=1,2 -->
<!-- vault-format: backup-manifest-version=1 -->
<!-- vault-format: engine-sqlcipher=4.20.0 community -->
<!-- vault-format: engine-sqlite=3.54.1 -->

## Local vault files and key hierarchy

The app stores a SQLCipher-encrypted `vault.db`, its plaintext
`vault.db.envelope` sidecar, and separately encrypted attachment blobs in
`blobs/` ([ADR 0002](../adr/0002-local-encrypted-vault.md),
[ADR 0023](../adr/0023-encrypted-attachment-store.md)). The sidecar contains
public KDF parameters and the wrapped vault key, not financial records or a
password. Blob filenames are opaque keyed storage IDs; original filenames and
other document metadata live inside SQLCipher. A raw copy of these files is not
the supported backup/export procedure.

The user's password and the sidecar's 16-byte salt/Argon2id parameters derive
a 256-bit key-encrypting key (KEK). AES-256-GCM unwraps a random 256-bit vault
data-encrypting key (DEK); an incorrect password fails authentication. The DEK
keys SQLCipher directly. Each attachment has its own random content key,
wrapped by the vault DEK. The password and KEK are never persisted. Password
change rewraps the DEK rather than rewriting the whole database. The current
creation profile is Argon2id with 65,536 KiB memory, time cost 3, parallelism
1, and parameter-shape version 1; the serialized values, not a presumed
profile, control unlock. The envelope is authoritative: the `kdf_*` columns in
`vault_metadata` are a creation-time stamp from build constants, are not kept in
sync with the envelope (a password change or key rotation does not update them),
and are never used to open a vault. See [encryption design](../security/encryption-design.md)
for the supported profile floor and engine pin.

**Key rotation** ([ADR 0083](../adr/0083-vault-key-rotation.md)) replaces the
DEK itself, unlike a password change, which only re-wraps the same DEK. A
rotation re-encrypts the database into a sibling file, re-wraps every
attachment's content key under the new DEK, re-addresses every blob (below),
writes a new envelope with a fresh salt at the current Argon2id profile, and
commits with one atomic rename of a journal. The vault's *meaning* is unchanged
by a rotation; every byte of `vault.db`, the sidecar and the blob names is
not. Rotation does not touch backups, which carry their own envelope and stay
openable with the password that was current when each was made.

**Attachment addressing.** A blob's name is the hex of
`HMAC-SHA256(addr_subkey, plaintext)`, where `addr_subkey` is
`HKDF-SHA256(DEK, salt = none, info = "personal-cfo/attachment-addressing/v1")`
(`crates/vault-crypto/src/attachment.rs`). Names are therefore deterministic
per vault and DEK, which gives local deduplication, and they change when the
DEK changes. A storage ID is a local, DEK-bound address: it is never a portable
or service-facing identifier.

### Principal files beside the vault

| File | Meaning |
| --- | --- |
| `vault.db` | SQLCipher database, keyed with the raw DEK |
| `vault.db.envelope` | plaintext sidecar (layout below) |
| `blobs/` | encrypted attachment blobs under opaque storage IDs |
| `vault.db.runner.lock` | advisory exclusive lock (the vault lease) held while a vault is unlocked, and across every step that renames or removes the vault's files with no worker running: startup rotation recovery, the rotation swap, delete, restore. A second opener fails with a typed vault-in-use error and touches no file. The OS releases it on close, exit or crash; a leftover file never blocks the next open |
| `vault.db-wal`, `vault.db-shm`, `vault.db-journal` | SQLite side files: the WAL files while the vault is open, and a rollback journal if the database briefly uses that mode |
| `vault.db.rekey`, `vault.db.rekey.tmp`, `vault.db.rekey-new`, `vault.db.envelope.rekey-new`, `vault.db.rekey-old` | transient files of an in-progress or interrupted key rotation: the journal (`preparing`, `prepared`, `committed`), its temp file, the re-encrypted copy, the new envelope and the old database |
| `vault.db.rebase`, `vault.db.rebase.tmp` | transient files of an in-progress or interrupted Sync rebase swap: the journal (`preparing`, `prepared`, `committed`) and its temp file |
| `sync/base.db` | the Sync base image: the vault as of `sync_base.base_seq`, credentials stripped, under the vault's DEK; a rebase swap replaces it with the new base; a rotation re-encrypts it and re-wraps and re-addresses the attachment key material inside it, as it does in the vault ([ADR 0083](../adr/0083-vault-key-rotation.md) Addendum C) |
| `sync/pre-rebase.db` | the vault a rebase swap replaced, kept until the next accepted push: a full copy under the current DEK, connector credentials included; re-encrypted by a rotation and scrubbed of a removed connection's credential. A backup carries the vault, its envelope and its blobs, not `sync/`, so no backup holds it; a rotation also re-wraps and re-addresses the attachment key material inside it |
| `sync/rebase-*` | a rebase's working files: the rebuilt vault, the new base image, trial copies, their SQLite side files and runner-lock sidecars. Each is a full copy of the vault under the current DEK, so none outlives its rebase: the swap, an abandoned rebase, a rotation's prepare and every open remove them. The scratch vault of a key-changing epoch's snapshot export (`sync/rebase-cutover.db`, C.8 "Publishing a snapshot") has the same prefix: the export removes it whatever its outcome, and nothing removes it while that export is running |

While a rotation runs, SQLite can leave `-wal`, `-shm` and `-journal` side files
beside `vault.db.rekey-new`, and the hard-link probe leaves a transient
`blobs/rekey-probe.tmp`. Rolling back an unfinished rotation removes the copy,
its side files, the probe and the new envelope. `vault.db.rekey-old` is only
renamed into place and later removed; SQLite never opens it. This table lists
the principal files, not every transient name.

A rotation journal present at startup is finished (`committed`) or undone
(`preparing`, `prepared`) before the vault is classified; contradictory files
are reported as needing recovery and nothing is deleted
([ADR 0083](../adr/0083-vault-key-rotation.md) §4). Vault deletion removes every
name in this file family, including the rotation side-file names.

A rebase-swap journal present at startup is finished (`committed`) or undone (`preparing`,
`prepared`) before the vault is classified, under the vault lease, by the recovery that also runs
the rotation's. Before the commit point the live vault's data is unchanged; only its `sync_base` row
says `Rebasing`, which the next open turns back into `Ready` when `sync/base.db` still matches the
recorded digest (and into `NoBase` when it does not). After the commit point recovery finishes the
rename sequence: the live vault becomes `sync/pre-rebase.db`, the rebuilt vault becomes `vault.db`,
the new base image becomes `sync/base.db`, the rebase's working files are removed, and the journal
goes last. The rotation journal and the rebase journal are mutually exclusive: if both are present
neither recovery runs, nothing is moved or deleted, and the open fails with a typed error
(`ConflictingJournals`). `Kernel::unlock_vault`, called directly without the vault controller that
runs recovery, refuses a rebase journal alone with `RebaseInProgress`. A rotation does not prepare
while a rebase journal exists. The journal names two files under `sync/`, the rebuilt vault and the
new base image, and each is a rename source: both must be plain `sync/rebase-*` files, or the
journal is a contradiction and nothing is moved; the rename targets (`vault.db`, `sync/base.db`,
`sync/pre-rebase.db`) are fixed. Any housekeeping of `sync/` temporary files leaves `sync/snapshots/`
alone. Vault deletion removes every rebase name: the journal beside `vault.db`, and `sync/` with the
rest.

### Envelope byte layout (v1)

`crates/vault-crypto/src/envelope.rs` is the encoder/parser. Integers are
unsigned, big-endian; lengths count bytes. The fields are contiguous with no
padding or trailing bytes:

| Order | Field | Width |
| --- | --- | --- |
| 1 | ASCII magic `PCFOVLT` | 7 bytes |
| 2 | envelope format version `1` | u16 |
| 3 | KDF algorithm ID `1` = Argon2id | u8 |
| 4 | Argon2 memory KiB, time cost, parallelism, parameter-shape version | four u32 values |
| 5 | per-vault salt | 16 bytes |
| 6 | AES-256-GCM DEK-wrap nonce | 12 bytes |
| 7 | wrapped-DEK ciphertext length, then ciphertext including GCM tag | u32 + that many bytes |

There is no separate AAD in the current DEK-wrap call. Each wrap samples a
fresh random 96-bit nonce. Unknown envelope versions, algorithm IDs, malformed
lengths, and trailing bytes are rejected rather than guessed. An envelope
layout change requires a new envelope version and a new test vector; merely
changing Argon2 *values* stored in existing fields does not.

The deterministic **serialization-only** vector below uses a synthetic
three-byte wrapped ciphertext, so it is not a decryptable vault or a crypto
known-answer test. It pins field order and widths. Salt is sixteen `00` bytes;
nonce is twelve `11` bytes; memory is 65,536 KiB, time 3, parallelism 1,
parameter version 1, and ciphertext is `aa bb cc`.

<!-- vault-format: envelope-v1-vector=5043464f564c54000101000100000000000300000001000000010000000000000000000000000000000011111111111111111111111100000003aabbcc -->

## SQLCipher schema and migrations

The current fully migrated schema is the version pinned by the `schema-version`
marker above. The ordered migrations
in `crates/db-worker/src/migrations.rs` start from a consolidated v1 baseline;
subsequent versions are actual forward changes. `DbWorker::open` applies them
before exposing a usable worker. Each migration runs transactionally, records
its SQL content hash in `schema_migrations`, and advances SQLite
`PRAGMA user_version`. `vault_metadata.schema_version` advances on older
vaults; it is not lowered when a stored value is newer.

**Opening an existing vault fails closed on a layout this build does not
know** (`personal-cfo-g3m.4`). Before any writable setup, migration or unlock
side effect, the app inspects three independent version witnesses read-only:
SQLite `PRAGMA user_version`, the versions recorded in `schema_migrations`, and
`vault_metadata.schema_version`. If the highest of them exceeds the schema this
build knows, the open is refused with a typed newer-schema error carrying only
the observed and supported numbers. A missing or unreadable witness, a recorded
version this build has no migration for, a recorded migration hash that differs
from this build's, or a non-contiguous applied set is refused as an unsupported
layout. The inspection runs again on the writer handle after the file identity
(device and inode) is re-checked, with the runner lock held throughout. A
missing witness never hides newer evidence in another. An older build therefore
refuses a newer vault; it does not open it and does not stamp the schema
version downward.
The migration tests require contiguous versions, reversible post-baseline
migrations, and upgrade/rollback behavior; the table-class test compares the
freshly migrated `sqlite_master` set and selected `PRAGMA table_info` fields
to the manifest. A new migration bumps the schema pin above and requires
review of this document and the manifest; a migration must not silently
reinterpret an old column.

The [CLASS-0 manifest](../../crates/db-worker/table_classes.toml) names each
table, its owning bead, and its class. Class 1 holds canonical user intent;
1b holds document/import artifacts; 2 is rebuildable derived state; 3 is
device-local operational state; 4 is not yet assigned a final Sync route.
These are **Sync planning classifications**, not a claim that every class-1
table is already synced or that class-4 user data may be silently omitted from
a future portable export. `attachments` and `attachment_links` are class 1
since spec-version 57; the manifest splits their user metadata from local blob keys,
storage IDs, and paths. Settings are `device.*` (never exported) and `user.*`; the five household
preferences `user.<name>` travel in a portable export (schema version 64 renamed the former
unprefixed names).

### Canonical state and audit history

The vault is a hybrid model: normalized domain tables are current financial
truth, and `operation_log` records successful command history in the same
SQLCipher transaction ([ADR 0011](../adr/0011-hybrid-ledger-operation-log.md)).
`audit_events` is a separate append-only security/event table. The current
operation-log schema and implementation, not ADR 0011's early illustrative
column sketch, govern stored fields. In particular,
[ADR 0017](../adr/0017-sync-identity-and-clock.md) clarifies that the persisted
`hlc_timestamp` is an advisory per-process monotonic counter, **not** a
distributed hybrid logical clock or Sync ordering authority. Pre-Sync command
history is audit evidence, not a replayable Sync tail. The detailed operation
log/projection lifecycle is separately owned by `personal-cfo-822b` and will
cross-link this authority.

## Encrypted `.pcfobk` backup (not portable logical export)

The app writes backup container **v2** and still reads historical **v1**
([ADR 0024](../adr/0024-encrypted-backup-restore-format.md), Addendum A).
This is an encrypted copy of the existing vault artifacts, not a logical JSON
dump. Because it contains the whole database, it includes device-local secrets
such as stored connector credentials; the portable export and Sync formats
exclude them by construction. Manual and scheduled export run only while the vault is unlocked and do
not request or retain a second password; the original vault password opens
the backup later.

`crates/finance-kernel/src/backup.rs` writes v2 as one file. The plaintext
header, in order, is ASCII `PCFOBK` (6 bytes), `format_version = u16(2)`,
`vault_envelope_len = u32` followed by the v1 envelope bytes, a fresh 16-byte
HKDF salt, a 12-byte wrapped-backup-DEK nonce, a u32 length and wrapped key
ciphertext, a 12-byte payload nonce, then a u64 length and AES-256-GCM payload
ciphertext. All lengths are big-endian. The outer payload contains a
length-framed JSON manifest, a byte-identical envelope copy, the checkpointed
SQLCipher `vault.db`, then a count and framed ciphertext blob entries. The
manifest schema version is **1**; it records app/schema/envelope versions and
SHA-256 checks of each *ciphertext* component. Unknown v2 manifest fields or
versions fail closed. The header envelope must match the authenticated payload
copy byte-for-byte before restore continues.

V2 derives a distinct backup KEK from the unlocked vault DEK via HKDF-SHA256
with the fresh header salt and ASCII info `dohflow-backup-kek-v2`; it wraps a
random backup DEK, which seals the payload with AES-256-GCM. On restore, the
password first unlocks the header vault envelope, then the recovered DEK
derives that backup KEK. Historical v1 instead derives the backup KEK directly
from the supplied password and the v1 header's Argon2id salt/parameters. Both
versions validate KDF parameters before expensive derivation and reject a
wrong password, corrupted ciphertext, or unsupported format. The checked-in
synthetic v1 fixture and v2 round-trip tests keep the read path covered.

Each backup is its own key epoch: it carries the envelope that existed when it
was made, so a later key rotation or password change does not alter an earlier
backup, and opening it needs the password that was current then. Restore
verifies the manifest and all component hashes before installing a
fresh vault; it never overwrites an existing vault. The app's named-vault
restore route preserves the original vault and reports interrupted, unregistered
staging for diagnosis ([recovery guide](../user-guide/recover-a-vault.md)).
The backup currently needs DohFlow's restore implementation. Do **not** claim
that a user can decrypt this backup without a DohFlow binary or recover from a
lost password. The independent recovery tool/procedure for the future portable
logical export is a `personal-cfo-vn91` deliverable and must pass its separate
synthetic no-app recovery test before any such public claim.

## Compatibility and change control

- `spec-version = 2` adds Parts B and C, the planned portable and Sync content
  contract and wire formats, to the shipped formats of Part A.
- `spec-version = 3` tightens C.1.2 (canonical JSON) before any implementation
  shipped it: the integer grammar excludes `-0`, strings exclude U+0000, nesting is at
  most 128 levels, a receiver accepts only the canonical encoding of the value it decodes
  to, and C.14 gains the rejection vectors. New wire sections require a
  spec-version bump and their own reviewed vectors.
- `spec-version = 4` adds C.1.5, the canonical row encoding (declared-kind tags, primary
  key, row and deleted-row digests, and folded children) that the write-set hash of C.4
  and the replay-property hash refer to, with known-answer vectors.
- `spec-version = 5` defines `engine_version` (C.13): what the value means, who writes it
  and when it changes. No wire layout or vector changes; the vectors' `dohflow-0.3.0` stays
  an illustrative value.
- `spec-version = 6` makes two rules explicit before any implementation ships them, with no
  wire layout or vector change: C.4 receiver check 4 refuses a present manifest commitment
  for an empty delta manifest (a second valid encoding of one envelope), and C.13 freezes the
  prefix of every clear header and container so a newer protocol is reported as unsupported,
  not as a corrupt object.
- `spec-version = 7` makes one more rule explicit, with no wire layout or vector change: a
  present `result_ref` in the accepted-envelope record (C.10) is 1 to 64 bytes, because an
  empty one would be a second encoding of an absent one.
- `spec-version = 8` pins the exact key and signature acceptance rules of C.6 (strict Ed25519
  checks stated as checks, a screen for low-order X25519 keys), adds chain rules 8 to 11 (a
  device id is never reused; a revoke never leaves zero authorized members; at most 1,024
  authorized members; no two members share a public key), requires Ed25519 keys and signature
  `R` to lie in the prime-order subgroup (closing mixed-order points), fixes the check order,
  makes a conflicting record a fork only if it would itself have been valid, makes the recipient list canonical
  (ascending by fingerprint, with exact lengths), and requires every cutover and rotation to
  publish a key commitment never used before in the chain. C.14 gains the public membership-chain
  conformance vectors (`docs/architecture/vectors/membership-chain-v1.json`). No existing wire
  layout or vector changes.
- `spec-version = 9` adds the push and producer rules of C.4 (what the service MUST check at the
  door, and that a client MUST run the receiver checks on the exact bytes it uploads), binds the
  receiver-check rule set to `engine_version`, and adds the typed failure
  `AuthenticatedEnvelopeInvalid` to C.11. No wire layout or vector changes.
- `spec-version = 69` (personal-cfo-fvanf, no schema change, `dohflow-engine-9`; provisional: it settles at merge, in merge order with 55 to 68) changes what `CreateAccount` writes for an opening balance. The opening transaction's `occurred_at` is midnight UTC of the household-local calendar date of the command's `issued_at` (ADR 0021; the household timezone is class 1 and is read from the base the command applies on), and the `posting_date` of its two postings is that date. Before this change both came from the `issued_at` instant. The payload, the derived transaction id and every other row the command writes are unchanged. An opening written by an earlier engine stays as it was written: no migration and no command rewrites it. No wire layout, vector or schema change. The lost set of `spec-version = 58` moves to `dohflow-engine-10` (provisional).
- `spec-version = 68` (personal-cfo-elciw, spec only; provisional: it settles at merge, in merge order with 55 to 67) records owner Decisions 77 and 78. Part D.2 specifies the stored Sync setting and its lifecycle rules (upgrade, turning on, an interrupted enable, refusal and failure, restore or device change, and carry), B.2 excludes the setting from the portable export and the Sync genesis, and Part E adds the local rule that Sync evidence is saved on the device before it is judged, with Part C unchanged. Nothing is implemented. No schema, wire layout, vector, write-set rule or `engine_version` change.
- `spec-version = 67` (personal-cfo-elciw, schema version 82; provisional: it settles at merge, in merge order with 55 to 66) adds migration 82, the six device-local class-3 relations of Part D.3 (B.2). They start empty on every vault. Original issuers record local import membership and outcomes; no existing row moves and recording does not enable publication. No wire layout, write-set rule, vector or `engine_version` change.
- `spec-version = 66` (personal-cfo-elciw, spec only; provisional: it settles at merge, in merge order with 55 to 65; schema version 82, provisional, for the device-local tables the build adds) adds Part D (private import history: terms, the Sync lifecycle mode contract, the migration 82 schema and recording contract, and retirement), records owner Decision 74 beside Decision 64 in C.9 "Publication and immutability", and qualifies C.9's staging bounds: they refuse a write while Sync is enabled, and while it is off the batch is accepted, marked and named at enable or re-enable. The part cap, canonical split, whole-batch delivery and receiver checks are unchanged. Nothing is implemented; the build updates the version pins and fixtures. No wire layout, format, vector, write-set rule, `engine_version` or current schema change.
- `spec-version = 65` (personal-cfo-elciw, no schema change; provisional: it settles at merge, in merge order with 55 to 64) records owner Decision 64 in C.9 "Publication and immutability": an imported batch is disclosed to other devices only once a finished import has its first durable local record-referencing commit or claim (a transaction added, or a match to an existing transaction confirmed); preview, parsing or an unfinished import shares nothing. The C.9 member-denial-of-service note now names the same point. Progress of later unrelated edits past an import that never qualifies is still to be designed. No wire layout, format, vector, write-set rule, `engine_version` or schema change.
- `spec-version = 64` (personal-cfo-elciw, schema version 81; provisional: it settles at merge, in merge order with 55 to 63, and `spec-version = 58` names schema version 81 provisionally too, so whichever merges second renumbers) adds the device-local class-3 table `sync_epoch_map` (B.2), the durable home of the per-position record map of C.6 freshness rule 5 after the genesis row. The table starts empty on every vault and no existing row moves. No host calls the code that reads or extends it yet. No wire layout, write-set rule, vector or `engine_version` change, and no change to any check or rollback claim of C.6.
- `spec-version = 63` (personal-cfo-elciw, no schema change; provisional: it settles at merge, in merge order with 55 to 62) amends C.6 freshness rule 5: a device may fetch the membership chain and the epoch chain again in every Sync cycle instead of persisting them, on four conditions. (a) It verifies both chains again in full, from the genesis it has accepted and with every check of C.6, before it seals, opens or installs anything in that cycle. (b) Rule 4 is applied first to every record it is shown, whether or not the fetch completes: a second genesis record signed by the accepted founding device, or a different record in the place of one the device holds or its witness mark names in a chain that verifies up to that place, is the fork of rule 4. (c) A fetched chain is used only if it holds every epoch record of the device's per-position record map and the two records the mark names, and the mark is raised before a newly verified state is used; a chain that only ends earlier is the older view of the "Residual" and is fetched again. (d) The per-position record map stays persisted under the witness and is judged by rule 5's table as before, by what the device holds and whatever the service shows: a lost or older map is still `StateRolledBack`. Unchanged: every check of C.6, rules 1 to 4, the witness and its birth mark, `StateRolledBack` for restored state, and every sentence rule 5 held before. No wire layout, vector, write-set rule, schema or `engine_version` change.
- `spec-version = 62` (personal-cfo-d0utf, no schema change; provisional: it settles at merge) binds the receiver-local attachment fields of the base that the genesis-gap arming places to this device's blobs (C.8 "Arming after the export"), and adds the refusal `BlobUnreadable`. A base placed before this change could hold a row that decrypts no file on the device. No wire layout, write-set rule, vector, `engine_version` or schema changes.
- `spec-version = 61` (personal-cfo-bxsbz.7; provisional, it settles at merge) specifies the rebase
  swap's on-disk surface: the journal and its crash-safe rename sequence, the `sync/rebase-*` working
  files, the `sync/pre-rebase.db` lifecycle, the `Rebasing` record's recovery, and the rule that a
  rotation and a rebase swap never overlap. It also records that a rotation re-wraps and re-addresses
  the attachment key material inside both Sync images, so a rebase that follows a rotation restores
  readable attachment rows. No wire layout, write-set rule, vector, `engine_version` or schema change.
- `spec-version = 60` (personal-cfo-elciw, no schema change; provisional: it settles at merge, in merge order with 55 to 59) moves the counter reservation of C.4 "Push and producer rules" from the op-log transaction to the seal (ADR 0074 Addendum N). Step (1) is the local apply and the op-log commit alone; step (2) reserves the next counter of the sealing context (the register advance committed, then the witness advanced, both before encrypting) and seals with it. The advance is a transaction of its own, an unsealed outbox entry holds no counter, the local apply touches neither the counter register nor the witness's counter entries, and a re-seal always reserves again. Unchanged: the advance is durable before any encryption, the register and witness comparison, the burn on a crash or a changed retry, the exact-byte retransmission, the cap, and every byte on the wire. No wire layout, vector, write-set rule, schema or `engine_version` change.
- `spec-version = 59` (personal-cfo-1cltt.6, slice C1, no schema change; provisional: it settles at merge, in merge order with 55 to 58) specifies the id of the snapshot that starts a key-changing epoch (C.8 "A key-changing snapshot's id"): the first 16 bytes of `SHA-256("dohflow/key-changing-snapshot-id/v1" ‖ epoch_record_id)` with the version and variant bits set, a label of its own, never the genesis's. A publish of such a snapshot under any other id is refused before sealing. It adds one case to the C.14 sample set, `key_changing_snapshot_id`. The genesis snapshot id, its label and its vector are unchanged. No wire layout, write-set rule, `engine_version` or schema change.
- `spec-version = 58` (personal-cfo-1cltt.6, slice A, spec only; provisional: it settles at merge, in merge order with 55 to 57; `dohflow-engine-10`, schema version 81, provisional, for the table and the nullable receiver-local `attachments` columns the build slice adds) specifies **the lost set** of a key-changing epoch (ADR 0074 Addendum M, provisional letter). A cutover (`reason 2`) or a forced rotation (`reason 4`) may, after the owner's explicit confirmation naming each one, record an attachment whose bytes are gone from the service and from the sealing device as **lost**: the mark travels sealed inside the epoch's snapshot as one more required member of its manifest (`lost_attachments`, C.8), is cumulative and carried forward by every later snapshot, is recorded by every member at the epoch position into a device-derived class-3 table (`sync_lost_attachments`, B.2 row and migration in the build slice), and removes the attachment from the closure, so stage 9 of C.4 and the snapshot's closure check judge the references **minus** the lost set (C.9). It adds no command, no class-1 column and no write-set rule, and no logical attachment id reaches the service. The manifest gains a member, which is an engine change under C.13 and moves the engine to `dohflow-engine-10`. `format_version` stays `1` because no build that publishes a snapshot has shipped (v0.4.1 has no Sync, and `enable_sync` has no non-test caller at `f77dcee6`), as field 18 did; the build slice updates the `snapshot.rs`, sync-core void-vector and vault-crypto `sync_snapshot` fixtures and lists the vectors that move, and tests that a manifest missing the member, or with a bad entry, is refused.
- `spec-version = 57` (personal-cfo-5ymg8.6 slice B, schema version 80, `dohflow-engine-8`; provisional: it settles at merge) makes **`attachments` and `attachment_links` class 1** and adds three version 1 commands (ADR 0074 Addendum L, ADR 0073 Addendum P). **`CreateAttachment { attachment_id, original_filename, mime_type, size_bytes }`** carries the id the origin minted and the logical fields; the storage id, the wrapped content key and the nonces are receiver-local and never in the payload. Apply reads them from this device's staging (`attachment_staging` for an attachment it imported, `sync_artifacts` for a peer's, keyed by the artifact) and inserts the row with `created_at` = the command's `issued_at`. A row with this id and the same fields (name, media type, size; never the storage id) is a redelivery and a no-op; a row with other fields, or staged bytes whose size or media type are not the payload's, is a deterministic `PayloadInvalid`; no staging and no row is `DbError::ArtifactMissing`, an infrastructure-side failure that a replica retries and a rebase retries and that is never queued or void-named. **`LinkAttachment { attachment_id, entity_kind, entity_id }`** is set-like (a link already there is a no-op) and counts the link in `ref_count`; the entity kind must be an attachable one (`transaction` today, a deliberate engine-version change to extend), the attachment and the entity must exist (`ReferenceMissing`). **`UnlinkAttachment { attachment_id, entity_kind, entity_id }`** removes the link, and the last link going deletes the `attachments` row (the crypto-shred); a link that is not there is a no-op. **The staging** is class 3 (`attachment_staging`, migration 80, a `CREATE TABLE` that writes no row, so no armed-vault refusal; in neither format): on a vault with a `sync_base` row, or with a `sync_genesis` row in `Persisted`, `Installed` or `Published`, apply keeps it with `create_applied = 1` because a rebase or the replay of the genesis gap replays the Create, a push seals the artifact from it after the document may have been removed, and a pulled re-apply over a lagging base must find it again; advancing the base clears the rows the new base includes, and a genesis that ends in `VaultKnown` or `GenesisResumeLost` clears them with its transition. On a vault with neither apply deletes it in the same transaction. A rebase carries the staging into the scratch vault before the pulled envelopes apply. A key rotation re-wraps and re-addresses it, and the blob sweep counts it as a name. **`CreateAttachment` references its artifact** (`PayloadRef::Attachment`), so the delta carries the bytes ahead of the Create; a link and an unlink reference none. The engine moves to `dohflow-engine-8` (C.13): a replica of engine 7 does not know the commands. The payload schema version stays 1; the 89 existing fixtures are byte-identical and three files were added.
- `spec-version = 56` (personal-cfo-5ymg8.6 slice A, no schema change, `dohflow-engine-7`; provisional: it settles at merge, and 55 is claimed by another change) corrects two classes in the inventory (ADR 0074 Addendum K). `change_journal_entries` moves from 1 to 3: the only stored Money Inbox item is the staging-backed imported one, so a snooze or dismiss hides nothing on another device. It leaves the Sync and genesis inventory and both formats. The installer asks for exactly this build's tables (`UnknownTable` and `MissingTable` are deterministic refusals), so a snapshot written before this version, which carries `change_journal_entries` and `manual_entry_links`, is not installable; that costs nothing, because no release has Sync (a snapshot exists only in tests and development vaults). `SnoozeInboxItem` and `DismissInboxItem` are retired (ADR 0073 Addendum O): decodable, replayed as before, produced by nothing, with the soft actions as worker methods. `manual_entry_links` moves from 4 to 2: it is rebuilt from the manual entries and the ledger and stores no user decision, so it is derived and never shipped (as `recurring_event_instances`, spec-version 23). No wire layout, vector or payload change. The write set of the two retired variants no longer holds a journal row, so the engine moves to `dohflow-engine-7` (C.13). Their payload schema version stays 1.
- `spec-version = 55` (personal-cfo-1cltt.6, C3, schema version 79; provisional: it settles at merge) adds the device-local class-3 table `sync_cutover_artifacts` (B.2), the `sync_artifacts.origin` column (`produced` or `received`; a receiver now records the transport plaintext digest and `logical_metadata` at materialization, and the cutover judges a local copy by that digest, never by sealing it under `K_e`) and the C.9 rule they carry: the e+1 artifacts of one cutover or forced-rotation attempt are recorded under the commitment of that attempt's fresh `K_{e+1}`, promoted into `sync_artifacts` on install, and deleted when the attempt is discarded. No wire layout, write-set rule, `engine_version` or vector changes.
- `spec-version = 54` (personal-cfo-0g528.3, S3c part 1, no schema change, `dohflow-engine-6`; provisional: it settles at merge, and 53 is claimed by another change) adds five version 1 commands over **the restore question** of a re-uploaded file whose committed rows are all voided (ADR 0074 Addendum J items 5 and 9), and one more OPTIONAL payload member of `CommitImportedTransaction`, `authorization` (absent when `None`, so every payload written before it is byte for byte unchanged and decodes; the five new fixtures are new files and the 84 existing ones are byte-identical). **The question** is one `import_dispositions` row per file (`kind = 'restore_question'`): its `subject_id` is the question id, a content id (tag `import.restore-question`) of the file's decoded 32-byte fingerprint, and its `disposition_id` is the content id (tag `import.disposition`) of the question id and `restore_question`, so every replica names the same row. **`RaiseRestoreQuestion { file_fingerprint }`** carries the fingerprint only; apply derives the id, acts only when the file has file identities and none points at an active transaction, and not while an interim active copy (below) stands, and not while the question is resolved `import_anyway` and no transaction, active or voided, was created from a record of the claimed batch (a claim closes the question everywhere, so a raise between a won claim and its rows does not undo it), and computes the generation itself: no row, insert `pending` at 1; pending, nothing (a re-upload does not raise the generation); resolved, `pending` at the stored generation plus 1 with `outcome`, `claimed_source_batch_id` and `decided_at` cleared. **`ConfirmRestore { question_id, file_fingerprint, generation }`, `DismissRestore { question_id, generation }` and `ClaimImportAnyway { question_id, generation, source_record_id }`** act only when the question is pending at exactly the carried generation and are otherwise a no-op, so two answers from two devices settle as whichever applies first; a malformed fingerprint, a generation of 0, a question id that is not the file's derived id (apply recomputes it), or a claim whose record is in no file batch or whose batch carries another file's fingerprint is a deterministic `PayloadInvalid`. A command that loses its race stays in the operation log with its question id and generation (it is an applied no-op), which is what a later "answered on another device" state reads. A confirm carries the fingerprint because the question row names no file; the claim carries a record (class 1b) so the artifact closure delivers the batch ahead of it, and apply derives the batch from the record. A **confirm** commits, for each of the file's voided identities in ordinal order, a fresh copy of its transaction (id: a content id, tag `import.restore-copy`, of the decoded fingerprint, the ordinal and the generation, the last two as big-endian 64-bit integers): the postings, the details (memo, counterparty, note, date), the categorization **with its real source and confidence**, the review state, the tags, the split lines (ids: content ids, tag `import.restore-split`, of the copy id and the original line id) with their tags, and a `created_from` link to the original's source record; it points the identity at the copy with the snapshot the copy's own rows give (its user posting and the UTC day of its instant, the derivation of a commit) and resolves the question `restored`. The originals stay voided and the ledger stays append-only. **Attachment links and obligation confirmations do not come back** (attachments are another class; a confirmation is a person's action a copy would double-count). A **dismiss** resolves `dismissed`. A **claim** resolves `import_anyway` and stores the claimant's batch as `claimed_source_batch_id` (and in `detail`); its audit event has the constant type `import.restore_claimed`, whose `command_id` joins to the logged claim and so to its record and batch. **The row gate:** a `CommitImportedTransaction` whose file identity exists and points at a voided transaction commits as an ordinary commit and **replaces** the identity's transaction and snapshot only when its `authorization` names the file's question and the one question row says `resolved`, `import_anyway`, at the authorization's generation, with this row's own batch as the claimed one (it reads `status`, `outcome`, `generation` and `claimed_source_batch_id`, never `detail`); otherwise it is the no-op of spec-version 52; an identity whose ordinal the claimed batch lacks stays on its voided row. **`RepointImportIdentities { file_fingerprint }`** settles the interim a vault holds if it re-imported a voided file silently before the question existed (the identities point at the voided originals while the rows are active under another batch): each such identity is pointed at the active transaction at `content('txn.import', (batch, ordinal))` created from a record of a batch of the same fingerprint (the lowest ledger id across batches), with that transaction's snapshot; it checks every condition itself and is idempotent. **One committed decision per identity:** a restore's copy, a claimed row and a repoint each take `identity_id` off the identity's previous `committed` decision (which keeps its transaction) and put it on the new transaction's, so at any time exactly one `committed` decision carries a given `identity_id`. The engine moves to `dohflow-engine-6` (C.13): a replica of engine 5 does not know the commands or the member. The payload schema version stays 1.
- `spec-version = 53` (personal-cfo-5vto5; provisional: it settles at merge) moves the engine markers to SQLCipher 4.20.0 community / SQLite 3.54.1, the engine that carries SQLite's fix for RUSTSEC-2026-0459 (a `-wal` whose page size differs from the database's no longer leaves uninitialized page-cache memory in a page read). No vault, envelope, backup, wire layout, write-set rule, vector, `engine_version` or schema change: every vault and backup package the 4.14.0 engine wrote opens unchanged, shown by the frozen corpus in `crates/finance-kernel/tests/fixtures/sqlcipher-4.14.0.json`.
- `spec-version = 52` (personal-cfo-0g528.3, S3b part 3a, no schema change, `dohflow-engine-5`; provisional: it settles at merge) gives `CommitImportedTransaction` an OPTIONAL payload member `identity` (the cross-device identity the row claims: its derived id and its components, externally tagged `provider` or `file`; absent when the row has none, so every payload written before it is byte for byte unchanged and decodes). **Apply decides a claimed row by what `import_identities` holds** (ADR 0074 Addendum J item 3): it recomputes the id from the components (ADR 0013-A section 9 or 12) and refuses a mismatch, binds the components to the row (a provider row's connection is its batch's `connector_connection_id`, its transaction id its record's `external_id`, its account key the record's own, and its ledger id the derived id; a file row's fingerprint is its batch's and its ledger id the id of the batch and ordinal), looks the identity up by identity (never by ledger id), and computes the comparison snapshot itself, so a payload cannot forge one. No identity row: the commit proceeds, the identity is recorded with its snapshot and the committed decision names it. Equal: a no-op, one `merged` decision (its id a content id of the identity and `merged`) and an audit line. Differing: nothing is committed, and one pending `provider_revision` or `file_row_conflict` disposition is recorded or its `detail` (the names of the fields that differ) updated, never surfaced. The identity's transaction voided: a no-op. Every refusal is a deterministic `PayloadInvalid`. The engine moves to `dohflow-engine-5` (C.13): a replica of engine 4 would commit the row without the identity. The payload schema version stays 1.
- `spec-version = 51` (personal-cfo-0g528.3, S3b part 2, schema version 78, `dohflow-engine-4`; provisional: it settles at merge) makes `dedupe_decisions` a class-1 table keyed to what a decision is about (B.2): it gains `identity_id` and `transaction_id`, and loses `staged_transaction_id` and the `flagged` decision, which becomes two class-3 columns on the staged row (`flag_reason`, `flag_matched_transaction_id`; they are in neither format). `CommitImportedTransaction` (and the retired `CommitStaged`'s replay) write a committed decision with its `transaction_id`; a replayed `CommitStaged` writes a flag on the staged row and no flagged or skipped decision, and the skip of a staged row writes none either, until `personal-cfo-5ymg8.6` makes it a command. Migration 78 converts the rows (a decision it cannot key stays, with NULL keys, and is counted) and, like 77, **refuses, atomically and before it writes anything, on a vault that holds a `sync_base` or a `sync_genesis` row**; it is a row-writing migration, so a replica refuses a snapshot below it (C.8). The write set of those three variants changes, so the engine moves to `dohflow-engine-4` (C.13).
- `spec-version = 50` (personal-cfo-0g528.3, S3b part 1, schema version 77; provisional: it settles at merge) adds the two class-1 tables of ADR 0074 Addendum J (B.2 `import_identities`, `import_dispositions`): the cross-device identity of a committed import row, with the snapshot a later commit of it is compared against, and the decisions about an identity or a file. Both are in both formats and carry no class-3 reference. The migration **refuses, atomically and before it writes anything, on a vault that holds a `sync_base` or a `sync_genesis` row**, because it backfills identities for what the vault imported before, and a write to class-1 rows outside a command is in no log row and no envelope; a vault that never enabled Sync backfills, and a later genesis carries the rows to every replica. A replica **refuses a snapshot below that migration** (C.8). No wire layout, write-set rule, vector or `engine_version` change; the tables stay empty of new rows until the commit rule of a later part.
- `spec-version = 49` (personal-cfo-0g528.2, AC9, schema version 76; provisional: it settles at merge) lets two attachments share one blob. The same bytes attached on two devices are two attachment ids (ADR 0013's random ids stand), and on a receiver they have one `StorageId_B`, so `attachments.storage_id` stops being unique and a blob is owned by the **set** of `attachments` rows and staged mappings that name it: written once, never overwritten, removed only with the last name, and by one rule everywhere a blob is removed. C.9 now says what a receiver does when a blob under the name is already held (check it, reuse it, stage a copy of the holder's crypto fields), the lookup of an attachment by its bytes returns the lowest id, and a rotation renames a shared blob once. A local fault replaces the refusal: a held blob that does not decrypt to the bytes, or is missing, is never a stage-9(b) verdict. No wire layout, write-set rule, vector or `engine_version` change.
- `spec-version = 48` (personal-cfo-1cltt.7, slice D2; provisional: it settles at merge) changes the C.8 "Replica bootstrap" install normatively for a snapshot that carries a class-1b closure: the installer's single transaction becomes a build in which the closure is fetched, verified and materialized before the vault exists (a verified part waiting for its siblings is spooled as ciphertext), the `attachments` rows are created from the snapshot's row and the staged crypto, foreign keys are checked over the whole database at the end, and the re-export proof moves after the materialization; a failure is deterministic, transient or local. No wire layout, write-set rule, vector, `engine_version` or schema change.
- `spec-version = 47` (personal-cfo-1cltt.7, slice D1, schema version 75; provisional: it settles at merge) adds the SQLite home of the live closure (B.2 `sync_live_closure`, C.9): derived, class 3, excluded from both formats, written only where the vault's class-1 state equals its accepted state (an accepted envelope's apply; the push path, which brings the table to the accepted head in the transaction that empties the outbox, because an own envelope is not applied when its push is accepted; the seed at bootstrap; the rebuild at a key epoch), never by a local command or a local-command replay. No wire layout, write-set rule, vector or `engine_version` change.
- `spec-version = 46` (personal-cfo-1cltt.7, slice C, schema version 74; provisional: it settles at merge) **fixes the plaintext under an artifact's address** (planning ruling 2026-11-13 on a review of the genesis closure). C.3 addressed an attachment by its bytes alone while C.9 seals the attachment's id into its plaintext, so a shred followed by a re-import of the same bytes put a second, different plaintext under one address's key and zero nonce. (1) **An attachment's first id names its logical id**: `HMAC-SHA256(Expand(K_e, label "dohflow/sync-attachment-address/v1" ‖ uuid vault_id), storage_id_raw ‖ uuid attachment_id)`; a source batch part keeps the bytes-only address; re-addressing at a key-changing epoch is unchanged; only the producer computes a first id, so no receiver, decoder or engine rule changes. Vectors `attachment_artifact_id_epoch1` and `attachment_artifact_id_epoch1_other_id` are new; every existing vector is unchanged. (2) C.9's fixed-plaintext rule is stated as a producer procedure: at an artifact's first seal in an epoch, **before** the put, the producer records the SHA-256 of the complete transport plaintext and the `logical_metadata` bytes in its `sync_artifacts` row (two nullable device-local columns, `transport_plaintext_sha256` and `logical_metadata`; a producer's row writes both, a receiver's leaves them NULL), finds the row **by the logical id** on every later seal (never by an address recomputed from a storage id), rebuilds the plaintext from the stored metadata and the blob, and seals with the stored digest as its fixity; a mismatch is `ArtifactDescriptorChanged`, refused before any encryption, for batch parts as for attachments. (3) A resume of a genesis that names a saved closure asks the service which of its artifacts it holds, verifies each present one against the recorded `ciphertext_sha256`, and puts again only the missing ones. No wire layout, write-set rule, `engine_version` or existing vector change.
- `spec-version = 45` (personal-cfo-1cltt.7, slice B; provisional: it settles at merge) replaces the sentence of C.9 "Bounds by object type" that said a client refuses a closure above the service's advertised maximum until the service accepts a closure sidecar of that size: a closure of more than 4096 ids is staged with `stageSnapshotClosure` and the request carries an empty list (sync-service-protocol 4.14), and a bootstrap reads a closure back with `getSnapshotClosure` and checks its commitment itself. No wire layout, write-set rule, vector, engine_version or schema change.
- `spec-version = 44` (personal-cfo-1cltt.8; provisional: it settles at merge): a replica derives its class-2 state from the class-1 rows it installed, before the base is captured; every cursor and watermark is in the device's own op_seq space; transaction lists order by the sort key, then the creating command id, then the transaction id, then the account id. No wire layout, write-set rule, vector, engine_version or schema change.
- `spec-version = 43` (personal-cfo-1cltt.5, slice C, schema version 73; provisional: it settles at merge) records, in the device-local `sync_genesis` row, **which snapshot the genesis was and the SHA-256 of the container this device sent for it** (`genesis_snapshot_id` and `genesis_container_sha256`), and adds the device-local `operation_log.issued_at` (the instant a command was issued, Unix microseconds, written by `apply` on every row, Sync on or off; NULL before the column), which the genesis-gap replay reads because a command taken before Sync was armed has no outbox row to hold it. The identity columns are written in the transaction that records the genesis as `Published` and before the saved container is dropped (C.8 "The genesis snapshot's id and a resume"): the saved container is the only other place either lives. A bootstrap that reconciles the genesis gap fetches the genesis snapshot and checks it against these, so it never trusts the service's copy of what this device published. A row recorded by an earlier build has neither (NULL). No wire layout, write-set rule, vector or `engine_version` change.
- `spec-version = 41` (personal-cfo-bxsbz.5, schema version 72) lets a `Bound` `sync_outbox` row carry no
  result. The accepted-envelope record (C.10) already allows an accepted command with no `result_ref`
  and says a present one is 1 to 64 bytes, because an empty one would be a second encoding of an absent
  one; migration 66 had required the column non-null on a `Bound` row. The `Bound` arm of the table's
  check is now `bound_seq IS NOT NULL AND (result_ref IS NULL OR length(result_ref) BETWEEN 1 AND 64)`;
  `Pending` and `Approved` still require NULL. The table is rebuilt in the migration transaction, and
  the down migration fails closed rather than inventing a result. No wire layout, write-set rule,
  vector or `engine_version` changes.
- `spec-version = 40` (personal-cfo-0g528.2, part S2c part 2, first commit: the spec before any code; provisional, it settles at merge)
  closes the cases in which one member, alone, could stop every replica at a position, and settles
  what a receiver may judge. (1) **The ciphertext binding (T5).** A new header field 18,
  `artifact_binding_commitment`, for both object types, commits to the `ciphertext_sha256` of every
  artifact of field 17's list in that list's order (C.3); the delta manifest and `manifest.json` carry
  the pairs inside the encrypted plaintext, and the sidecar the service stores stays ids only, so its
  bounds stand. Stage 9 now splits by what the bytes are: bytes that do not hash to the bound value are
  not determinable (9(a)); bytes that do, and fail the AEAD or the descriptor, are the producer's fault
  (9(b)), so a malicious member cannot make "not determinable" permanent, and C.9's collusion residual
  is closed. A producer binds only a hash it verified when it published or fetched. (2) **The batch
  rules (T1, T2, T4).** A batch is valid only as its canonical split; a source record id held by two
  batches of the delta, or by a delta batch and a different live batch, is a mismatch; and the
  materializer judges against the live closure at the preceding position, never against which rows are
  present. (3) **T3.** Materialization fails only for a device-local reason; every deterministic defect
  is a 9(b) verdict first. (4) C.11 rewords `ArtifactClosureMismatch` and adds the service's
  `ArtifactBindingMismatch`. The header grows by 33 bytes, and an envelope's delta manifest item
  doubles from 32 to 64 bytes, so the protocol's `max_envelope_container_bytes` rises by
  33 + 4096 × 32 to 17040163, and `max_snapshot_container_bytes` (section 7.1) by 33 to 1073742137 (the
  snapshot's plaintext bound is unchanged). (5) **The device-local mapping (B.2 `sync_artifacts`,
  schema version 70, provisional: it moves if another migration lands first).**
  A class-3 table holds the mapping from `sync_artifact_id_e` to the local identity with the hash this
  device verified, and, for a received attachment, the pre-apply staging of the receiver-local crypto
  fields, which the attach command's `apply` consumes and clears in its own transaction, so no
  second long-lived copy of key material exists. (6) **The device-local notice (B.2 `sync_notices`,
  schema version 71, provisional like 70).** A class-3 table holds the notice that an import in
  progress on this device was discarded because a received batch replaced its rows (C.9), so the user
  is told and the import is run again. The C.4 header vectors change and binding vectors are added **with the code that implements this**; the
  engine moves to `dohflow-engine-3` (C.13). The service's check is `personal-cfo-v98vd` AC31. `envelope-version` stays `1`: this is a pre-release amendment of the header and the
  plaintext, and no object of the old shape exists in any release. The spec landed first; the code that implements it follows in the same PR stack (the header field and the closure and receive stages, the device-local mapping at schema version 70, and the engine pin).
- `spec-version = 39` (personal-cfo-1cltt.5, schema version 69) adds the SQLite home of the void
  ledger and of a replica's applied cursor: the class-3 tables `sync_voids` and `sync_position`
  (inventory rows, both excluded from both formats), and states how a replica is born from a
  snapshot (C.8 "Replica bootstrap"): the snapshot's rows are written into a new, unseeded vault
  that carries the origin's `vault_id` and creation time, the recorded voids are seeded into the
  ledger as `seeded` entries (never inputs to a fork check, so one member's snapshot cannot halt
  every replica built from it), and the replica becomes the vault only when all of it, base image
  included, is on disk. A snapshot is a valid root only if it is of this build's `engine_version`,
  is not rooted inside a held void's range, and records no void at or above its root. No wire
  layout, write-set rule, vector or `engine_version` change.
- `spec-version = 36` (personal-cfo-1cltt.4, part C) states how the genesis snapshot is named and
  resumed (C.8 "The genesis snapshot's id and a resume": a derived id, the saved container is what
  a resume sends, a fresh container is sent only when the service does not hold the id, the persisted
  genesis is the authority, a vault that has synced before never mints one, and a vault that changed after the export is `EnabledWithLocalChanges`, never `Enabled`). One vector
  (`genesis_snapshot_id`). No wire layout, write-set rule, `engine_version` or schema change.
- `spec-version = 35` (personal-cfo-1cltt.4, part B) states how a snapshot is published and where
  its plaintext is read from (C.8 "Publishing a snapshot": a genesis by `installEpoch`, a later
  snapshot by `publishSnapshot`, the live vault only for a genesis, no publish while halted or
  stopped, a refused stage while enabling is not read as the vault being known) and the lifecycle
  of the saved sealed snapshot file (C.4 "Saved sealed snapshot"). No wire layout, write-set rule,
  vector or `engine_version` change, and no schema change.
- `spec-version = 34` (personal-cfo-1cltt.4, schema version 68) adds the SQLite home of the counter
  register and of the genesis a device mints at sync-enable: the class-3 tables
  `sync_counter_register`, `sync_saved_snapshot` and `sync_genesis` (inventory rows, all excluded from
  both formats), and states the birth rules the register and the verified state already follow:
  C.4 ("Counter register and nonce state") says a register entry is never 0 and what a missing
  entry, a missing witness or a witness of exactly 0 means, and C.6 freshness rule 5 says how the
  verified state is born (a birth mark in the witness before the first persist) and how each
  combination of persisted state and witness is judged. `sync_genesis.state` moves only forward
  (`Persisted`, `Installed`, `Published`) and has two terminal states: `VaultKnown` (the service
  refused the genesis because the vault already exists; the device bootstraps as a replica) and
  `GenesisResumeLost` (an earlier attempt of this genesis reached the service and the container it
  sent is gone, so a fresh export would not be what the service holds). Both are persisted so that
  a restart never retries and never burns a counter on a fresh seal; nothing is published, minted
  or discarded; `GenesisResumeLost` is shown in Sync status with the support path, because the
  vault holds changes the service's snapshot lacks and bootstrapping would drop them. Neither state
  can be left, and `GenesisResumeLost` is entered only from `Persisted` or `Installed`. The row also
  records `export_high_water`, the `operation_log` high-water mark (the largest `op_seq`, `0` for an
  empty log) read in the transaction that exported the genesis snapshot: `NULL` until an export is
  made, replaced by a later export only while nothing has been sealed, and what the enable sequence
  compares the log against once the genesis is published (C.8). No wire,
  write-set, vector or `engine_version` change: the tables are device-local and outside every hash.
- `spec-version = 33` (personal-cfo-bxsbz.4, schema version 67) adds the nullable device-local column
  `sync_outbox.issued_at`: the command's original `issued_at`, in microseconds since the Unix epoch and
  bounded as an envelope's is (C.6), written in the operation-log transaction while Sync is enabled.
  A rebase re-applies an unpushed command under its complete original `CommandMeta`; the ids `apply`
  derives and the `deleted_at` stamps it writes come from `issued_at`, and the envelope's
  immutable-metadata commitment binds it, so a replay under any other value would fork from the
  command's own envelope. A row with no recorded value (written before the column) is refused by
  name. The column is excluded from both formats like the rest of the table. No wire layout,
  write-set rule or vector changes, and no `engine_version` change.
- `spec-version = 32` (personal-cfo-0g528.2, part S2b) settles how class-1b artifacts are addressed,
  grouped and referenced before any code depends on it. (1) C.3: an artifact's first id keeps its
  derivation and its vector, with `storage_id_raw` pinned as the 32 raw bytes of the local address; at a
  key-changing epoch the next id is derived from the previous one (`dohflow/sync-artifact-readdress/v1`),
  so any member of the new epoch can re-address an artifact it did not originate; new vector
  `artifact_id_readdress_epoch2`. (2) C.3, C.4, C.8: a snapshot's full closure is bounded at 2^20 ids; an
  envelope's delta keeps 4096; the commitment's label and bytes are unchanged. (3) C.1.3, C.9: one artifact
  per source batch, carried as ordered immutable parts under a stated per-part bound; kinds 3 and 4 are
  reserved. (4) C.9: the delta is every class-1b artifact the payload references, a receiver
  fetches and verifies all of them, runs stage 9 of C.4's "found invalid" (split by determinism; set
  equality), then materializes them, then applies, so an invalid envelope binds nothing; an
  already-held id may be left unfetched (C.9); one binding per logical artifact per epoch, judged against the
  live closure at the preceding position and never against the local mapping; receiver bounds by
  object type; the seal checks the transport plaintext digest before it encrypts. (5) C.11: `ArtifactRebootstrapRequired` is defined and
  `ArtifactClosureMismatch` is added. No other wire layout and no other vector changes. The service
  protocol's `max_artifact_manifest_ids` (4096) is the bound for an envelope's sidecar and for a status
  request and is unchanged; the bound and the request-body size for a snapshot's closure sidecar are the
  service's to adopt (`personal-cfo-v98vd`).
- `spec-version = 31` (personal-cfo-0g528.2, part S2a) makes the write set cover
  `source_provenance_links`. C.1.5 says the write set is exactly what Sync replicates, and the rows are
  an apply output that travels as genesis rows (spec-version 29), so a replica that bootstraps from a
  genesis and one that applies the tail must agree on them and `apply`'s writes to them must be in the
  write-set hash. The B.2 note says so. The class stays `1b`; `source_batches`, `source_records` and
  `parser_runs` stay artifacts. The engine moves to `dohflow-engine-2` (C.13): an envelope that creates a
  link now has one more row in its write set. No wire layout and no vector of C.3 to C.10 changes.
- `spec-version = 30` (personal-cfo-bxsbz.1, schema version 66) adds the device-local Sync state:
  the class-3 tables `sync_base`, `sync_outbox` and `outbox_queue` (inventory rows, all excluded
  from both formats) and two nullable `operation_log` columns, `applied_base_seq` (the server seq
  of the base the row was applied on; for a re-applied local row, the new base's seq) and
  `rebased_from` (the `op_seq` the row replaced when re-applied in a rebase, otherwise null). Like
  `created_at` they are device-local: outside the write set, and excluded from every cross-replica
  and snapshot comparison. No wire layout, write-set rule or vector changes; the append-only
  triggers are unchanged.
- `spec-version = 29` (personal-cfo-1cltt.1) specifies the snapshot's manifest and the logical class-1 export it
  carries (C.8). The manifest gains the voided ranges and void ids a snapshot records (ADR 0074 Addendum D
  rule 8), the origin vault's creation time (a manifest field, never a `vault_metadata` row, so a seed
  migration on a replica stamps the origin's value), a per-table state digest a replica recomputes from rows
  (`dohflow/sync-state-digest/v1`), and `snapshot_schema_version`. `vault_meta.node_id` is not carried. The
  table set is exactly the B.2 `include` and `fields` rows, every table with a data file, empty ones included.
  B.2 gives `source_provenance_links` the Sync disposition `include` (it was `artifact`): the rows are an
  apply output (0g528.1), so they travel as genesis rows, and the class stays `1b`. No wire layout of an
  envelope or a record changes.
- `spec-version = 28` (personal-cfo-0g528.1) adds the version 1 command `CommitImportedTransaction` and
  retires `CommitStaged` and `SkipStaged` (they stay decodable and apply as before; nothing produces
  them). The new command carries the MATERIALIZED import (transaction id, account, instant, signed
  amount, merchant, description, secondary date, the category the source named as an id, and whether the
  person forced it) and the logical id of the class-1b source record; it carries no staging id, storage
  id or file digest, and apply reads no class-3 row. The dedupe and row checks run in a read-only
  planner on the issuing device and travel as the command or as device-local bookkeeping; apply runs
  none. The transaction id is a content id (tag `txn.import`) of (source batch id, row ordinal), the
  provenance link and the committed dedupe decision are content ids (`import.provenance-link`,
  `import.dedupe-decision`) of the transaction id, and the decision carries no staged id. A transaction
  that already exists is left alone. Schema version 65 adds the class-3 column
  `staged_transactions.row_ordinal` (numbered 1.. per batch in insertion order for rows staged
  earlier). ADR 0073 Addendum L gives the disposition (Create). The version 1 payload fixtures gain one
  file.
- `spec-version = 27` (personal-cfo-v98vd, AC27) names the failure for an epoch record whose
  `membership_head` is neither installed nor in the same request: `EpochRecordMissing` (the converse
  of an add that no epoch record names), where the reference verifier and the vector
  `invalid_epoch_naming_an_unknown_head` had `BadEpochSequence`. A malformed pairing must not send a
  client into the "fetch the chain and rebuild" loop that `BadEpochSequence` means. The vector's
  expected name is corrected and `invalid_grant_without_the_add_it_names` is added. No wire layout
  changes; the error stays non-retryable and not a halt.
- `spec-version = 26` (personal-cfo-5ymg8.7) adds the version 1 command `SetUserSetting` (`key` and
  `value`) and makes the five household preferences, all `user.*` keys of `settings`, class 1
  rows written only by it: a closed registry (the reporting currency, the minimum cash floor, the
  comfort band's upper edge, the auto-categorize switch and the Future Cash series selection), each
  with a pure validator, the value stored verbatim and `updated_at` taken from `issued_at`.
  `device.*` keys stay class 3 and raw. The `settings` projection filter is the `user.` prefix
  alone; the six unprefixed legacy names (and `locale`, which no build wrote) are no longer
  replicated. Schema version 64 renames the five unprefixed names every earlier build wrote
  (`reporting_currency`, `minimum_cash_floor_minor`, `comfort_band_upper_minor`,
  `auto_categorize_on_import`, `future_cash_series_selection`) to `user.<name>` once, on open,
  keeping value and `updated_at`; a prefixed row already present wins; there is no dual-read
  fallback (owner decision D-ST1). ADR 0073 Addendum K gives the disposition (Set, queue-choose).
  The version 1 payload fixtures gain one file.
- `spec-version = 25` (personal-cfo-5ymg8.5) adds the version 1 commands `MintMerchantAnchors` and
  `ApplyMerchantMemory` and records `merchant_aliases`, `merchant_identities` and
  `transaction_categorizations` as class 1 now that no raw writer remains (the genesis seed is the
  one non-command writer, in the vault-creating transaction). Each command carries the OUTCOME of a
  heuristic the issuing device ran (the brands to mint, the fills to make) and apply runs no
  heuristic. A mint skips a key any alias holds; a fill skips a voided or already-categorized
  transaction and never overwrites; a missing transaction or category refuses the whole command. An
  earned brand's identity id is `v5(NAMESPACE_OID, "merchant-auto:{key}")`, frozen. ADR 0073
  Addendum J gives the dispositions (Base-dependent, auto after re-evaluation). No schema version,
  wire layout or existing vector changes; the version 1 payload fixtures gain two files.
- `spec-version = 24` (personal-cfo-g3m.33) corrects what the service dedupes when it appends a void
  (C.10 "Void records", two passages): it dedupes only an identical void (the same body id) and keeps
  every distinct void, including a second one that names the exact same `seq`. The earlier text also
  deduped any second void naming the same `seq`; that let a void which is inert for a
  signer-controlled reason (it names a valid envelope, or one a replica cannot yet judge)
  permanently block the genuine one, which contradicts the invariant that a malicious member cannot
  block recovery. The finding is `03a-escalation`'s from the `personal-cfo-g3m.26` pre-read (item 4),
  adopted as `personal-cfo-v98vd` AC22 and `personal-cfo-g3m.33` AC1; ADR 0074 Addendum D rule 3
  carries the same correction. No wire layout and no existing vector changes: the replica-side
  honor rule (`void-honor-v1.json`) never depended on the service dedupe. The service-side wire
  form is in the Sync service protocol 4.11.
- `spec-version = 23` (personal-cfo-5ymg8.9) corrects the class of `recurring_event_instances` in the
  inventory from 1 to 2 (derived, rebuilt locally): the rows are rebuilt on read from the active
  schedules and the ledger and depend on the day they are rebuilt, so two devices hold different
  rows and no single value exists to replicate, and the table stores no user outcome (confirmations
  are class-1 `confirmed_obligations`). The table leaves the Sync and genesis inventory and the
  write set; no command writes it, and an occurrence outcome must never be stored on it, because a
  rebuild deletes it. No wire layout, vector or schema change.
- `spec-version = 22` (personal-cfo-5ie.12) adds the version 1 command `RevertScenarioApplyConfirmed`
  (`scenario_id` and `confirmed_descendants`, strictly ascending) and retires `RevertScenarioApply`:
  it stays decodable and replays as before, and no producer builds it. Apply clears the confirmed
  active descendants of the promoted rows, restores what the apply superseded and clears the
  promoted rows; it refuses with `StateConflict` and writes nothing when a later apply sits on top
  or when the active descendants differ from the confirmed list. ADR 0073 Addendum I gives the
  disposition (Base-dependent). No schema version, wire layout or existing vector changes; the
  version 1 payload fixtures gain one file.
- `spec-version = 21` (personal-cfo-g3m.31) adds `durable_jobs.committed_at` and
  `durable_jobs.committed_outcome` (schema version 63): a device-local marker, set in the same
  transaction as a running job's durable effect, with what committed (`succeeded`, or `failed` for a
  backup receipt that records a failure; the two are set and cleared together), and cleared when the run
  is claimed again and at every terminal write, so recovery can tell a committed run from an uncommitted
  one and record the truth. `durable_jobs` stays class 3 (excluded from Sync and genesis, no write set). No wire
  layout or vector change.
- `spec-version = 20` (personal-cfo-5ymg8.4) records `scenarios` and `forecast_assumption_events`
  as class 1 (included in Sync and genesis and in the write set, key `id`) now that commands write
  them, and adds `scenarios.deleted_at` to the `scenarios` row (schema version 62): a delete is a
  tombstone, and a replica hides a tombstoned scenario and ignores its events. The rows' class-4
  label is gone. `base_run_id` and `origin_run_id` are NULL on every command-written row. No wire
  layout or vector change. (19 is personal-cfo-32fmp.3's.)
- `spec-version = 19` (personal-cfo-32fmp.3) corrects the class of `system_ledger_accounts` in the
  inventory from 3 (device-local, excluded) to 1 (included): apply reads the map to decide which
  class-1 ledger account a posting names, and whether to create one, so a replica that lacked the
  map would mint its own system accounts and post the same opening balance to a different id
  (a write-set mismatch). The table joins Sync and genesis and the write set (`full`, key
  `(role, currency)`); existing rows replicate as they are and no id is rewritten. No wire layout or
  vector change. (18 is personal-cfo-5ymg8.4's.)
- `spec-version = 18` (personal-cfo-5ymg8.4) corrects the class of `forecast_dependency_edges` in the
  inventory from 4 (routed to class 1) to 2 (derived, rebuilt locally): a row names a forecast run
  and a forecast row, both class 2 and never shipped, so a replicated edge would reference rows a
  replica never receives, and nothing writes the table in production. The table leaves the Sync
  inventory and the write set; no wire layout, vector or schema change. (19 is
  personal-cfo-32fmp.3's.)
- `spec-version = 17` (personal-cfo-g3m.26 part 2) lists the deterministic rejection codes in C.10
  and states the site-level classification rule, and narrows the `issued_at` bound of check 6 in
  C.4 from the years 0000 to 9999 to 1970-01-01T00:00:00Z to 9999-12-31T23:59:59.999999Z: nothing
  legitimate predates the epoch, a stamp before it means a broken device clock, and the derived-id
  mint cannot hold a negative timestamp, so the receiver, apply and the mint now share one bound.
  `check-envelope-v1.json` changes its two lower-bound cases and moves to `vectors_version` 2 (the
  other vector files are unchanged); C.14 states what `vectors_version` and the `-vN` in a file
  name mean. No wire layout changes. (16 is personal-cfo-339's household record.)
- `spec-version = 16` (personal-cfo-339) moves the household timezone off `vault_metadata` onto
  a new class-1 `households` table, with `household_members` and `profiles` beside it (schema
  version 61). The logical `household` record (table name `household`, key `int 1`, one column)
  is RETIRED: `SetHouseholdTimezone` keeps its payload and meaning, and its write set is now the
  `households` row (table name `households`, key the row's uuid, all columns), a change of the
  frozen write-set vectors that is legal because no envelope has shipped. `data/household.jsonl`
  becomes `data/households.jsonl` in the logical bundle, and `vault_metadata` becomes wholly
  device-local (`exclude`). The household and its first member are seeded, not created by a
  command, with ids derived from the vault id and every column a pure function of the vault, so
  independent devices agree.
  Household seats are `primary` and `partner` only (the viewer role was dropped before anything
  shipped), and `AddHouseholdMember` has no role field.
- `spec-version = 15` (personal-cfo-g3m.26) adds, in one change: the apply-failure stop (C.10:
  a deterministic apply failure stops the replica as an invalid envelope does, with an audit
  code; a successful apply with another write-set hash is a fork and halts), reason-`2` voids
  (accepted with no body field: the envelope digest already binds the `engine_version`, and R40
  gates every evaluation), the update-required state of a replica facing another
  `engine_version` and its exits (C.10, C.13), and the bound on `issued_at` to the years 0000 to
  9999 as a sixth receiver check (C.4, `IssuedAtOutOfRange`). The `void_body` and `void_id`
  vectors are unchanged. New cases are added to `check-envelope-v1.json` and
  `void-honor-v1.json`.
- `spec-version = 14` tightens the rule by which a replica honors a void (C.10 "Void records",
  "When a replica honors it"): only against the stop it reached in log order (every position below
  `seq` applied or skipped), with the pinned order of checks, the inert reasons split into
  transient and permanent, `PrecedesRoot` for a snapshot-bootstrapped replica, a different digest
  at the stop or the same void honored at two positions surfaced as a suspected fork, and `V` taken only
  from the replica's own in-order pull; and adds the public honor-rule vectors
  (`docs/architecture/vectors/void-honor-v1.json`, C.14). No wire layout or existing vector
  changes.
- `spec-version = 13` changes the portable-export and Sync inventory (Part B.5, the CLASS-0 table
  inventory) for the connector tables (personal-cfo-07u): `connector_connections` and
  `connector_account_links` become class 1 (identity and mapping travel; the credential, refresh
  time, last error and per-account watermark do not) and the new class-3 tables
  `connector_connection_secrets` and `connector_link_cursors` never leave the device. No wire
  layout or vector changes.
- `spec-version = 12` fixes the sequence of stages by which a replica finds an envelope invalid or
  cannot yet judge it (C.4 "When an envelope is found invalid"): the epoch and membership are those
  in force **at the log position**, so the verdict does not depend on how far past it a replica has
  verified; and adds the public pipeline vectors
  (`docs/architecture/vectors/envelope-invalid-v1.json`, C.14). No wire layout or existing vector
  changes.
- `spec-version = 11` adds the public `check_envelope` conformance vectors
  (`docs/architecture/vectors/check-envelope-v1.json`, C.14), which pin the receiver checks of C.4
  that ADR 0074 Addendum D makes consensus-critical. No wire layout or existing vector changes.
- `spec-version = 10` adds the void record (C.10 "Void records"), the member-signed record by
  which a vault recovers from a poisoned log position (ADR 0074 Addendum D), with its encoding,
  who may sign it, when a replica honors it, and the index marking; and the vectors `void_body`
  and `void_id` in C.14. No existing wire layout or vector changes.
- Envelope v1 is read/written today; a future layout must use a new envelope
  version and retain an explicit reader/migration policy.
- Backup v2 is written; backup v1 and v2 are read. The restore path refuses a
  newer backup schema before installation, and opening an existing live vault
  refuses a newer or unrecognized schema as described above. No version of the
  app promises to open a vault written by a later one.
- The SQLCipher/SQLite engine pair is pinned in
  [stack.md](stack.md) (SQLCipher 4.20.0 community, SQLite 3.54.1, which carry
  the WAL-reset fix from `personal-cfo-g3m.5` and the fix for RUSTSEC-2026-0459 from
  `personal-cfo-5vto5`), mirrored by the markers above,
  and exercised by the cross-version vault test. A compatible reader must honor
  the exact engine and migration policy, not just parse the outer envelope.
- No real financial records, vault paths, credentials, or keys appear in this
  specification or its vectors.

# Part B — Portable export and Sync genesis (specified, not implemented)

Nothing in this part is written or read by the shipped application. It is the
contract that `personal-cfo-vn91` (portable export and import) and
`personal-cfo-1cltt` (Sync genesis snapshot) implement. Owner approval of the
separation below is recorded on `personal-cfo-klr.4` (2026-09-27). The outer
encryption framing and the Sync wire formats are specified in Part C; this part
fixes *what* is carried and *what the importer promises*.

## B.1 Three formats, three jobs

DohFlow has three distinct data formats. They are not interchangeable, and none
is derived by post-processing another.

| | `.pcfobk` backup | Portable export | Sync genesis snapshot |
| --- | --- | --- | --- |
| Job | restore the same vault on this or another machine | personal migration and data ownership | bootstrap a Sync replica |
| Status | shipped (v2 written, v1 read) | specified, not implemented | specified, not implemented |
| Content | encrypted copy of `vault.db`, its envelope and blobs | logical JSON records, document bytes, CSV, recovery instructions | class-1 logical rows plus the class-1b artifact closure |
| Protected by | the vault password (through the vault DEK; v1 directly) | the vault password and no other secret | Sync epoch keys ([ADR 0074](../adr/0074-dohflow-sync-architecture.md)); never the password |
| Carries credentials and device keys | credentials yes (whole database) | no | no |
| Needs a DohFlow binary to read | yes | no: the independent recovery tool (B.6) | yes |
| Historical records | the whole database | read-only imported history | none: state, not history |

Giving another person a portable bundle and its password exposes the vault
password. The bundle is for the owner's own migration, not for sharing.

## B.2 Inclusion and exclusion inventory

The [CLASS-0 manifest](../../crates/db-worker/table_classes.toml) assigns every
table a Sync class. This inventory states, for **every** manifest row, what the
portable export and the Sync genesis do with it, so nothing is omitted under the
word "Everything". Dispositions:

- `include`: the rows travel as data.
- `fields`: only the named fields travel; the rest are named as excluded.
- `history`: the rows travel as read-only imported history (portable only).
- `artifact`: bytes travel as artifacts (B.3); under Sync, as opaque, epoch-scoped
  objects under the closure rule in ADR 0074 Decision 1.
- `rebuild`: not shipped; rebuilt locally from the shipped rows.
- `exclude`: never leaves the vault.

A manifest row with no line here, a line with no manifest row, a class that
disagrees with the manifest, or a disposition outside this list fails
`crates/db-worker/tests/portable_inventory_spec.rs`. Reclassifying a table
therefore requires reviewing this inventory.

<!-- inventory:start -->
| Table | Class | Portable | Sync genesis | Rule |
| --- | --- | --- | --- | --- |
| `operation_log` | 1 | history | exclude | Portable export carries the rows as read-only imported history, never as a replayable stream. The Sync genesis carries resulting state, not pre-v2 history; the tail carries envelopes issued after op-log v2. `created_at` (the recording device's wall clock) and `hlc_timestamp` (an advisory per-process counter, ADR 0017) are device-local, and `node_id` is per vault (ADR 0074 §9); none of the three enters a cross-replica or snapshot comparison. The device-local columns `applied_base_seq` and `rebased_from` (Sync local state, personal-cfo-bxsbz.1) and `issued_at` (the instant the command was issued, Unix microseconds, the encoding of `sync_outbox.issued_at`; NULL for a row written before the column; personal-cfo-1cltt.5) are likewise never part of a comparison, a digest or the export. |
| `ledger_accounts` | 1 | include | include | Canonical user intent. |
| `accounts` | 1 | include | include | Canonical user intent. |
| `ledger_transactions` | 1 | include | include | Canonical user intent. |
| `ledger_postings` | 1 | include | include | Canonical user intent. |
| `provenance_links` | 1 | history | exclude | Travels with the history it indexes, on the same terms as `operation_log`. |
| `categories` | 1 | include | include | Canonical user intent. |
| `category_aliases` | 1 | include | include | Canonical user intent. |
| `households` | 1 | include | include | The vault's one household row: name, household timezone (the field `SetHouseholdTimezone` changes), an optional platform household link (null with no account). Its id is derived from the vault id and is for local use only: it is never sent to the platform service. |
| `household_members` | 1 | include | include | Household seats: display name, role (primary or partner; display and ownership metadata, NOT access control; no viewer role in v1), an optional platform member link, and a `deleted_at` tombstone. Exactly one live primary. |
| `profiles` | 1 | include | include | Per-member non-secret display preferences (initials, color). No secret-bearing column. |
| `import_dispositions` | 1 | include | include | A decision about an import identity or a file (ADR 0074 Addendum J): `skipped`, `import_anyway`, `provider_revision`, `file_row_conflict` or `restore_question`, `pending` or `resolved`, with the generation it answers. `subject_id` is an identity id, or for a restore question the file's question id. A resolved restore question carries an `outcome` (`restored`, `dismissed` or `import_anyway`) and, for `import_anyway`, the claimant's `claimed_source_batch_id`; `kind` is never rewritten, and `detail` is display and audit only (apply never reads it). Names no class-3 row. Written by apply only: a commit that meets an identity whose compared fields differ records one pending `provider_revision` or `file_row_conflict` (its `detail` names the fields that differ), which nothing surfaces yet. A **restore question** (one per file; its lifecycle is `RaiseRestoreQuestion`, then `ConfirmRestore`, `DismissRestore` or `ClaimImportAnyway`, each at the generation it answers; spec-version 54) is opened at generation 1, stays pending while a file is re-uploaded, and reopens at the next generation after an answer, clearing `outcome`, `claimed_source_batch_id` and `decided_at`. |
| `import_identities` | 1 | include | include | The cross-device identity of a committed import row (ADR 0074 Addendum J): `kind` `provider` (the derived id of ADR 0013-A section 9 over `connection_id`, `provider_account_key` and `provider_txn_id`) or `file` (section 12 over the decoded file fingerprint and `row_ordinal`), mapped to the `transaction_id` committed for it, with a snapshot (`account_id`, `amount_minor`, `currency`, `posted_date`, and for a provider row `provider_description`) that a later commit of the same identity is compared against. The primary key is the derived id; each kind has its own components and `UNIQUE` constraint, and a `CHECK` ties each kind to exactly its columns. A void keeps the row. Written by `CommitImportedTransaction`'s apply when the row claims an identity (and once, for what a vault imported before, by migration 77's backfill). |
| `income_sources` | 1 | include | include | Canonical user intent. |
| `recurring_events` | 1 | include | include | Canonical user intent. |
| `recurring_event_tags` | 1 | include | include | Canonical user intent. |
| `recurring_transfers` | 1 | include | include | Canonical user intent. |
| `bill_contracts` | 1 | include | include | Canonical user intent. |
| `confirmed_obligations` | 1 | include | include | Canonical user intent. |
| `transaction_details` | 1 | include | include | Canonical user intent. |
| `transaction_reviews` | 1 | include | include | Canonical user intent. |
| `tags` | 1 | include | include | Canonical user intent. |
| `transaction_tags` | 1 | include | include | Canonical user intent. |
| `split_lines` | 1 | include | include | Canonical user intent. |
| `split_line_tags` | 1 | include | include | Canonical user intent. |
| `debt_terms` | 1 | include | include | Canonical user intent. |
| `credit_card_cycles` | 1 | include | include | Canonical user intent. |
| `credit_card_statements` | 1 | include | include | Canonical user intent. |
| `change_journal_entries` | 3 | exclude | exclude | Device-local snooze and dismiss journal for Money Inbox items: the only stored item is the staging-backed imported one, whose id is a staged row's, so no other device has the item. Corrected from class 1 by ADR 0074 Addendum K; the soft actions are worker methods, not commands (ADR 0073 Addendum O). |
| `attachments` | 1 | fields | fields | `id`, `plaintext_size`, `mime_type`, `original_filename` and `created_at` travel; `content_alg` and `ref_count` are rebuilt; `storage_id`, `wrapped_content_key`, `content_key_nonce` and `content_nonce` never travel. `storage_id` is not unique: two rows may share one blob (spec 49, C.9). |
| `attachment_links` | 1 | include | include | Replicated through `LinkAttachment` and `UnlinkAttachment` (spec-version 57; ADR 0074 Addendum L). |
| `source_batches` | 1b | include | artifact | Import provenance rows travel as data in the portable export; Sync carries them as opaque artifacts under the closure rule. |
| `source_records` | 1b | include | artifact | Import provenance rows travel as data in the portable export; Sync carries them as opaque artifacts under the closure rule. |
| `parser_runs` | 1b | include | artifact | Import provenance rows travel as data in the portable export; Sync carries them as opaque artifacts under the closure rule. |
| `source_provenance_links` | 1b | include | include | Import provenance rows travel as data in the portable export. Under Sync they travel as genesis rows, not artifacts: `CommitImportedTransaction` writes them in apply, keyed under the carried transaction id, so a replica that bootstraps from a genesis and one that applies the tail must agree on them. The class stays `1b`; the write set covers them (`write_set = full`, `dohflow-engine-2`). |
| `commitments` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `transaction_display_rows_read_model` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `read_model_checksums` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `forecast_input_snapshots` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `forecast_runs` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `forecast_rows` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `forecast_actuals` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `forecast_diffs` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `forecast_dirty_ranges` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `forecast_quality_scores` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `forecast_backtest_results` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `money_inbox_read_model` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `model_registry` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `risk_flags` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `recurring_suggestion_suppressions` | 2 | rebuild | rebuild | Derived; rebuilt locally after import or bootstrap, never shipped. |
| `command_idempotency_keys` | 3 | exclude | exclude | Device-local state. |
| `vault_meta` | 3 | exclude | exclude | Device-local state. |
| `vault_metadata` | 3 | exclude | exclude | Device-local state: `vault_id`, `schema_version`, `envelope_version`, `kdf_algorithm`, `kdf_memory_kib`, `kdf_time_cost`, `kdf_parallelism`, `manifest_pointer` and `created_at` never leave the vault; an imported vault gets its own. The household timezone lives on the class-1 `households` row since schema version 61. |
| `schema_migrations` | 3 | exclude | exclude | Device-local state. |
| `audit_events` | 3 | exclude | exclude | Device-local security evidence and replay-owned planned-command rows; not a user-owned financial record. |
| `settings` | 3 | fields | fields | Keys with the `user.` prefix travel; `device.*` keys never do. The `user.*` rows are the household's preferences, written only by `SetUserSetting`. |
| `connector_connections` | 1 | include | include | Connection identity only: id, provider (`adapter_id`), display hint, created and updated times, and the `deleted_at` tombstone. No credential, refresh time or error: those are in `connector_connection_secrets`. |
| `connector_account_links` | 1 | include | include | The external-account to ledger-account mapping and currency, per connection. The per-account refresh watermark is device-local (`connector_link_cursors`). |
| `connector_connection_secrets` | 3 | exclude | exclude | Device-local provider credential, last refresh time and last error; never leaves the device. |
| `connector_link_cursors` | 3 | exclude | exclude | Device-local per-account refresh watermark. |
| `connector_attention` | 3 | exclude | exclude | Device-local re-authentication notices (personal-cfo-pxi.22); rebuilt by the next refresh. |
| `staged_accounts` | 3 | exclude | exclude | Device-local state. |
| `staged_balances` | 3 | exclude | exclude | Device-local state. |
| `staged_transactions` | 3 | exclude | exclude | Device-local state. |
| `system_ledger_accounts` | 1 | include | include | The (role, currency) to ledger account map that apply reads to choose and create the system ledger accounts; consensus state, carried in genesis with the accounts it names (legacy random ids included). Corrected from class 3 by ADR 0074 Addendum G. |
| `projection_cursors` | 3 | exclude | exclude | Device-local state. |
| `dedupe_decisions` | 1 | include | include | An import decision follows the related history (ADR 0074 Addendum J item 6). Keyed to what it is about: `transaction_id` (the committed ledger transaction) and `identity_id` (its import identity), both nullable because a decision from before migration 78 may have neither. `decision` is `committed`, `skipped` or `merged`; a *flagged* decision is not a row of this table, it is the staged row's `flag_reason` and `flag_matched_transaction_id` (`staged_transactions` is class 3, so a flag never replicates). Names no staging row. Written by apply only: `CommitImportedTransaction` writes the committed row with its `transaction_id`. |
| `balance_observations` | 1 | include | include | An account's balance as of a day (manual or connector). Written only by `RecordBalanceAssertion` and `RecordConnectorBalance`; a connector row's `source_record_id` is NULL on every command-written row. |
| `scenarios` | 1 | include | include | A named scenario and its lifecycle. Written only by the scenario commands; a delete is a tombstone (`deleted_at`), and `base_run_id` is NULL on every command-written row. Recorded as class 1 by ADR 0074 Addendum H. |
| `forecast_assumption_events` | 1 | include | include | A base override or scenario overlay row, immutable once written except for `status` and `superseded_by`. Written only by the assumption-event and scenario commands; `origin_run_id` is NULL on every command-written row. Recorded as class 1 by ADR 0074 Addendum H. |
| `forecast_dependency_edges` | 2 | rebuild | rebuild | Derived per-run attribution (an assumption event to a forecast row of one run); rebuilt locally, never shipped. Corrected from class 4 by ADR 0074 Addendum F. |
| `recurring_event_instances` | 2 | rebuild | rebuild | Derived occurrences of the active schedules, linked to ledger postings; rebuilt locally from the schedules and the ledger and dependent on today, so never shipped. Stores no user outcome (confirmations are class-1 `confirmed_obligations`); an outcome must never be stored here, because a rebuild deletes it. Corrected from class 1 by ADR 0074 Addendum F. |
| `merchant_aliases` | 1 | include | include | A key's mapping to a merchant identity. Written by the genesis seed and by `MintMerchantAnchors`, never by a raw write. Routed to class 1 by ADR 0074 Decision 5. |
| `merchant_identities` | 1 | include | include | A canonical merchant. Written by the genesis seed and by `MintMerchantAnchors` (id `v5("merchant-auto:{key}")`, frozen). Routed to class 1 by ADR 0074 Decision 5. |
| `manual_entry_links` | 2 | rebuild | rebuild | Derived one-off entry matcher, rebuilt locally from the active manual entries and the ledger (with the instance-claim exclusion, which reads class-2 `recurring_event_instances` and today), so never shipped. Stores no user decision: no command or worker method writes a link from user input, and a decision stored here would be deleted by the rebuild. Corrected from class 4 by ADR 0074 Addendum K. |
| `transaction_categorizations` | 1 | include | include | A transaction's category and its source. Written by `RecategorizeTransaction`, the import commit and `ApplyMerchantMemory`, all through the command bus. Routed to class 1 by ADR 0074 Decision 5. |
| `settings_user_keys` | 1 | fields | fields | Key-scope marker for the `user.*` keys carried from `settings`, class 1 now that `SetUserSetting` writes them. |
| `attachment_blobs` | 1b | artifact | artifact | Document bytes: plaintext inside the portable bundle; an opaque, epoch-scoped artifact object under Sync. |
| `durable_jobs` | 3 | exclude | exclude | Device-local state. |
| `backup_history` | 3 | exclude | exclude | Device-local state. |
| `sync_base` | 3 | exclude | exclude | Device-local state: whether Sync is enabled here, the server seq of the base image, the digest of `sync/base.db` and the base state. |
| `sync_outbox` | 3 | exclude | exclude | Device-local state: the unpushed local commands with their write-set row keys, original `issued_at` and sealed containers; a `Bound` row's `result_ref` is NULL (the service gave none) or 1 to 64 bytes, as in C.10. A command's envelope is what travels, never this row. |
| `outbox_queue` | 3 | exclude | exclude | Device-local state: the commands a rebase queued for the user, with their reason, envelope and audit evidence. |
| `sync_counter_register` | 3 | exclude | exclude | Device-local state: the durable `next_counter` of each `(vault_id, key_epoch, fingerprint, object_type)` context (C.4). A row is never 0. Written under the writer lock, so a restore rolls it back and the independent witness detects it. |
| `sync_saved_snapshot` | 3 | exclude | exclude | Device-local state: the sealed snapshot saved beside the register for an exact-byte retransmission, with the hashes of what it was sealed from. |
| `sync_genesis` | 3 | exclude | exclude | Device-local state: the genesis records this device minted at sync-enable, persisted before any key is installed from them, how far enabling got (`Persisted`, `Installed`, `Published`, or a terminal `VaultKnown` or `GenesisResumeLost`), the `operation_log` high-water mark of the export, and, once the genesis is `Published`, the id of the genesis snapshot and the SHA-256 of the container this device sent for it (`genesis_snapshot_id`, `genesis_container_sha256`; both or neither, NULL for a genesis recorded by an earlier build). The records never change. |
| `sync_epoch_map` | 3 | exclude | exclude | Device-local state: the per-position epoch record map of C.6 freshness rule 5 after its first row, which for the founding device is its `sync_genesis` row at position 0. One row per later accepted epoch record, keyed by its place in the chain (`ordinal`), with the log position of its boundary (`position_be`, unsigned 64-bit big-endian, not authenticated; positions never decrease and may repeat) and the membership record it brought (NULL for a forced rotation). Sealed key sets only, never a plaintext key. Rows are only added, and are committed durably before the witness is raised. The down migration refuses a row. |
| `private_imports` | 3 | exclude | exclude | Device-local: one row per local import batch, with its input phase and binding, first qualification and oversize marks (Part D.3). |
| `private_import_members` | 3 | exclude | exclude | Device-local: the typed inventory of an import batch, ids and digests only (Part D.3). |
| `private_import_discards` | 3 | exclude | exclude | Device-local: the immutable retirement of a never-shared preview (Part D.4). |
| `sync_publication_units` | 3 | exclude | exclude | Device-local: publication intent recorded before a first external effect (Part D.3). |
| `sync_publication_members` | 3 | exclude | exclude | Device-local: the ordered members of a publication unit (Part D.3). |
| `private_import_epoch` | 3 | exclude | exclude | Device-local singleton: the log boundary and vault lineage from which private-import facts are complete (Part D.3). |
| `sync_notices` | 3 | exclude | exclude | Device-local notices that Sync discarded something the user was in the middle of. The only kind is `import_discarded`: a received batch replaced the rows of an import still being reviewed on this device, and the staged import for that batch (`staged_transactions`, whose flag columns go with it, `staged_balances` and `staged_accounts`) was removed in the same transaction (C.9), so the user must run the import again. `source_name` is the file name the user chose, so the notice can name it; it is shown to the user and never logged. |
| `sync_artifacts` | 3 | exclude | exclude | Device-local mapping from a class-1b artifact's service address in an epoch (`sync_artifact_id_e`) to the local identity that carries it, with the `ciphertext_sha256` this device verified when it published the artifact or fetched it (the only hash a producer binds; a cache for the no-refetch rule that never decides a verdict, C.9) and, for a producer, whether a durable receipt matched, the `transport_plaintext_sha256` of the complete transport plaintext at the address and the `logical_metadata` bytes that plaintext carried (written by a producer at its first seal and before the put, and by a receiver at materialization from the plaintext it opened; C.9 "Fixed plaintext"). `origin` (`produced` or `received`, NOT NULL, default `received`) says who sealed it: only a `produced` row is ever re-sealed from, and descriptor presence says nothing about it; a `produced` row always carries the pair. A row's `ciphertext_sha256`, `transport_plaintext_sha256` and `logical_metadata` change only together: a mapping written for an address whose row binds a different hash is a different object there (C.9's squat), so the row takes the new hash with the new object's pair, becomes `received` and loses its receipt, and a row never pairs one object's hash with another object's descriptor. A row from before the receiver stored the pair has both NULL and falls back to a fetch at a cutover (development and test vaults only). For an attachment received from a peer, the `staged_*` columns hold the receiver-local crypto fields from materialization until the attach command's `apply` creates the class-1 `attachments` row from them; the same transaction sets them to `NULL`. On a vault with a base image the fields move into a retained `attachment_staging` row (`create_applied = 1`) that the base advance clears (spec-version 57); on a vault without one the `attachments` row is the only long-lived copy of the key material. While staged, a key rotation re-wraps and re-addresses them like an `attachments` row. A backup carries the database and every blob as they are, so a restore returns a staged row together with its blob; a staged row whose blob is missing is a cache miss, and the artifact is fetched again from the retained closure. The portable export and every Sync snapshot exclude the table. Their presence is tied to `kind` = attachment, all present or all absent. |
| `attachment_staging` | 3 | exclude | exclude | Device-local: the origin's receiver-local crypto fields (`storage_id`, `wrapped_content_key`, `content_key_nonce`, `content_nonce`, `content_alg`), the size and media type of an attachment its attach command creates, keyed by `attachment_id`, with `create_applied`. A peer's attachment stages the same fields in `sync_artifacts`. On a vault with a base image a row is retained after the Create applies, pinning the blob and keeping the wrapped key, until the base image passes the Create; a rotation re-wraps and re-addresses it. |
| `sync_live_closure` | 3 | exclude | exclude | Derived: the live closure (C.9) this replica holds for the epoch in force. Each row is a `sync_artifact_id` that a snapshot at the vault's **accepted** log position would carry, with the `ciphertext_sha256` that snapshot binds to it and the logical attachment or batch it belongs to (`logical_kind`, `logical_id`); an id has one row per epoch. The materializer and the stage-9 verdicts judge an envelope's delta against it, never against the `sync_artifacts` cache. It is written only where the vault's class-1 state equals the accepted state: in the transaction of an accepted envelope's apply, after the command's writes (the delta's `(id, hash)` rows are added, then every object that class-1 reachability no longer holds is removed: an attachment row is absent, or no provenance link reaches a batch, the rule that decides a genesis closure); by the push path, which brings the table to the accepted head in the transaction that empties the outbox (an own envelope is not applied when its push is accepted, so its delta reaches the table there); at bootstrap, seeded from the snapshot's closure; and at a key epoch, rebuilt from the re-addressed closure, which removes the rows of every other epoch. **No local command and no local-command replay writes it**: a prune run in a vault that holds an unpushed delete would drop an object the accepted log still holds live, so every writer refuses while the outbox holds a row, with ONE exception: a cutover's or forced rotation's install replaces the whole table from the attempt's own rows (the accepted snapshot's closure) without waiting for the outbox to empty, because it evaluates no prune and derives nothing from class-1 state, so an unpushed local command cannot make it wrong and a stuck outbox entry must never block a revocation (C.9 "The attempt's rows"). The base image carries it (it is a copy of the vault), and a rebase's scratch vault starts from it. The portable export and every Sync snapshot exclude the table. |
| `sync_cutover_artifacts` | 3 | exclude | exclude | Device-local: the epoch-`e+1` artifacts of ONE cutover or forced-rotation attempt, keyed by `attempt_commitment`, the `key_commitment_ke` of that attempt's fresh `K_{e+1}` (C.9 "The attempt's rows"), then by `sync_artifact_id`. A row holds the id, the `ciphertext_sha256` of the sealed bytes, the attachment or batch part it carries (`kind`, `logical_id`, `part_index`, `part_count`), the `transport_plaintext_sha256` of the complete transport plaintext it was sealed from and the `logical_metadata` bytes that plaintext carried (both written before the put, so a retry of the same attempt is an exact retry), and `receipt_at`, set after the service's receipt matched. It holds **no key material**, wrapped or otherwise. It is written only by an attempt, promoted into `sync_artifacts` (descriptor and receipt kept) in one transaction with the rebuild of `sync_live_closure`, and deleted by a discard; never by a command. A rebase and a restore leave it as it is, and a key rotation does not re-wrap it (nothing in it is wrapped). The portable export and every Sync snapshot exclude the table. |
| `sync_voids` | 3 | exclude | exclude | Device-local state: the void ledger, one row per void this replica skips (the void id, the range of log positions it skips, a dense `ordinal` in write order) with its `origin`: `seeded` from the snapshot the replica bootstrapped from, or `honored` here. Append-only; a row is never updated or deleted. The key is the `ordinal`, not the void id: one id can hold more than one entry (a snapshot may record one id at two ranges, and a recorded void may later be honored here as a new void). |
| `sync_position` | 3 | exclude | exclude | Device-local state: the applied cursor of a replica that has bootstrapped: `snapshot_root` (the last position of the snapshot it was built from; NULL for an origin; never changes) and `next_to_apply` (only increases). Written with the void ledger in one transaction. |
<!-- inventory:end -->

Rules that apply to the whole inventory:

1. **Credentials, device keys, endpoint overrides, caches and runtime queues
   never travel in either format.** Provider credentials and refresh watermarks
   (`connector_connection_secrets`, `connector_link_cursors`), idempotency memos,
   durable jobs, staged import rows, backup receipts and the vault's
   key-derivation parameters are excluded by the rows above.
2. **No raw database image and no recovery key or packet** is part of the
   portable export. Emergency-access recovery is separate future work
   (`personal-cfo-6zf`).
3. **A document's wrapped content key, content nonce and local storage ID are
   never exported.** They are bound to the vault DEK that wrote them. The
   importer re-encrypts the document bytes under the new vault's DEK and a
   fresh content key (B.4).
4. **The nine intent groups ADR 0074 Decision 5 promotes from class 4 to class
   1 are exported as class 1.** The manifest still lists them as class 4 until
   `personal-cfo-5ymg8` routes their writes; the inventory follows the
   decision, so the portable export is complete before that routing lands.
5. **Pre-Sync operation history is audit evidence.** It is portable as history
   and is never presented as a replayable command stream or carried into a
   Sync genesis ([ADR 0017](../adr/0017-sync-identity-and-clock.md)). This does
   **not** limit what a Sync device can see: the genesis carries every class-1
   ledger row of every age (C.8).
6. **The household timezone is user data, not a header.** `household_timezone`
   changes the forecast horizon boundary, so it is a class-1 field and is
   changed only through a logged command (`SetHouseholdTimezone`, a
   `WriteCommand` with an operation-log row and an audit event; the value is
   stored on the class-1 `households` row, where it moved from `vault_metadata` in
   schema version 61). It is never a manifest-only or genesis-header-only value,
   because a header would not propagate later changes.
7. **The Sync setting (Part D.2) never travels.** It is device-local class 3,
   excluded from the portable export and the Sync genesis, and is never taken
   from a remote snapshot. Its table is not built; its row in the inventory above
   arrives with its manifest row.

## B.3 Portable logical model

The portable export is a logical bundle. Its encrypted container is specified
in C.12; this section defines the logical contents and is independent of the
container.

### Contents

| Logical path | Meaning |
| --- | --- |
| `manifest.json` | format identity and version, producer versions, the vault profile, per-table row counts and hashes, the artifact list, and the inventory version |
| `data/<table>.jsonl` | one file per table with disposition `include`, `fields` or `history`; one canonical JSON object per line, in primary-key order |
| `artifacts/<artifact_id>` | the plaintext bytes of one document, addressed by the attachment's logical `id` |
| `exports/transactions.csv` | the existing plaintext transaction export (`personal-cfo-hbd8`), included unchanged |
| `RECOVERY.txt` | plain-language instructions for opening the bundle without DohFlow (B.6) |

`manifest.json` carries, at minimum:

- `format`, the constant `dohflow-portable-export`, and `format_version`, the
  decimal string `"1"` for this revision;
- `app_version` (text) and `schema_version` (a decimal string) of the producer;
- `inventory_version`, the decimal string `"1"` for the inventory of B.2;
- `object_count`, a decimal string equal to the container header's (C.12);
- `tables`: an array of objects with `name`, `class`, `row_count`, `sha256` (of
  the file's bytes) and `columns`, an array of objects with `name` and `kind`;
- `artifacts`: an array of objects with the document's logical `id`, `length`,
  `sha256` (of the plaintext), `mime_type` and `original_filename`;
- `objects`: an array of objects with `index`, `path`, `chunk`,
  `ciphertext_length` and `ciphertext_sha256`, one per object after the manifest
  (C.12).

`manifest.json` is canonical JSON (C.1.2): every integer in it, including counts
and lengths, is a decimal string.

The `artifacts` array is the **complete artifact manifest**. An importer
refuses a bundle whose list names a document that is absent, or that contains a
document the list does not name.

### Row encoding

Each line of a `data/<table>.jsonl` file is one JSON object keyed by the
table's column names. The manifest's `columns` array gives each column a kind
that fixes its encoding, so a reader needs no knowledge of the SQL schema:

- `int`: a decimal string for a signed 64-bit value, never a JSON number (C.1.2).
- `text`: a JSON string.
- `uuid`: a lowercase hyphenated UUID string, for the 16-byte identifier columns.
- `bytes`: a standard base64 string, for any other binary column.
- a SQL `NULL` is JSON `null` in any kind.

Money is always its integer minor units, as a decimal string, plus a separate
currency column; no floating-point value appears in any exported record. Every file is UTF-8 with
`\n` line endings.

### Preserved, rebuilt and not preserved

Importing a bundle into a fresh vault **preserves**:

- every primary and foreign key of every exported table, so references hold;
- every `created_at` and other timestamp, and every user-entered field;
- imported history rows with their original identifiers and times, marked by
  the absence of an op-log-v2 payload, which is what makes them audit history.

It **rebuilds**, by the same projection code used after any import, every table
with disposition `rebuild`, so forecasts and the transaction display model are
derived from the imported canonical rows rather than copied.

It does **not** preserve the source vault's identity: the importer mints a new
`vault_id`, `node_id`, data-encrypting key, salt and envelope. The new vault's
password is chosen at import and may equal the bundle password; the importer
never assumes it does.

### Import and export semantics

- **Fresh vault only.** An import creates a new named, app-managed vault through
  the existing vault lifecycle. It never imports over an existing vault and
  never modifies the bundle.
- **Verify, then register.** The importer authenticates the container, then
  checks every table file and every artifact against the manifest hashes before
  the new vault is registered or activated. A failure at any point removes the
  new vault's files and leaves no usable partial vault.
- **No plaintext temporary files.** Neither exporter nor importer writes
  decrypted data to disk outside the user-selected destination or the new
  encrypted vault. Decryption streams into memory and the new vault.
- **Atomic, non-overwriting publication.** The exporter writes the encrypted
  bundle to an owned temporary name beside the destination, flushes it, and
  renames it into place only when complete. It never replaces an existing
  destination, and it removes only the partial file it created.
- **Source vault unchanged.** Export reads a consistent snapshot; neither
  operation modifies the source vault.

### Typed failures

Every failure below is a distinct, typed outcome and never a partial success.

| Outcome | When |
| --- | --- |
| `WrongPassword` | the container does not authenticate under the supplied password |
| `Corrupt` | the container, a table file or an artifact fails its integrity check |
| `UnsupportedVersion` | `format_version` is below the oldest version this reader supports |
| `NewerFormat` | `format_version` or the producer's `schema_version` is newer than this reader knows |
| `MissingArtifact` | the artifact list and the bundle disagree |
| `DestinationExists` | the export destination already exists |
| `DiskFull` | the destination or the new vault cannot be written |
| `Cancelled` | the user cancelled; owned partial output is removed |
| `Interrupted` | the process ended early; no success is reported and owned partial output is removed on the next run |

### Compatibility

A reader supports an explicit, documented range of `format_version` values and
refuses the rest; DohFlow does not promise that every future version opens. A
bundle with an unknown field at a supported version is `Corrupt`. A column
absent from an older bundle takes the importing schema's default; a column the
importer's schema does not know is `NewerFormat`.

## B.4 Documents

An attachment's bytes are exported as plaintext inside the encrypted bundle and
are verified against the manifest's plaintext SHA-256. On import, the importer
derives the new vault's storage ID, generates a fresh content key, encrypts the
bytes, wraps that key under the new DEK, and writes the new blob and row. No
exported value is a local storage ID or key material. The same receiver-side
rule governs the Sync genesis (ADR 0074 Decision 1).

## B.5 What the Sync genesis reuses

The genesis snapshot reuses only the logical model above, restricted to the
rows with a Sync disposition of `include`, `fields` or `artifact`. It does not
reuse the user-facing password wrapper, the history rows or the plaintext CSV
and instructions. Its wire encoding is in C.8.

**Full-history guarantee.** Every device that bootstraps from a genesis snapshot
can view all historical transactions, however old. The genesis carries every
class-1 ledger row of every age; only the pre-v2 edit audit trail
(`operation_log` and `provenance_links` history) is left out.

## B.6 Independent recovery

The portable export is only a recovery path if it can be opened without
DohFlow. The independent recovery tool, working name `dohflow-recover`, is
specified here and delivered and verified by `personal-cfo-vn91`:

- it takes a bundle and the vault password and writes the logical contents of
  B.3 into a directory the user selects, and writes nothing elsewhere;
- it depends on the published container specification (C.12) and its test
  vectors, not on the vault, the database or any DohFlow crate;
- it reports the typed outcomes above and a non-zero exit status on failure;
- it ships with a procedure a person can follow with the format specification
  alone.

DohFlow makes **no** claim that a bundle can be opened without DohFlow until a
synthetic no-application recovery test passes in `personal-cfo-vn91`.

# Part C — Cryptographic framing and Sync wire formats (specified, not implemented)

Nothing in this part is written or read by the shipped application. It fixes the
bytes behind the content contract of Part B and behind
[ADR 0074](../adr/0074-dohflow-sync-architecture.md), whose decisions it does not
change: ADR 0074 decides *what* Sync protects and how it behaves; this part
fixes the canonical encodings, derivations and records, as ADR 0074 and
[ADR 0017](../adr/0017-sync-identity-and-clock.md) delegate to
[ADR 0077](../adr/0077-wire-formats.md). The owner decisions it applies are
recorded on `personal-cfo-klr.4` (2026-10-18).

The byte-level rules here are checked by a test-only reference implementation,
`crates/vault-crypto/tests/sync_wire_vectors.rs`, which computes every vector in
C.14 from the rules below and rejects the malformed inputs listed there. Ed25519
signatures and HPKE sealing are **not** in that reference, which has no signing or
sealing code of its own: this part pins every byte that feeds them (signed bodies,
HPKE `info`, AAD). The Rust implementation (`vault-crypto`: `sync_keys`,
`sync_keyset`, `sync_records`, `sync_custody`) runs the RFC 8032 section 7.1 and the
RFC 9180 known-answer tests listed in C.14, and checks that its `info`, `aad` and
epoch header bytes equal the vectors here.

## C.1 Conventions

### C.1.1 Canonical binary encoding (CBE1)

Every value that is hashed, signed, authenticated as AAD, or used as HKDF
`info` is encoded with one scheme, so there is exactly one byte string for each
logical value. One field table per structure drives both the encoder and the
parser.

| Kind | Encoding |
| --- | --- |
| `label` | `u16` length (1 to 64), then ASCII bytes from `[a-z0-9/_.-]`. Every structure starts with its own label, which is its domain separator. |
| `u8`, `u16`, `u32`, `u64` | fixed-width, big-endian |
| `i64` | fixed-width, big-endian, two's complement |
| `uuid` | 16 raw bytes (never text) |
| `digest`, `fingerprint`, `key32` | 32 raw bytes |
| `bytes(max)` | `u32` big-endian length no greater than `max`, then the bytes |
| `text(max)` | `bytes(max)` whose content is valid UTF-8 |
| `blob` | `u64` length, then the bytes; used only for large bodies with a stated bound |
| `opt(T)` | one presence byte, `0` for absent or `1` for present, then `T` if present; this is the canonical null marker |
| `list(T, max)` | `u32` count no greater than `max`, then the items |

A parser **must** reject: trailing bytes after the last field; a length above
its stated maximum; a presence byte other than `0` or `1`; invalid UTF-8 in a
`text`; an unknown or mismatched label; and truncation. It must not skip unknown
trailing fields. A receiver that supports a version rejects a structure of an
unsupported version rather than reading part of it.

### C.1.2 Canonical JSON (restricted RFC 8785)

Manifests and command payloads are JSON canonicalized under
[RFC 8785](https://www.rfc-editor.org/rfc/rfc8785.html) (JCS), restricted so
that JCS's IEEE-754 number rules never apply:

- **Every integer is a decimal string** (`"-1250"`, `"41"`), whatever its width, with
  syntax `0|-?[1-9][0-9]*` (zero is `"0"`, never `"-0"`, and there are no leading zeros,
  so every integer has exactly one spelling) and the range of its field. No JSON number
  appears in any hashed or committed document, and no floating-point value appears at
  all. Money is a minor-units string plus a currency string.
- Member names are ASCII `[a-z0-9_]`, sorted by UTF-16 code units (which is byte
  order for ASCII), with no insignificant whitespace.
- Strings use the JCS escaping rules. Invalid UTF-8, lone surrogate escapes and
  duplicate member names are rejected. No Unicode normalization is applied.
- A string contains no U+0000 (neither raw nor as `\u0000`), so a consumer in a language
  with NUL-terminated strings cannot truncate a document.
- Booleans, `null`, arrays, objects and strings are the only value types. Nesting is at
  most **128** levels of arrays and objects (the outermost container is level 1); a
  document nested deeper is refused on encoding and on parsing alike.
- A value that is *absent* and a value that is *present but null* are distinguishable
  only by the schema of the document: an encoder refuses a "some" whose content itself
  encodes as `null`, so no two distinct values share an encoding.
- **A receiver accepts a document only if its bytes equal the canonical encoding of the
  value it decodes to.** Accepting any other spelling of the same value (whitespace, a
  different member order, an alternative escape, an unknown member, `"-0"`) would let
  two byte strings carry one meaning. Hashes and signatures are always over the received
  bytes, never over a re-encoding of what was parsed. The documents below are well-formed
  text that a receiver must refuse; each is a rejection vector of C.14:

| Name | Document |
| --- | --- |
| `whitespace_between_members` | `{"a": "1"}` |
| `trailing_newline` | `{"a":"1"}\n` |
| `members_out_of_order` | `{"b":"1","a":"2"}` |
| `escaped_ordinary_character` | `{"a":"\u0041"}` |
| `escaped_solidus` | `{"a":"\/"}` |
| `uppercase_hex_escape` | `{"a":"\u00E9"}` |
| `escaped_non_ascii_character` | `{"a":"\u00e9"}` |
| `escaped_control_with_wrong_spelling` | `{"a":"\u000a"}` |
| `escaped_surrogate_pair` | `{"a":"\ud83d\ude00"}` |
| `a_json_number` | `{"a":1}` |
| `a_float` | `{"a":1.5}` |
| `duplicate_member` | `{"a":"1","a":"2"}` |
| `duplicate_member_escaped` | `{"a":"1","\u0061":"2"}` |
| `member_name_uppercase` | `{"A":"1"}` |
| `member_name_with_dot` | `{"a.b":"1"}` |
| `lone_high_surrogate` | `{"a":"\ud800"}` |
| `lone_low_surrogate` | `{"a":"\udc00"}` |
| `nul_escape` | `{"a":"\u0000"}` |
| `raw_control_character` | `{"a":"\n"}` |
| `leading_byte_order_mark` | `\ufeff{"a":"1"}` |
| `trailing_comma` | `{"a":"1",}` |
| `empty_member_name` | `{"":"1"}` |
| `invalid_utf8_in_a_string` | `{"a":"\xff"}` |
| `overlong_utf8_in_a_string` | `{"a":"\xc0\x80"}` |
| `nested_129_levels` | `[` x 129 then `]` x 129 |

<!-- cj-reject: whitespace_between_members=7b2261223a202231227d -->
<!-- cj-reject: trailing_newline=7b2261223a2231227d0a -->
<!-- cj-reject: members_out_of_order=7b2262223a2231222c2261223a2232227d -->
<!-- cj-reject: escaped_ordinary_character=7b2261223a225c7530303431227d -->
<!-- cj-reject: escaped_solidus=7b2261223a225c2f227d -->
<!-- cj-reject: uppercase_hex_escape=7b2261223a225c7530304539227d -->
<!-- cj-reject: escaped_non_ascii_character=7b2261223a225c7530306539227d -->
<!-- cj-reject: escaped_control_with_wrong_spelling=7b2261223a225c7530303061227d -->
<!-- cj-reject: escaped_surrogate_pair=7b2261223a225c75643833645c7564653030227d -->
<!-- cj-reject: a_json_number=7b2261223a317d -->
<!-- cj-reject: a_float=7b2261223a312e357d -->
<!-- cj-reject: duplicate_member=7b2261223a2231222c2261223a2232227d -->
<!-- cj-reject: duplicate_member_escaped=7b2261223a2231222c225c7530303631223a2232227d -->
<!-- cj-reject: member_name_uppercase=7b2241223a2231227d -->
<!-- cj-reject: member_name_with_dot=7b22612e62223a2231227d -->
<!-- cj-reject: lone_high_surrogate=7b2261223a225c7564383030227d -->
<!-- cj-reject: lone_low_surrogate=7b2261223a225c7564633030227d -->
<!-- cj-reject: nul_escape=7b2261223a225c7530303030227d -->
<!-- cj-reject: raw_control_character=7b2261223a220a227d -->
<!-- cj-reject: leading_byte_order_mark=efbbbf7b2261223a2231227d -->
<!-- cj-reject: trailing_comma=7b2261223a2231222c7d -->
<!-- cj-reject: empty_member_name=7b22223a2231227d -->
<!-- cj-reject: invalid_utf8_in_a_string=7b2261223a22ff227d -->
<!-- cj-reject: overlong_utf8_in_a_string=7b2261223a22c080227d -->
<!-- cj-reject: nested_129_levels=5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d -->

- Member names, when a map is encoded, follow the same `[a-z0-9_]` rule, so user data is
  never a map key (a key such as `user.theme` is refused), and an integer key is its
  decimal string (a negative key fails the name rule). Binary data in a payload is a
  base64 string newtype, never a byte sequence.
- Implementations pin one canonicalization crate and must produce identical
  bytes on the cross-implementation vectors of C.14.

### C.1.3 Registries

| Registry | Values |
| --- | --- |
| `protocol_version` | `1` |
| `suite_id` | `1`: see C.1.4 |
| `object_type` (AEAD objects) | `1` command envelope, `2` snapshot |
| `actor_type` | `1` user, `2` system, `3` importer, `4` agent |
| `membership_action` | `1` add, `2` revoke |
| `reason` (epoch record) | `1` genesis, `2` revocation cutover, `3` grant, `4` forced rotation |
| `kem_id` | `0x0020` DHKEM(X25519, HKDF-SHA256) |
| `artifact_kind` | `1` attachment, `2` source batch part (C.9); `3` and `4` are reserved and never produced (they were source record and parser run before spec-version 32: a record and a run belong to their batch's parts) |

### C.1.4 Cryptographic suite 1

| Role | Algorithm |
| --- | --- |
| Hash | SHA-256 |
| MAC | HMAC-SHA256 |
| Key derivation | HKDF-SHA256 in Expand-only use on a uniformly random 32-byte key ([RFC 5869](https://www.rfc-editor.org/rfc/rfc5869.html)) |
| AEAD | AES-256-GCM, 96-bit nonce, 128-bit tag |
| Key encapsulation | [HPKE](https://www.rfc-editor.org/rfc/rfc9180.html) base mode, DHKEM(X25519, HKDF-SHA256) `kem_id 0x0020`, HKDF-SHA256 `kdf_id 0x0001`, AES-256-GCM `aead_id 0x0002` |
| Signature | Ed25519 ([RFC 8032](https://www.rfc-editor.org/rfc/rfc8032.html)), always verified with strict verification (`verify_strict` semantics: canonical `S`, small-order keys and points rejected) |

**Post-quantum posture (owner decision).** Suite 1 is classical. Every sealed-key
blob, membership record and epoch record carries `suite_id` and `kem_id`, so a
hybrid KEM (for example X-Wing, or ML-KEM-768 with X25519) can be introduced at a
later key epoch as a new `suite_id` without a format break. A membership record
carries the suite's `kem_id` and a suite-typed, variable-length agreement public
key (`bytes(2048)`), and the device fingerprint covers `suite_id`, `kem_id` and
that key, so a hybrid KEM's larger public key enrolls with no new record layout.
All objects of one epoch use the single suite named in that epoch's record. A recipient that does
not implement the named suite fails with `UnsupportedSuite`; it never guesses.
Ciphertext already sealed under suite 1 is not retroactively protected against a
future quantum adversary; that limitation is accepted for v1.

### C.1.5 Canonical row encoding and primary key (`personal-cfo-t2s4b`)

One encoding of a database row is used everywhere a row is hashed: the write-set hash of
C.4, the replay-property hash that compares two replicas, and the simulator's equality
checks. It covers **every table of every class**; the write-set hash applies it to the
replicated rows only (class-2 rebuilds are excluded from that hash, not from the
encoding). It uses CBE1 (C.1.1).

**What the write set covers.** Exactly what Sync replicates, per the B.2 inventory:

- every table of Sync class 1, and each class-4 group that ADR 0074 Decision 5 routes to
  class 1 (the CLASS-0 manifest names them), with all of their columns, except the
  **folded children** below and `operation_log` (the command's own row);
- for each table whose B.2 disposition is `fields`, a **projection**: only the replicated
  fields B.2 names, as a logical record, so that a device-local or rebuilt column never
  enters a digest. These are `attachments` (`id`, `plaintext_size`, `mime_type`,
  `original_filename`, `created_at`; never `storage_id`, wrapped keys or nonces, and not
  the class-2 `ref_count`), `settings` (the `key` and `value` of the `user.` keys,
  never `device.*`). The household timezone is NOT a projection since
  schema version 61: it is a column of the fully captured class-1 `households` row, so
  `SetHouseholdTimezone` writes the `households` entry (and its `updated_at`, which moves only
  when the zone does), and `vault_metadata` has no replicated field.

**Folded children.** A replicated table that declares no primary key cannot be a write-set
entry of its own, because a rowid is not the same on two devices. Such a table is **folded
into a parent**: its rows are part of the parent's digest, and the parent is the only
write-set entry. The column-kind manifest names the mapping:

| Child table | Parent table | Child column naming the parent |
| --- | --- | --- |
| `ledger_postings` | `ledger_transactions` | `transaction_id` (the parent's `id`) |
| `attachment_links` | `attachments` | `attachment_id` (the parent's `id`) |

A parent that has folded children appends a **child section** to its `row_digest` message,
after its own columns: `u16 child_table_count ‖ for each child table, in raw-name order:
text(64) child_table ‖ u32 count ‖ for each child row: bytes(2^16) child_row`. A
`child_row` is `u16 column_count ‖ for each column of the child table, over **all** its
declared columns and never a rowid, sorted by the raw bytes of the name: text(64) name ‖
tagged value`. The child rows of one parent are sorted **bytewise by the `child_row` bytes themselves,
excluding the `bytes(2^16)` length prefix, lexicographically, with a shorter row first when
it is a prefix of another (the rule of C.4), and duplicates are kept**, so two identical
postings count twice and the digest is a multiset. Sorting by the length-prefixed form
gives a different order and therefore a different digest; a vector below fixes the order. A parent with no folded children has no child section, so its message is
exactly the one defined below. A parent whose manifest declares children always carries the
section, with a count of 0 when it has no child rows now. An insert, update or delete of
any child row changes the parent's digest, so the parent's write-set entry is present
(the state-difference rule); a child row whose parent does not exist is an error, never an
entry.

**Folded children are bounded and unordered.** The 2^16 child-row bound is a schema-time
guarantee like the key bound (a schema test checks the folded children's columns). The
digest is a multiset, so two replicas may hold the same rows in different rowid order and
still agree: **no reader of a folded child table may depend on row order**, and every query
over one orders by its content columns.

**Deleting and moving.** A command that deletes a parent removes all its folded children
in the same transaction (a foreign-key cascade or explicit deletes), and the parent's absent
digest stands for the whole group. A child left without a parent after apply fails the
command before commit, deterministically on every replica; it is never discovered at hash
time. A child whose parent column changes is in both the old and the new parent's digest, so
both parents are write-set entries, and a capture maps a child write to `OLD` and `NEW`
parent. Both paths have tests.

`provenance_links` is **not** in the write set: B.2 gives it the disposition `exclude`, like
`operation_log`, and the write set is exactly what Sync replicates.

Each value is tagged by its column's **declared kind**, taken from the column-kind
manifest, which lists every column of every table with a kind and is aligned with the
portable export's kinds (B, "Row encoding"). The tag does not depend on SQLite's runtime
storage class or type affinity, so affinity can never make two devices encode one value
differently:

| Tag | Kind | Stored as | Encoding after the tag byte |
| --- | --- | --- | --- |
| `0` | any kind | NULL | nothing |
| `1` | `int` | INTEGER | `i64` |
| `2` | `text` | TEXT | `text(2^24)` (valid UTF-8; invalid UTF-8 is an error) |
| `3` | `uuid` | BLOB of exactly 16 bytes | the 16 raw bytes |
| `4` | `bytes` | BLOB | `bytes(2^24)` |

A stored value whose storage class does not match its declared kind (a TEXT in an `int`
column, a BLOB of another length in a `uuid` column, and so on) is an error, never
coerced. A REAL value has no tag and is an error: no table has a REAL column, and a test
proves it from the schema. A column absent from the manifest, or a manifest column absent
from the table, is an error. The digests are:

- `primary_key` is the concatenation, in the table's declared primary-key column order, of
  each key column's tagged value (tag byte, then the value). It is at most 256 bytes; a
  longer key is an error and is never truncated. Each tagged value is self-delimiting, so
  the concatenation is unambiguous for a table whose key columns are fixed.
- `row_digest` of a row that exists is `SHA-256(label "dohflow/sync-row/v1" ‖ text(64)
  table ‖ u16 column_count ‖ for each column: text(64) name ‖ tagged value)`, with the
  columns sorted by the **raw bytes of their names** (not by their position in the table,
  which a table rebuild may change). Every column the manifest lists for the table, or for
  its projection, is included; a parent with folded children then appends its child
  section (above). A class-1 table contains only class-1 columns (a schema
  test checks every class-1 table against CLASS-0), and a projection lists only replicated
  fields, so no device-local (class-3) or rebuild-timing (class-2) value ever enters a
  digest.
- `row_digest` of a row a command **deleted** (it existed before, it does not exist after)
  is `SHA-256(label "dohflow/sync-row-absent/v1" ‖ text(64) table ‖ bytes(256)
  primary_key)`, so a deletion changes the write-set hash and is distinguishable from a
  row that was not touched.
- **The write set is a state difference, not a record of writes.** It is exactly the
  class-1 rows whose final state differs from their state before the command: a row
  created, a row whose digest changed, and a row deleted. A no-op `UPDATE`, an `INSERT OR
  IGNORE` that hits an identical row, and a delete followed by a re-insert of identical
  columns are **not** in the set, so two engine builds, or a trigger-based and a
  diff-based capture, compute the same set. A row inserted and deleted inside the same
  command is not in the set, and a row touched several times appears once, with its final
  state. An update that changes a primary key is a deletion of the old key plus the
  presence of the new key. Rows changed by foreign-key actions (cascaded deletes and
  updates) are included exactly like direct writes, and a test covers a cascade.
- **Keys are never SQLite's to assign.** Every class-1 table declares an explicit primary
  key whose values the command supplies; none relies on an implicit rowid, and no
  `INTEGER PRIMARY KEY` or `AUTOINCREMENT` key is left for SQLite to allocate, because a
  rowid is not the same on two devices. Every class-1 key fits the 256-byte limit by
  construction (a bounded column width, checked by a schema test), so the limit is a
  schema-time guarantee and not a runtime failure that strands a command.
- A value that lives in a class-3 table and is not part of a B.2 projection is outside
  every write set: a divergence there is invisible to the fork check by design. The
  command that sets such a value carries it in its payload, and apply writes exactly the
  payload value, never something derived from local state.
- **Declared-kind validation is mandatory before Sync.** Before a vault's genesis (and
  as a local health check), the declared-kind check runs over every covered row. A stored
  value whose storage class disagrees with its kind blocks Sync as a typed state and is
  repaired by a reviewed migration that rewrites the value to its kind; it is never
  coerced at hash time. Otherwise a legacy mismatch would leave every later command that
  touches the row unhashable. The check is an acceptance criterion of the genesis bead
  (`personal-cfo-1cltt`) and is tested with one seeded mismatch per kind.
- The schema tests this text promises (no REAL column in a covered table, **every
  replicated table declares a supplied primary key or is listed as a folded child with its
  parent column**, key width of at most 256 bytes, class-1 tables hold only class-1
  columns, the manifest lists exactly each table's columns) are delivered by part 5b.
- The `operation_log` row of the command itself is not in the write set: it carries the
  write-set hash.
- The digests are bound to the schema version: the column set is the one the manifest
  lists for the `schema_version` in the envelope header. A receiver at another schema
  version does not apply the envelope and enters the ADR 0074 Decision 3
  update-required state; the hash is never skipped or recomputed over a different column
  set.

The two labels differ in their length prefix and in content, and neither can be parsed as
the other. Known-answer vectors, derived independently by the contract script
`scripts/tests/row-digest-contract.test.sh` (`table = tags`; `id` is a `uuid` column
holding the 16 bytes of `0198c2c1-5f0a-7c3d-8a4e-9b1d00000011`; `name` is a `text` column
holding `trip é`; `color` is a `text` column holding NULL; `sort_order` is an `int` column
holding `-7`; the first five markers below). The last four markers cover a parent with
folded children: the parent
is a `ledger_transactions` row with `id` the 16 bytes of
`0198c2c1-5f0a-7c3d-8a4e-9b1d00000021` and `memo` `split`; its children are three
`ledger_postings` rows over the same `transaction_id`, two identical (account
`...0031`, `-500`, `USD`, exponent `2`, `2026-10-17`) and one other (account `...0032`,
`1000`); `child_row_a` and `child_row_b` are the two distinct child encodings, and the
duplicate shows that the multiset keeps both copies (`parent_message` and `parent_digest`
are the parent's message, with its child section, and its digest). The last three markers
fix the child **sort order**: an `attachments` parent with two `attachment_links` rows
whose shorter encoding sorts after the longer one lexicographically (`entity_id` `...4a`
with entity kind `transaction_document`, and `entity_id` `...4b` with kind `tx`);
`order_digest` is the digest with the correct order (the longer row first),
`order_wrong_digest` the digest an implementation gets by sorting the length-prefixed
form, and the two differ:

<!-- row-vector: primary_key=030198c2c15f0a7c3d8a4e9b1d00000011 -->
<!-- row-vector: row_message=0013646f68666c6f772f73796e632d726f772f76310000000474616773000400000005636f6c6f7200000000026964030198c2c15f0a7c3d8a4e9b1d00000011000000046e616d6502000000077472697020c3a90000000a736f72745f6f7264657201fffffffffffffff9 -->
<!-- row-vector: row_digest=2f155b98841dc8b10bc71e369ee216022f9c15ef56a27b5165b36cb220d7b601 -->
<!-- row-vector: absent_message=001a646f68666c6f772f73796e632d726f772d616273656e742f7631000000047461677300000011030198c2c15f0a7c3d8a4e9b1d00000011 -->
<!-- row-vector: absent_digest=6d5ad824c2f6c542d09ce9250916c0135574503f89d8719c90292aac69347285 -->
<!-- row-vector: child_row_a=00060000000863757272656e637902000000035553440000001163757272656e63795f6578706f6e656e74010000000000000002000000116c65646765725f6163636f756e745f6964030198c2c15f0a7c3d8a4e9b1d000000310000000b6d696e6f725f756e69747301fffffffffffffe0c0000000c706f7374696e675f64617465020000000a323032362d31302d31370000000e7472616e73616374696f6e5f6964030198c2c15f0a7c3d8a4e9b1d00000021 -->
<!-- row-vector: child_row_b=00060000000863757272656e637902000000035553440000001163757272656e63795f6578706f6e656e74010000000000000002000000116c65646765725f6163636f756e745f6964030198c2c15f0a7c3d8a4e9b1d000000320000000b6d696e6f725f756e6974730100000000000003e80000000c706f7374696e675f64617465020000000a323032362d31302d31370000000e7472616e73616374696f6e5f6964030198c2c15f0a7c3d8a4e9b1d00000021 -->
<!-- row-vector: parent_message=0013646f68666c6f772f73796e632d726f772f7631000000136c65646765725f7472616e73616374696f6e730002000000026964030198c2c15f0a7c3d8a4e9b1d00000021000000046d656d6f020000000573706c697400010000000f6c65646765725f706f7374696e677300000003000000b400060000000863757272656e637902000000035553440000001163757272656e63795f6578706f6e656e74010000000000000002000000116c65646765725f6163636f756e745f6964030198c2c15f0a7c3d8a4e9b1d000000310000000b6d696e6f725f756e69747301fffffffffffffe0c0000000c706f7374696e675f64617465020000000a323032362d31302d31370000000e7472616e73616374696f6e5f6964030198c2c15f0a7c3d8a4e9b1d00000021000000b400060000000863757272656e637902000000035553440000001163757272656e63795f6578706f6e656e74010000000000000002000000116c65646765725f6163636f756e745f6964030198c2c15f0a7c3d8a4e9b1d000000310000000b6d696e6f725f756e69747301fffffffffffffe0c0000000c706f7374696e675f64617465020000000a323032362d31302d31370000000e7472616e73616374696f6e5f6964030198c2c15f0a7c3d8a4e9b1d00000021000000b400060000000863757272656e637902000000035553440000001163757272656e63795f6578706f6e656e74010000000000000002000000116c65646765725f6163636f756e745f6964030198c2c15f0a7c3d8a4e9b1d000000320000000b6d696e6f725f756e6974730100000000000003e80000000c706f7374696e675f64617465020000000a323032362d31302d31370000000e7472616e73616374696f6e5f6964030198c2c15f0a7c3d8a4e9b1d00000021 -->
<!-- row-vector: parent_digest=c31659d4006d3c4609c0b9d330c0d45627160732eddf048b749ac1ee4048ac1c -->
<!-- row-vector: order_message=0013646f68666c6f772f73796e632d726f772f76310000000b6174746163686d656e74730002000000026964030198c2c15f0a7c3d8a4e9b1d00000041000000096d696d655f747970650200000009696d6167652f706e670001000000106174746163686d656e745f6c696e6b73000000020000008700040000000d6174746163686d656e745f6964030198c2c15f0a7c3d8a4e9b1d000000410000000a637265617465645f6174020000000a323032362d31302d313700000009656e746974795f6964030198c2c15f0a7c3d8a4e9b1d0000004a0000000b656e746974795f6b696e6402000000147472616e73616374696f6e5f646f63756d656e740000007500040000000d6174746163686d656e745f6964030198c2c15f0a7c3d8a4e9b1d000000410000000a637265617465645f6174020000000a323032362d31302d313700000009656e746974795f6964030198c2c15f0a7c3d8a4e9b1d0000004b0000000b656e746974795f6b696e6402000000027478 -->
<!-- row-vector: order_digest=6b1d556830b76a329b6b35bcb605f5f4267d906bc62da24d9b085a269faf5cfb -->
<!-- row-vector: order_wrong_digest=a1ad1405a7e7474e666d7f5a2cc74945bdeae13bacd2864b8656555ff98c5f69 -->

## C.2 Keys and secrets

| Secret | Size | Lifetime and custody |
| --- | --- | --- |
| Sync epoch root `K_e` | 32 random bytes | One per key epoch; sealed only to enrolled devices; never used directly as an AEAD key; distinct from the vault DEK |
| Tag secret `S` | 32 random bytes | **Non-rotating**, created at Sync genesis, sealed to each device together with `K_e` and re-sealed unchanged at every epoch. It is an equality-tag key, not a confidentiality key. |
| Device signing key | Ed25519 | One per enrollment of a device in a vault; generated in platform-neutral Rust and wrapped at rest by the OS keystore |
| Device agreement key | the suite's KEM key pair (X25519 in suite 1) | One per enrollment of a device in a vault, independent of the signing key |

The two device keys are generated independently and are not derived from a
common seed. A device holds one signing key and one agreement key per enrollment of
it in a vault, never one pair shared across vaults: a shared pair would give every
vault the same fingerprint, so two vaults' membership chains would be linkable and
an enrollment's fingerprint would not be its own (no two enrollments may share a
fingerprint, below). Hardware P-256 keys are not protocol keys. Key material lives in
zeroizing protected buffers in Rust, is loaded only when needed, and **never
crosses the IPC boundary** to the frontend.

**Device key custody (rules; platform behavior is unverified until
`personal-cfo-1zb` exists).** Device private keys and the nonce-counter state
never roam, sync or restore across devices, because two devices sharing a
fingerprint would reuse GCM nonces. The implementing bead must satisfy, per
platform: Apple, `kSecAttrSynchronizable` false and a `ThisDeviceOnly`
accessibility class; Windows, a local-machine or non-roaming credential store;
Android, a restored wrapped blob is detected and treated as `NonceStateLost`;
Linux, the Secret Service, failing with a typed error when it is absent, and
never falling back to plaintext storage. These requirements are carried into
the acceptance criteria of `personal-cfo-1zb`.

`device_key_fingerprint` is a 32-byte value, defined in C.3, that commits to
**both** public keys, the suite and the KEM id. No two enrollments may share a
fingerprint.

## C.3 Derivations

Every derived value is computed over CBE1 bytes. `‖` below means the fields are
encoded in the order shown with the kinds of C.1.1. `Expand(K, info)` is
HKDF-SHA256-Expand with PRK `K` and output length 32.

| Value | Derivation |
| --- | --- |
| `device_key_fingerprint` | `SHA-256(label "dohflow/device-fpr/v1" ‖ u16 suite_id ‖ u16 kem_id ‖ key32 ed25519_pk ‖ bytes(2048) kem_public_key)` |
| AEAD key `K_{e,d,t}` | `Expand(K_e, label "dohflow/sync-aead/v1" ‖ u16 protocol_version ‖ uuid vault_id ‖ u64 key_epoch ‖ fingerprint ‖ u8 object_type)` |
| `nonce_domain` | first 4 bytes of `SHA-256(label "dohflow/sync-nonce/v1" ‖ uuid vault_id ‖ u64 key_epoch ‖ fingerprint ‖ u8 object_type)` |
| GCM nonce | `nonce_domain` (4 bytes) then `u64 invocation_counter` (8 bytes) |
| Tag key | `Expand(S, label "dohflow/sync-idem-tag-key/v1" ‖ uuid vault_id)` |
| `idempotency_key_tag` | `HMAC-SHA256(tag key, label "dohflow/sync-idem-tag/v1" ‖ uuid canonical_idempotency_key)` |
| `immutable_metadata_commitment` | `SHA-256(label "dohflow/sync-meta-commit/v1" ‖ uuid command_id ‖ uuid correlation_id ‖ opt(uuid) causation_id ‖ u8 actor_type ‖ text(256) actor_id ‖ uuid idempotency_key ‖ i64 issued_at ‖ uuid device_id)` |
| Key commitments | `SHA-256(label "dohflow/sync-epoch-key-commit/v1" ‖ key32 K_e)` and `SHA-256(label "dohflow/sync-tag-key-commit/v1" ‖ key32 S)` |
| `sync_artifact_id_e` (first publication, source batch part) | `HMAC-SHA256(Expand(K_e, label "dohflow/sync-artifact-address/v1" ‖ uuid vault_id), storage_id_raw)`, where `storage_id_raw` is the part's 32-byte local address (below) |
| `sync_artifact_id_e` (first publication, attachment) | `HMAC-SHA256(Expand(K_e, label "dohflow/sync-attachment-address/v1" ‖ uuid vault_id), storage_id_raw ‖ uuid attachment_id)`, where `storage_id_raw` is the attachment's 32-byte local address (below) and `attachment_id` is its logical id (C.9 seals the same id into the plaintext) |
| `sync_artifact_id_{e+1}` (re-address at a key-changing epoch) | `HMAC-SHA256(Expand(K_{e+1}, label "dohflow/sync-artifact-readdress/v1" ‖ uuid vault_id ‖ u64 key_epoch_{e+1}), digest sync_artifact_id_e)` |
| Artifact object key | `Expand(K_e, label "dohflow/sync-artifact-object/v1" ‖ u16 protocol_version ‖ uuid vault_id ‖ u64 key_epoch ‖ digest sync_artifact_id)` |
| Artifact manifest commitment | `SHA-256(label "dohflow/sync-artifact-manifest/v1" ‖ list(digest, N) of the ids in strictly ascending byte order)`, with `N` = 4096 for an envelope's delta manifest and `N` = 2^20 for a snapshot's full closure. The label and the bytes are the same for both (a CBE1 list count is a `u32`); only the bound a producer and a receiver enforce differs. |
| Artifact binding commitment | `SHA-256(label "dohflow/sync-artifact-binding/v1" ‖ list(digest, N) of the ciphertext_sha256 of each artifact, one per id of the manifest list, in that list's strictly ascending id order)`, with the same `N` as the manifest commitment. `ciphertext_sha256` is the SHA-256 of the AEAD output a container carries (its `ciphertext` field, tag included), the value an `ArtifactReceiptV1` carries; never a transport or blob plaintext digest. It is one sync-core function, which the service calls too. **An empty list** has the commitment `SHA-256(label ‖ u32 0)` (the vector `artifact_binding_commitment_empty`), which is not the empty manifest commitment: the labels differ. It is the value of field 18 for the genesis snapshot and for any snapshot whose closure is empty; an envelope without artifacts carries neither field 17 nor field 18 (C.4). `artifact_binding_commitment_2` pins the preimage for two hashes (`0x11` and `0x22` repeated 32 times, in that order). |
| `canonical_envelope_digest` | `SHA-256(label "dohflow/sync-envelope-digest/v1" ‖ u32 len ‖ header bytes ‖ u64 len ‖ ciphertext)` |

`issued_at` is a signed 64-bit count of microseconds since the Unix epoch, UTC.
`canonical_idempotency_key` is the 16 raw bytes of the key's UUID (C.5).
`K_e` and `S` are uniformly random, so Expand-only use is sound; the labelled,
versioned context provides domain separation.

**Artifact addresses.** `storage_id_raw` is the artifact's address as 32 raw bytes, never as text.
For an attachment it is the 32 bytes of the `HMAC-SHA256(addr_subkey, plaintext)` output of which the
local `StorageId` is the lowercase hex form (ADR 0023), and the hex string itself is never hashed. For a
source batch part it is `HMAC-SHA256(addr_subkey_batch, the part's blob bytes)` (C.9), where
`addr_subkey_batch` is derived from the vault DEK as `addr_subkey` is, with the info string
`personal-cfo/source-batch-addressing/v1`. Each device has its own DEK, so only the device that first
publishes an artifact can compute its first id. **Re-addressing therefore chains**: every member of
epoch `e+1` holds `sync_artifact_id_e` in its local mapping, so any member can compute
`sync_artifact_id_{e+1}` from it and `K_{e+1}` without the origin's DEK and without fetching anything,
while a device that knows `sync_artifact_id_e` but not `K_{e+1}` (a revoked device, the service)
cannot link the two ids. A guessed plaintext cannot confirm an artifact's presence: the first id is
keyed under the DEK and then under `K_e`. A client stores no address input; it keeps the ids.

**An attachment's first id names its logical id.** C.9 seals the attachment's id into the plaintext
(its `logical_metadata` carries `attachment_id`), so the address of an attachment is a function of
the attachment id as well as the bytes: `storage_id_raw ‖ uuid attachment_id` is the HMAC message
(the table above). An address that named the bytes alone would let one address carry two plaintexts:
a shred followed by a re-import of the same bytes gives a new `attachment_id` at the same
`storage_id_raw` in the same epoch, and a second plaintext under one address's key and zero nonce is
exactly what the fixed-plaintext rule of C.9 forbids. The same bytes under two attachment ids are two
addresses (vectors `attachment_artifact_id_epoch1` and `attachment_artifact_id_epoch1_other_id`). A
source batch part keeps the bytes-only address: its blob carries the batch and record ids, so the
plaintext is a function of the address. Only the producer ever computes a first id (a receiver cannot
without the origin's DEK), so no receiver, decoder or engine rule changes; re-addressing is unchanged.
The `artifact_id_epoch1` vector below uses the bytes-only derivation: the sample artifact exercises
sealing and opening, which do not check how an address was derived.

## C.4 AEAD objects: envelopes and snapshots

### Clear header

The header is the AAD of the object's AEAD. Its fields, in order:

| # | Field | Kind | Notes |
| --- | --- | --- | --- |
| 1 | label `dohflow/sync-header/v1` | `label` | |
| 2 | `protocol_version` | `u16` | `1` |
| 3 | `vault_id` | `uuid` | |
| 4 | `key_epoch` | `u64` | |
| 5 | `object_type` | `u8` | `1` envelope or `2` snapshot |
| 6 | `object_id` | `uuid` | the immutable `command_id`, or the snapshot id |
| 7 | `idempotency_key_tag` | `opt(digest)` | present for an envelope, absent for a snapshot |
| 8 | `immutable_metadata_commitment` | `opt(digest)` | present for an envelope, absent for a snapshot |
| 9 | `device_id` | `uuid` | |
| 10 | `device_key_fingerprint` | `fingerprint` | |
| 11 | `nonce_domain` | 4 raw bytes | |
| 12 | `invocation_counter` | `u64` | at most `2^32 - 1` |
| 13 | `base_seq` | `u64` | |
| 14 | `payload_schema_version` | `u32` | |
| 15 | `engine_version` | `text(64)` | |
| 16 | `schema_version` | `u32` | the vault schema version of the producer |
| 17 | `artifact_manifest_commitment` | `opt(digest)` | an envelope: the delta manifest commitment, present **only when the delta manifest is non-empty** (absent otherwise; at most 4096 ids); a snapshot: always present, the commitment of its full closure even when that closure is empty (at most 2^20 ids, C.3) |
| 18 | `artifact_binding_commitment` | `opt(digest)` | present exactly when field 17 is present: an envelope with a non-empty delta manifest, and always for a snapshot (its value for an empty closure is the commitment of the empty list, C.3 and the vector `artifact_binding_commitment_empty`; an envelope with an empty delta carries neither field). It commits to the ciphertext SHA-256 of every artifact of field 17's list, in that list's order (C.3), so the artifact bytes a replica must accept are fixed by the sealed object and not by whatever the service serves for an id |

The service-assigned `seq` is **not** in the header: it does not exist until the
service accepts the already sealed object, and the service binds it to the
immutable `object_id` in its append-only log. Any epoch, type, fingerprint,
domain, counter, tag, commitment or field mismatch fails closed.

### Container

`magic "DFSY"` (4 ASCII bytes), `u16 container_version = 1`, `u32 header_len`,
the header, `u64 ciphertext_len`, then the ciphertext (the AES-256-GCM output
including its tag). A parser rejects any other length, any trailing byte, and an
unsupported container version.

### Encryption

The key is `K_{e,d,t}` for the object's epoch, device and type, and the nonce is
`nonce_domain ‖ invocation_counter`. The AAD is the header bytes. An exact-byte
retransmission reuses the saved ciphertext; a crash or a changed retry **burns**
the counter, and the next encryption uses the next counter value.

### Receiver checks

After authenticated decryption, and before any apply, rebase, queue or accepted-
index reconciliation, a receiver:

1. recomputes `idempotency_key_tag` from the plaintext's `idempotency_key` and
   `immutable_metadata_commitment` from the plaintext's complete metadata, and
   requires both to equal the header fields; a separately tampered clear field
   already fails AEAD authentication, because the header is the AAD, and the
   ciphertext and a diagnostic record are retained;
2. checks that `device_id` and `device_key_fingerprint` belong to the same member
   of the membership chain at the object's epoch;
3. for an envelope, requires a UUIDv4 idempotency key (C.5);
4. checks the manifest commitment rule of header field 17: the plaintext's delta
   manifest is strictly ascending and duplicate-free and holds at most 4096 ids (a snapshot's
   closure at most 2^20, C.3, enforced by the snapshot opener, which also recomputes fields 17 and 18
   from `manifest.json`), and the header's commitment
   is its commitment, or both are empty and the header field is absent. A header that
   carries a commitment for an empty delta manifest (even the commitment of the empty
   list) is refused, because it would be a second valid encoding of the same envelope
   with a different `canonical_envelope_digest`. Field 18 follows the same rule: the plaintext
   carries, for every id of the delta manifest, the `ciphertext_sha256` bound to it; the header's
   field 18 is the binding commitment of those hashes in the ids' order, or both are empty and the
   field is absent (a header that carries field 18 without field 17, or the reverse, is refused);
5. checks that the header's `object_id` is the plaintext's `command_id`, that its
   `device_id` is the plaintext's `device_id`, and that its `nonce_domain` is the one
   derived (C.3) for its epoch, device fingerprint and object type;
6. for an envelope, requires `issued_at` to lie within 1970-01-01T00:00:00Z and
   9999-12-31T23:59:59.999999Z: from `0` to `253_402_300_799_999_999` microseconds since the Unix
   epoch, inclusive. Outside it the envelope is invalid (`IssuedAtOutOfRange`): nothing
   legitimate predates the epoch (an earlier stamp is a broken device clock, and refusing it here
   with a typed reason beats an unclassified stall), every stored `*_at` column then stays an
   RFC 3339 text that orders as text, and `apply` and the derived-id mint (whose UUIDv7 timestamp
   holds no negative count) never meet an instant they cannot represent. The receiver check, the
   apply check and the id mint read one bound.

### Envelope plaintext (`EnvelopePlaintextV1`)

`label "dohflow/sync-envelope-plaintext/v1" ‖ uuid command_id ‖ uuid
correlation_id ‖ opt(uuid) causation_id ‖ u8 actor_type ‖ text(256) actor_id ‖
uuid idempotency_key ‖ i64 issued_at ‖ uuid device_id ‖ digest write_set_hash ‖
list(digest sync_artifact_id ‖ digest ciphertext_sha256, 4096) delta_manifest ‖
bytes(2^24) payload`. The delta manifest is in strictly ascending byte order of the ids, like
every manifest list; each item is an id followed by the `ciphertext_sha256` the producer bound to it (C.3, C.9).
The ids and the hashes travel only inside this encrypted plaintext: the sidecar the service
stores stays the ids alone, so its bounds are unchanged.

`payload` is canonical JSON (C.1.2). Together with the header, the envelope
therefore carries the complete original `CommandMeta` (`command_id`,
`idempotency_key`, `issued_at`, `correlation_id`, `causation_id`, `device_id`,
plus `actor_type` and `actor_id`), the payload, schema and engine versions, the
class-1 write-set hash, `base_seq`, and the immutable `object_id`. The optional
post-acceptance `seq` is carried only by the service's response and index.

`write_set_hash` is `SHA-256(label "dohflow/sync-writeset/v1" ‖ u32 count ‖ for
each touched class-1 row: text(64) table ‖ bytes(256) primary_key ‖ digest
row_digest)`. The count is at most `2^20`, and each `(table, primary_key)` pair
appears at most once (a duplicate is `MalformedObject`). Rows sort by the **raw bytes** of the
table name, then by the raw bytes of the primary key, bytewise lexicographically
with a shorter value first when it is a prefix of the other; they do not sort by
their length-prefixed encodings. The primary key's bytes are the C.1.5 tagged
encoding, never the SQL value, so a negative integer key (two's complement) sorts after a
positive one; that order is deterministic and is the order. `row_digest`
is the SHA-256 of the row's one canonical binary encoding, which
is defined in C.1.5, as is the `primary_key` encoding and the digest of a deleted row.
The set of rows is the C.1.5 state difference: the class-1 rows whose final state differs
from their state before the command. Class-2 rebuilds are excluded, and so is the command's
own `operation_log` row.

### Push and producer rules

The service stores sealed objects it cannot read, so it can refuse a push for what the header
and the chain show, but not for anything that needs the plaintext. An envelope sealed
inconsistently by a buggy or partly failed producer would otherwise be accepted at a sequence
number and fail the receiver checks on every replica at that position, stopping the whole
vault. The two sides therefore share the work, and between them leave no class of inconsistency
unchecked.

The service MUST work in this order: **parse, then the replay lookup of C.10, then the rest**.
First it parses the container and header strictly (grammar, the dual-identity shape, the counter
cap, the `engine_version` grammar, a ciphertext of at least a GCM tag), refuses an object over the
envelope size cap and a snapshot pushed as a command envelope, requires `vault_id` to be the
routed vault, and computes `canonical_envelope_digest` itself from the received bytes. It then
does the replay lookup of C.10; an exact retry of an accepted envelope returns its original `seq`
even if its device has since been revoked or replaced (after `NonceStateLost`, or a restore) and
even with an old `key_epoch`. Only for an identity the index does **not** know does it go on to
require `device_id` and `device_key_fingerprint` to be one currently authorized member of the
chain, `nonce_domain` to be the one derived (C.3) for the epoch, fingerprint and object type,
`key_epoch` to be the epoch in force, and the nonce-reuse backstop above to hold.

The producer MUST, in this order: (1) apply the command locally and commit the op-log row,
before encrypting; (2) reserve the next counter of the sealing context ("The counter is reserved
at the seal", below) and seal with it; (3) before it uploads, open the
sealed object it is about to send through the
**receiver path** (the AEAD key derived from the expected vault id, key epoch and its own
fingerprint from the chain, the nonce built from the header's nonce domain and counter; never the
sealing code's key object and never the plaintext it still holds), decode the plaintext, and run
the receiver checks above on that header and plaintext, and stage 9 of "When an envelope is found
invalid" against its own local artifacts. It MUST NOT upload on any failure; the
command stays in its outbox with a typed error and is not retried in a loop, because the failure
is a producer bug; the change is committed on this device only and cannot sync, and the user is
told exactly that. (4) It persists the verified object with its outbox entry, and (5) uploads by
that object only. The bytes verified are the bytes uploaded: the upload is by the verified object,
never by raw bytes plus an approval. A crash between (2) and (4) re-seals with a fresh counter and
never reuses the old one; after an application update the command is re-sealed with a new counter
and verified again.

**The counter is reserved at the seal.** Step (2) reserves the counter when the envelope is
sealed and not before: the register advance is committed, then the witness is advanced, and only
then is the counter used ("Counter register and nonce state", below). The advance is a
transaction of its own under the vault's writer lock. It is not part of the transaction that
commits the op-log row, and an outbox entry that is not sealed holds no counter. The local apply
of step (1) therefore neither reads nor writes the counter register or the witness's counter
entries, and a register or witness failure at the reservation (`NonceStateLost`, the cap, a
witness that cannot be reached) stops the seal; it does not refuse or undo the local apply: the
command stays applied and stays in the outbox, unsealed. The sealing context is the one in force
at the seal (the vault, the key epoch in force, the sealing device's fingerprint, the envelope
object type), which need not be the one in force when the command was applied. One reservation
seals at most one envelope, and every seal has its own: a re-seal for any reason (a crash before
step 4, a rebase onto a new base, an application update, a new epoch, a new device key) reserves
again and never reuses a counter. Step (5), and every later send of the same entry, sends the
bytes persisted at step (4) and reserves nothing.

**The check set is versioned with `engine_version`.** Every replica that applies an envelope has
the same `engine_version` (C.13), and the receiver checks are part of what that string names: a
change to what the checks accept is an `engine_version` change. Two replicas that both evaluate
a log position therefore run the same checks, which keeps "this envelope is invalid" a fact the
whole vault agrees on. (A device registry that never decrypts is not part of that agreement.)

A replica that finds an authenticated envelope at position `N` failing the receiver checks is in
the typed state `AuthenticatedEnvelopeInvalid` (C.11): it applies nothing at or past `N`, it does
not push (any push would need a base at or past `N`), it keeps its outbox, and it surfaces the
position, the command and the sealing device. It is neither a fork nor a retryable error. The
position is identified by `(seq, canonical_envelope_digest)`: the same position with a different
digest is a fork of the log (`ProtocolFork`).

**When an envelope is *found invalid*.** The void rules (ADR 0074 Addendum D) depend on a
replica's own verdict, so the verdict must be the same on every replica, however far each has
verified beyond the position being judged. A replica finds the envelope at position `N` invalid,
or cannot yet judge it, by this sequence of stages, in this order:

1. **The container or header does not parse: invalid.** No key or chain condition: it is
   deterministic from the bytes alone, every replica at one `engine_version` parses identically,
   and there is no `key_epoch` or device to gate on.
1b. **The header names another vault than the replica's own: invalid.** No key or position
   condition: the replica knows its vault from its chain.
1c. **The header's `engine_version` is not the replica's own: update required, no verdict.**
   The receiver checks and the apply semantics are bound to the engine version (C.13), so a
   replica never judges an envelope of another version: not valid, not invalid, not determinable
   in the sense of waiting for a key or a position, but update-required (R40). This precedes every
   later stage (the position, the key, the membership, the AEAD, the decode, the checks), so a
   replica of version E' cannot find invalid what version E finds valid, and a void can never
   split a vault by version. It applies equally to a failed apply: an outcome formed at a foreign
   version is not a verdict.
2. **The position is not yet known: not determinable.** The replica judges position `N` only
   after it has processed the log in order up to `N` and verified the newest epoch record
   positioned before it (C.7: epoch records are positioned log objects). **"Before" is strict:**
   a record installed at log head `h` covers envelopes with `seq > h`, and an envelope at
   `seq = h` is still in the previous epoch, so the record to use is the newest with `h < seq`.
   That record fixes the
   *epoch in force at `N`* and the *membership version in force at `N`* (the head it names), and
   they are the same on every replica. If that record is not yet verified, the replica waits.
3. **A `key_epoch` other than the epoch in force at `N`, past or future: invalid.** Decided by
   position alone; it needs no key, and it does not matter whether a later epoch exists in the
   replica's chain.
4. **No verified key for that epoch: not determinable.** The key must have matched the epoch
   record's `key_commitment_ke` (C.3). Without it the replica cannot tell a bad envelope from a
   good one.
5. **The device is not a member at `N`, or the header restates another identity or nonce
   domain: invalid.** Membership is judged **at the position**: authorized as of the membership
   version in force at `N`, not as of the last head of the epoch and not as of the replica's
   newest verified head. A device granted after `N` is not a member at `N`, however far the
   replica has verified, and one revoked after `N` still is, so its earlier envelopes open for a
   replica catching up. (The producer's own seal-then-verify check judges against the head it
   seals at.)
6. **The ciphertext does not open under the key derived for that epoch, vault and device:
   invalid** (a flipped ciphertext or tag byte, a truncated ciphertext).
7. **The opened plaintext does not decode: invalid** (a producer fault).
8. **A receiver check of this section fails: invalid.**
9. **The closure (an envelope with a non-empty delta, C.9).** The delta names each artifact with the
   `ciphertext_sha256` its producer bound to it (header field 18, C.3). (a) *Not determinable* while any
   id in the delta is not yet held and verified: not yet fetched, undeliverable by the service
   (`ArtifactMissing`), or **delivered as bytes whose SHA-256 is not the one bound for that id**. The
   last is a fault of the service or the transport, not a fact about the envelope: the sealed object
   fixes which bytes are the artifact, and bytes that are not those are not it. These are retried, can
   end in the device state `ArtifactRebootstrapRequired` (C.11), and are never a basis to honor a void,
   so a member that references an id whose stored bytes are anything else cannot hold the vault at a
   position. (b) *Invalid* (`ArtifactClosureMismatch`) once every artifact in the delta is held and
   verified, and any of these holds:
   - the set equality of C.9 fails: the logical ids the delta's artifacts bind are not the logical ids
     the payload references;
   - a part index of a batch is missing or duplicated, or parts disagree on `batch_id` or
     `part_count`;
   - a source record the payload names is in no referenced batch, or in more than one;
   - bytes that match the bound hash but fail the outer AEAD, or an authenticated artifact that fails
     its own descriptor (length or plaintext digest), is of kind 3 or 4, or has malformed
     `logical_metadata`: the producer bound a hash of an artifact that is not valid, which is the
     producer's fault and voidable;
   - an id that the live closure at the preceding position holds with a hash other than the one
     bound (the live closure is the set of `(id, ciphertext_sha256)` pairs, C.9); a local mapping
     entry outside the live closure is a cache and never decides a verdict;
   - a batch whose parts decode but are not the canonical split of the batch (C.9 "Parts and the
     bounds": two parts carrying one record, an undecodable part, a part with no record, records out of
     order across parts, a part over `2^22`, a non-greedy split);
   - a source record id held by more than one batch of the delta, or by a delta batch and a different
     batch of the live closure at the preceding position (C.9);
   - or the delta binds a logical batch or attachment that the live closure at the preceding position
     (what a snapshot there would carry) already binds in this epoch to a different id (set) (C.9,
     one binding).

Otherwise the envelope is valid. **A not-determinable envelope is never a basis to honor a void.**
If it counted, a replica with a missing key or one that is behind would honor a void for a valid
envelope that every other replica applied, and the vault would split. A header that does not
parse at an accepted position means the service let through what its own checks should have
refused, which is equally deterministic from the bytes. The verdict class (valid, invalid, not
determinable) is the contract; the reason is informative. The public vectors of C.14
(`docs/architecture/vectors/envelope-invalid-v1.json`) pin every stage, including the version gate
taking precedence over each later defect.

### Counter register and nonce state

Each device owns a durable `next_counter` for every
`(key_epoch, device_key_fingerprint, object_type)` context. It persists the
advance **before** encrypting. The register has an independent anti-rollback
witness that a backup restore does not restore; a missing, restored or
inconsistent witness is `NonceStateLost`, and the client must not encrypt in
that context. It re-enrolls with a fresh device key pair and fingerprint, or
bootstraps a fresh epoch. **A register entry is never `0`**: the first advance of a context goes
to `1`, which is what lets the witness mean something by `0`. A context with no register entry
and a witness of exactly `0`, or none, is fresh. A witness of `1` or more with no register entry,
a register entry with no witness entry, and a register entry below the witness are each
`NonceStateLost`; a register entry at or above the witness is consistent (a crash between the
register advance and the witness advance), and the witness is raised to it. Each derived key has a cap of `2^32` invocations;
before the next invocation the client completes a fresh-key epoch rotation. The
service records the first `(key_epoch, fingerprint, object_type, nonce)` it
receives and accepts only an exact-byte retry afterwards, as a duplicate-detection
backstop and never as the security source. The same independent witness also
protects the newest verified membership head and the accepted epoch chain (C.6).

### Saved sealed snapshot

A snapshot's container can be up to 1 GiB, so the exact bytes sealed for a publish are a **file**,
never a database row, kept so that a retransmission of the same publish sends the same ciphertext
and burns no second counter. The device-local table `sync_saved_snapshot` holds the record that
names it (ids, the plaintext's SHA-256, the container's SHA-256 and length, the counter). The file's
lifecycle:

- **Path.** `sync/snapshots/<snapshot id as 32 lowercase hex digits>.snapshot`, in the `sync/`
  directory beside `vault.db`. Its temporary name is `.<same name>.tmp` in the same directory.
- **Write.** Atomic: to the temporary name, flushed to disk, renamed over the final name, and the
  directory flushed, so a crash leaves the old file or the new one whole. The register's record is
  written only after the file is.
- **Reuse.** Only when the record, the file's length and the file's SHA-256 all agree, the header
  still names the key epoch and device, and the register has advanced past the saved counter. A
  file that is missing or fails any check is not reusable: the publish reseals with a fresh
  counter and the record is replaced.
- **Dropped** once the publish is accepted (a re-snapshot published, a genesis installed), or when a
  genesis is refused as `VaultKnown`. Any other answer, `Unavailable` included, keeps the file: the
  client then resends exactly these bytes, because resealing the same snapshot id with a new
  counter would be a different byte string and an `ObjectConflict`.
- **Replaced** when a seal is for a different publish: the record is replaced and the earlier
  file is removed.
- **Backups.** Excluded. A backup is `vault.db`, the envelope and the attachment blobs; a restore
  clears `sync/` and the restored register row names a file that is gone, which the rule above
  treats as not reusable.
- **Deletion.** Removed with the vault (the whole `sync/` directory goes).
- **Key rotation.** Not re-encrypted: it is ciphertext under the epoch key, not a copy of vault
  data. A rotation neither reads nor rewrites it, and a seal under a new epoch is a new publish.
- **Sweeps.** Any housekeeping of `sync/` temporary files must leave `snapshots/` alone: its
  temporary names belong to a write in flight.

## C.5 Idempotency keys and the tag

Every idempotency key that enters a Sync envelope is a UUID version 4 drawn from
the operating system's CSPRNG, enforced as follows:

- the backend mints idempotency keys with version 4, not version 7
  (`command_id` may remain version 7);
- the envelope builder rejects any other format with the typed error
  `InvalidIdempotencyKey`, covered by a negative test (a version 7 key and a
  wrong-variant key are the required cases);
- `canonical_idempotency_key` is the 16 raw UUID bytes.

With 122 random bits per key, a device holding `S` after revocation can only
recognize tags of keys it has already seen; it cannot confirm guessed keys. That
residual is accepted. `S` is shared by every enrolled device and is never
rotated, so the tag is stable across key epochs and across a vault key rotation
([ADR 0083](../adr/0083-vault-key-rotation.md)). A per-epoch tag key is rejected:
it would break the dual-identity lookup that ADR 0074 Decision 2 requires after
tail truncation.

`S` lives as long as the Sync vault. A second genesis for a known `vault_id` is
impossible (ADR 0074 Decision 9), so `S` never needs replacing. If every enrolled
device is lost, no device can sign membership changes or unseal keys, and the
vault cannot rejoin Sync (ADR 0074 Decision 10: no escrow in v1). The client
reports the typed outcome `NoAuthorizedDevice`; a local backup restores the local
vault, but its unsent outbox cannot be pushed.

## C.6 Membership and epoch records

### Signed record container

A signed record is `u32 body_len`, the body bytes, then a 64-byte Ed25519
signature over **the body bytes**. Each body starts with its own label, so a
signature made for one record type cannot be reinterpreted as another. A record
is identified by `SHA-256(body)` of its body bytes; `prev_id`, `membership_head` and
`prev_epoch_id` are record identifiers of this form. Verification uses strict Ed25519 verification
against the signer's `ed25519_pk` from the membership chain, found by
fingerprint.

### Membership record body

`label "dohflow/sync-membership/v1" ‖ u16 protocol_version ‖ u16 suite_id ‖ u16
kem_id ‖ uuid vault_id ‖ u64 version ‖ opt(digest) prev_id ‖ u8 action ‖
fingerprint signer_fingerprint ‖ uuid device_id ‖ key32 ed25519_pk ‖
bytes(2048) kem_public_key ‖ i64 issued_at`. In suite 1 the `kem_public_key` is
the 32-byte X25519 public key; any other length is `MalformedObject`, and so is an
HPKE `enc` that is not 32 bytes in suite 1.

Chain rules, all enforced by every client and by the service:

1. The first record has `version = 1`, an absent `prev_id`, `action = 1`, and is
   signed by the device it adds (`signer_fingerprint` equals that device's
   fingerprint). The first Sync device creates it locally.
2. Every later record has `version = previous + 1` and `prev_id` equal to the
   previous record's id, with the same `vault_id`.
3. The signer must be an authorized, unrevoked member in the state after
   `prev_id`. The service stores and enforces the chain but cannot add a
   recipient, replace a key or choose a fingerprint.
4. A fingerprint is never reused: an `add` of a fingerprint already in the chain
   is rejected, and a revoked device can never sign or be added again.
5. A device's fingerprint is recomputed from the `suite_id`, `kem_id`,
   `ed25519_pk` and `kem_public_key` of the record that adds it, and every later
   record's `signer_fingerprint` and every epoch-record recipient must equal that
   recomputed value.
6. A `revoke` record repeats the revoked device's `device_id`, `ed25519_pk` and
   `kem_public_key` exactly as its `add` record, and revokes a fingerprint that is
   currently authorized.
7. A replacement after `NonceStateLost` is a `revoke` of the old fingerprint and
   an `add` of a new device with fresh keys, signed by an existing member.
8. A `device_id` is never reused: an `add` of a `device_id` already in the chain,
   including one that was revoked, is rejected (a re-added device is a fresh enrollment,
   which has a new `device_id`).
9. A `revoke` that would leave no authorized member is rejected: its cutover could never
   be sealed, because the sealer must be authorized at the revoke's head. A device may
   revoke itself only when another member remains to seal the cutover.
10. An `add` that would leave more than 1,024 authorized members is rejected, because the
    next cutover must list every one of them.
11. An `add` whose `ed25519_pk` or `kem_public_key` equals one already in the chain, under
    a new fingerprint, is rejected (it would create an alias identity).

`issued_at` is informational: no chain rule depends on a clock (ADR 0017 decision 3).

### Key and signature acceptance

A signature, and every public key that enters the chain, is checked by these rules, stated
as checks so that implementations in other languages reproduce them. They are the strict
rules, not the permissive ones some libraries offer by default, and a record that one
implementation accepts and another rejects would split the views permanently.

1. An `ed25519_pk` is accepted only if it decompresses to a curve point, re-compresses to the
   same 32 bytes (a non-canonical encoding is rejected), lies in the prime-order subgroup
   (`[L]A` is the identity, which excludes every mixed-order point and every point of order 2,
   4 or 8), and is not the identity itself (the identity is in the subgroup but has order 1, and
   a key `A` = identity would let anyone forge). In short: `A` has order exactly `L`. This is
   checked when the key is added, so such a key never enters the chain.
2. A signature `R || S` is accepted only if `R` decompresses, re-compresses to the same 32
   bytes, lies in the prime-order subgroup and is not the identity (`R` has order exactly `L`);
   `S`, read as a little-endian integer, is below the group order `L`; and the cofactorless equation holds: the 32-byte encoding of
   `[S]B - [k]A` equals `R`, for `k = SHA-512(R || A || message)` reduced mod `L` (RFC 8032
   section 5.1.7, without cofactor multiplication). With `A` and `R` in the prime-order subgroup
   and `S` below `L`, the cofactored and cofactorless equations accept exactly the same signatures,
   so an implementation's choice of equation cannot make it disagree.
3. A suite-1 `kem_public_key` (X25519) is accepted only if, after clearing the unused top bit
   and reducing modulo `2^255 - 19`, it is none of the low-order values `0`, `1`, `2^255 - 20`,
   `325606250916557431795983626356110631294008115727848805560023387167927233504` and
   `39382357235489614581723060781553021112529911719440698176882885853963445705823`.
4. The signer's key for a record is always the key the **chain** holds for the signer's
   fingerprint; it is never taken from the record being verified (the genesis record, which
   has no earlier chain, is verified under the key it contains).

**Check order.** A record with more than one defect is refused for the first of these, so every
implementation reports the same C.11 failure: parse and protocol version; suite, KEM and vault;
position and linkage (`version`, `prev_id`, and for the genesis its required shape); signer and
signature (and, for the genesis, the key screen first, because its signature is verified under
the key it contains); then the rule checks (key screens for an `add`, reuse, the revoke rules,
the member cap). Epoch records: parse and protocol version; suite, KEM and vault; a conflict with
an accepted record; the named head; the sealer's authorization at that head and the signature;
then the sequence and reason table; then the recipients.

### Epoch record body

`label "dohflow/sync-epoch-record/v1" ‖ u16 protocol_version ‖ u16 suite_id ‖ u16
kem_id ‖ uuid vault_id ‖ u64 key_epoch ‖ u8 reason ‖ digest membership_head ‖
opt(digest) prev_epoch_id ‖ digest key_commitment_Ke ‖ digest key_commitment_S ‖
fingerprint sealer_fingerprint ‖ list(recipient, 1024)`.

This header (everything before the recipient list) has its own hash,
`epoch_header_hash = SHA-256(header bytes)`. Each `recipient` is `uuid device_id
‖ fingerprint ‖ u16 suite_id ‖ u16 kem_id ‖ bytes(2048) enc ‖ bytes(256)
ciphertext`. Epoch records form a chain: `prev_epoch_id` is the id of the
previous epoch record, absent only for the first.

The explicit `reason` says what the record is for, so a recipient never has to
infer it:

| `reason` | Meaning | `key_epoch` | Key | `membership_head` | Recipients |
| --- | --- | --- | --- | --- | --- |
| `1` | genesis | `1` | fresh `K_1` and fresh `S` | version 1, the genesis `add` | the founding device |
| `2` | revocation cutover | previous + 1 | fresh `K_{e+1}`; `S` unchanged | a `revoke` record newer than the previous record's head | exactly the authorized members at that head |
| `3` | grant | same as previous | unchanged `K_e` and `S`; both commitments equal the previous record's | an `add` record newer than the previous record's head | exactly the devices added between the previous record's head and this one |
| `4` | forced rotation (a derived key at its cap, or after `NonceStateLost`) | previous + 1 | fresh `K_{e+1}`; `S` unchanged | **the previous record's head**: a rotation changes no membership | exactly the authorized members at that head, the same as the previous record's |

### Coupling a membership change to an epoch record

Every membership record after the genesis is installed by the service in the
**same transaction** as exactly one epoch record that names it as its
`membership_head`: an `add` with a grant (`reason 3`) and a `revoke` with a
cutover (`reason 2`). The genesis membership record is installed with the genesis
epoch record. A membership record that no epoch record names is
`EpochRecordMissing`, and so is an epoch record that names a membership record that is neither
installed nor in the same request (a malformed pairing; `BadEpochSequence` is a head that exists
and is no longer current). An added device therefore receives the current `K_e` and `S`
from a grant, with **no key rotation and no new snapshot**: it unseals the grant
and bootstraps from the latest snapshot of the current epoch, whose AEAD key it
can derive. A revocation cutover and a forced rotation are the only events that
change the key, and each publishes a snapshot under the new key and re-seals the
live artifacts (C.7). Because every head has a coupled record, an
anchor exists whenever a head does.

**What a grant gives, and its conditions.**

- *Scope.* A grant gives the added device the current `K_e`, so it can read every
  object of the current epoch, including the change history the service stores
  since the last cutover. Removing it later stops it reading anything new; it does
  not stop it reading what it has already seen.
- *A grant never outlives its epoch (an add racing a cutover).* An `add` names the
  newest membership record as its `prev_id`, and the service installs a membership
  record only if that `prev_id` is still the newest (compare and swap). An `add`
  and its grant prepared before a revocation cutover therefore fail: the `add`'s
  `prev_id` is stale, and the grant would in any case seal the pre-cutover `K_e`,
  so it is rejected as `BadEpochSequence` (its `key_epoch` is not the epoch in
  force) or, if forged to claim it, `KeyCommitmentMismatch`. The adder retries from
  the new head: a fresh `add`, and a grant that seals the new `K_{e+1}` under the
  new epoch number. The service rule belongs to `personal-cfo-v98vd`, which owns the
  test; the reference model of this part tests the epoch-record side.
- *Optional same-epoch snapshot.* A grant transaction may also include a fresh
  snapshot published under the current epoch at the new head, so the added device
  need not rely on an older one. It is optional, and the snapshot is an ordinary
  type `2` object, so it needs no format change.
- *Re-adding is a fresh enrollment.* A removed device is never re-added: coming back
  means a new enrollment with new key pairs, a new fingerprint and a new
  `device_id` (chain rule 4).

### Sealing the key set (F1)

The sealed-key set travels **only** inside a signed epoch record. For each
recipient the sealer runs HPKE base mode `Seal` to the recipient's
`kem_public_key` with:

- `info` = `label "dohflow/sync-hpke-info/v1" ‖ u16 protocol_version ‖ u16
  suite_id ‖ uuid vault_id ‖ u64 key_epoch ‖ uuid recipient_device_id ‖
  fingerprint recipient_fingerprint ‖ fingerprint sealer_fingerprint ‖ digest
  membership_head ‖ digest epoch_header_hash`;
- `aad` = `label "dohflow/sync-hpke-aad/v1" ‖ digest epoch_header_hash ‖
  fingerprint recipient_fingerprint`;
- plaintext = `label "dohflow/sync-sealed-keys/v1" ‖ key32 K_e ‖ key32 S`.

`S` is sealed together with `K_e` in the same per-recipient payload. It is not
encrypted under `K_e`. The `reason` is inside the epoch header, so the header hash
that the `info` and `aad` bind also binds it.

A recipient list is in one canonical order, **strictly ascending by fingerprint** with no
duplicate, so one set of recipients has one encoding. In suite 1 each recipient's `enc` is
exactly 32 bytes and its `ciphertext` is exactly 109 bytes: the 93-byte sealed-keys plaintext
plus the 16-byte AES-GCM tag. A recipient's `device_id`, fingerprint, `suite_id` and `kem_id`
equal those of its `add` record. Reasons 2 and 4 must publish a `key_commitment_Ke` that no
earlier epoch record of the chain carried (a cutover that re-seals an old key is invalid),
reason 3 repeats both commitments of the previous record, and every record repeats the first
record's `key_commitment_S`.

A recipient accepts an epoch record only when it:

1. verifies the signature strictly and checks that the sealer is an authorized
   member of the chain at the record's `membership_head`;
2. checks that the recipient list matches the record's `reason` (the table above):
   exactly the authorized, unrevoked members at that head for reasons `1`, `2` and
   `4`, and exactly the newly added devices for reason `3`, with no extra
   recipient and none missing;
3. unseals its own entry, then requires `SHA-256(commitment label ‖ K_e)` and the
   corresponding value for `S` to equal the record's two key commitments, and for
   reason `3` requires both commitments to equal the previous record's;
4. for any record after the first, requires `key_commitment_S` to equal the first
   record's value (`S` never changes);
5. rejects a suite or `kem_id` it does not implement with `UnsupportedSuite`.

Any failure is `EpochRecordInvalid` or `KeyCommitmentMismatch`; no key from a
rejected record is installed.

### Freshness, sequencing and catch-up (F1)

A valid signature and consistent commitments are not enough: a member who has
since been revoked can still produce a well-formed record that names an older
membership head, where that member was authorized. A recipient therefore also
requires all of the following. The checks above are evaluated for each record
**at the head that record names**.

1. **The anchor names the newest head.** The newest epoch record a recipient is
   shown, its **anchor**, must name the newest membership record in the
   recipient's verified chain. An anchor naming an older head is rejected with
   `StaleMembershipHead`. An anchor naming a head the recipient has not verified
   makes it first fetch and verify the membership chain up to that record (an
   unverifiable chain is `MembershipChainInvalid`), and then apply this rule; a
   record is never accepted against an unverified head. This rule applies to the
   anchor only.
2. **The chain and sequence hold.** `prev_epoch_id` equals the previous record's
   id; `key_epoch` follows the `reason` table; heads never move backwards and
   strictly advance across reasons `2` and `3`, and a forced rotation names the same
   head as the previous record. A cutover must name a `revoke`
   record (`CutoverHeadNotRevoke` otherwise) and a grant an `add` record
   (`GrantHeadNotAdd` otherwise). Any other break is `BadEpochSequence`.
3. **Catch-up walks backward from the anchor.** A device that was offline across
   several epochs verifies the membership chain to its newest head, takes the epoch
   record that names it as the anchor, and walks `prev_epoch_id` back to its last
   accepted record. Each intermediate record must hash (as `SHA-256(body)`) to the
   id its successor links to; must follow rule 2; and must pass every check above
   **at its own named head**, with its sealer authorized there. The anchor's
   authorized sealer and the hash chain vouch for each intermediate, even if an
   intermediate's sealer was revoked later. The device installs an intermediate
   epoch's keys for reading only, and only if it was a recipient, and it encrypts
   only under the anchor's epoch. Nothing is installed if any link fails.
4. **Equivocation is detected at every position.** Two different records with the
   same `prev_epoch_id`, including a second genesis record, are
   `EpochEquivocation`; two different membership records for one `version` are
   `MembershipChainFork`. A conflicting record counts only if it would itself have been valid at
   that position: a membership record with the right `prev_id`, a signer authorized there and a
   valid signature under the chain's key (for a second genesis record, one signed by the
   accepted founding device: a self-signed genesis from anyone else has no authority over the
   chain), or an epoch record whose sealer is authorized at its named head with a valid
   signature. Anything else at that position is an ordinary invalid
   record, because unauthenticated bytes must never put a device into the halt state below. Both records are retained, nothing from either is
   installed, and the device halts as below. An exact duplicate is idempotent.
5. **Verified state is rollback-protected.** The newest verified membership head,
   the accepted epoch chain and the per-position record map are persisted under the
   same independent anti-rollback witness as the nonce counters (C.4). Older
   restored state is `StateRolledBack`, handled like `NonceStateLost` by
   re-enrollment, and is never silently accepted. The verified state has a **birth
   mark**, which the vault records in the witness **before** it first persists any
   verified state. The vault is then judged on each start by what it holds against
   what the witness holds:

   | Persisted verified state | Witness | Verdict |
   | --- | --- | --- |
   | none | none | fresh: the vault has not begun |
   | none | the birth mark | fresh: begun, nothing persisted yet |
   | some | the birth mark only | ahead: the crash window between the first persist and recording its mark; the state's mark is recorded |
   | some | a mark equal to the state's, or behind it | consistent; the witness is raised to the state's mark |
   | some | a mark ahead of the state's, or diverged from it | `StateRolledBack` |
   | some | none | `StateRolledBack`: a state the witness never saw |
   | none | a real mark | `StateRolledBack`: the vault lost state the witness saw |

   A crash between the birth mark and the first persist, and one between the first
   persist and recording its mark, both resume without re-enrollment.

   **A device may fetch the chain again instead of persisting it.** As an exception to the first
   sentence of this rule, a device need not persist the whole membership chain and epoch chain,
   provided that it meets conditions (a) to (d) below; nothing else in this section changes for
   such a device.
   - (a) At the start of every Sync cycle (one run of its exchange with the service), and before
     it seals, opens or installs anything in that cycle, it fetches both chains in full and
     verifies them again from the genesis it has accepted, with every check of this section. No
     check is waived, shortened or answered from an earlier cycle, and in a cycle in which the
     fetch or the verification does not complete the device seals, opens and installs nothing.
   - (b) It applies rule 4 first, to every record it is shown, whether or not the fetch completes
     and wherever a fetched chain ends. A second genesis record signed by the accepted founding
     device is the fork of that rule, and so is a different record in the place of one the device
     holds or its witness's mark names, in a fetched chain that verifies up to that place from the
     genesis the device has accepted: a record's id commits to its predecessor (`prev_id`,
     `prev_epoch_id`), so such a chain departs from the chain the device verified with a record
     that is valid where it departs. The device halts as rule 4 says, and retains the records it
     was shown and, of the chain it verified earlier, the records it still holds and the
     identifiers in the mark, because it holds no more of that chain.
   - (c) It uses a verified fetched chain, in whole or in part, only if the chain holds, each at
     its place, every epoch record in its per-position record map and the two records a real mark
     names with their places: the newest membership record and the newest epoch record the device
     has verified. The mark is raised to a newly verified state's mark **before** that state is
     used. A chain that fails this test without a fork under (b) only ends before one of those
     records: it is the older view of the "Residual" below, not restored state and not
     `StateRolledBack`, and the device uses nothing from it and fetches again in a later cycle.
   - (d) It keeps the per-position record map persisted under the witness, and this rule and its
     table judge that map as written, by what the device holds and never by what the service
     shows, on each start and in any case before the mark is raised or a record is added to the
     map. Against a real mark, a map that is missing, or that does not hold at its place the
     newest epoch record the mark names, is `StateRolledBack`, even when the fetched chains hold
     both records the mark names; no answer of the service replaces a record in the map or
     supplies one the map has lost. Only for the two chains, where this rule and its table speak
     of persisted verified state, does the device read the state it has just verified: the birth
     mark is recorded before it first verifies a chain, the rows for the birth mark and for a
     witness that holds no mark apply as written, and the rows for a real mark are replaced, for
     those two chains alone, by (b) and (c).

### Detection and recovery

When a device detects equivocation or a chain fork, **including after a forged
record was already installed**, it:

1. enters `SyncHalted`: it encrypts nothing for Sync and installs no further key;
2. quarantines every key it adopted from the offending record, flags every object
   it encrypted or sealed under such a key as exposed, and shows the window to the
   user;
3. keeps its outbox: envelopes produced on the forked branch are not accepted on
   the real chain, so they stay queued and are re-encrypted under the real epoch
   only after the index check of C.10 shows both their identities unknown;
4. retains both records for diagnosis;
5. recovers by re-enrolling through an honest member (chain rule 6) or by
   rebootstrapping from a snapshot of the real chain. Local data is never deleted.

**Residual.** The rules guarantee that a device that has verified the newer head
never accepts a stale-head record, and that no device accepts a record that
contradicts its own verified chain. They cannot give a device a view it was never
shown. A service that withholds membership or epoch records can keep a device on an
older view; without an external freshness anchor the strongest property available
is fork consistency, and a stale device cannot tell. Exploiting this takes a
revoked (or otherwise compromised, not yet revoked) member **together with** a
malicious or compromised service, because a revoked member's credential no longer
works and only the service can deliver its records. The forger can fork the
membership chain itself, not only an epoch record: a record signed by the since-
revoked member that adds an attacker-held device, or revokes an honest one, is a
valid extension of the stale device's chain. The exposure is then everything the
stale device encrypts under keys from the fork and everything it seals to
recipients the fork adds. The same holds for any compromised member before its
revocation. As soon as the device sees the real chain it detects the fork and
follows the steps above. An out-of-band membership code compared across devices
would narrow the window further and is **not** specified in this revision. The
epoch-position rule of C.7 is the narrowing this revision adopts; it binds a client
only to the log order it has observed, and a service that controls the order can
place a stale envelope before a cutover in history the client has not yet seen.

## C.7 Epoch cutover, rotation and compatibility

Revocation is a fresh-key, atomic epoch cutover (ADR 0074 Decision 8): an
authorized remaining device appends a `revoke` membership record, generates a new
`K_{e+1}`, publishes a signed epoch record (`reason 2`) sealed to the remaining
members, and publishes a new logical snapshot, all in one service transaction. `S` is carried
unchanged.

- A device reads an object of epoch `e'` only if it holds `K_{e'}`. A device
  enrolled at epoch `e` bootstraps from the snapshot at the current head and
  never needs older tails.
- **Key-changing epochs.** A revocation cutover (`reason 2`) and a forced rotation
  (`reason 4`) both start a new key epoch. In one service transaction each installs
  its epoch record, publishes a snapshot under `K_{e+1}` at the current head, and
  re-addresses and re-seals every live artifact, and the service then rejects
  old-epoch writes. They differ only in membership: a cutover also appends the
  `revoke` record it names, while a rotation changes no membership and names the
  previous record's head.
- Every live artifact is re-addressed and re-sealed at each key-changing epoch,
  because its `sync_artifact_id_e` and object key depend on `K_e` (C.9).
- **Retry order (F5).** The service performs the dual accepted-index lookup
  (C.10) **before** it rejects an old-epoch write. An exact retry of an already
  accepted old-epoch envelope returns its original `seq` and result. A client
  re-encrypts an outbox entry under a new epoch only after the index confirms
  that both its `command_id` and its tag are unknown, and a request that matches
  one identity but not the other is `ProtocolFork`.
- **Epoch position.** The **position** of a key-changing epoch record (`reason 2`
  or `4`) is the log head `h` at which the compare-and-swap that installs it, with
  its snapshot, is accepted; that snapshot's header `base_seq` equals `h`. The first
  epoch (`reason 1`) has position `0`. A client learns `h` from the service's log
  entry for the record and checks it against the authenticated `base_seq` of that
  epoch's first snapshot; a mismatch is `EpochRecordInvalid`. The boundary is
  exact: an envelope with `seq <= h` belongs to the earlier epoch and one with
  `seq > h` to the new epoch. A client rejects with `EpochRejected` an envelope
  whose `key_epoch` is not the epoch in force at its `seq` by this rule: an older
  key after a key-changing epoch, or an epoch not yet installed at that position.
  The service applies the same rule to new pushes. An envelope accepted at
  `seq <= h` keeps its place. **The guarantee is relative to the log order the
  client has observed:** the service assigns both an envelope's `seq` and the
  epoch's position, so a malicious service can still place a stale envelope before
  a cutover in history the client has not yet seen (the residual of C.6). This adds
  nothing to the AAD of ADR 0074.
- **The lost set.** An artifact that is gone from the service **and** from the sealing device
  (C.9 "Key-changing epochs") cannot be re-sealed, and a closure never has a hole. The way out is
  the owner's, never silent: the cutover is **refused** with `CutoverArtifactsLost`, which names
  every such artifact; the owner may then confirm, naming the same set, that those attachments are
  **lost**; and the cutover (or rotation) then records them in the **lost set** of its snapshot.
  The set is cumulative and is carried as below.
  1. *Where it lives.* The lost set is the `lost_attachments` member of the snapshot's manifest
     (C.8), which is inside the AEAD plaintext. It is **not** in the epoch record, whose header the
     service reads and which must never show a logical attachment id, and it is not a command,
     because a cutover is one service transaction that carries no envelope. The snapshot at `h` is
     still the state of the log at `h` (the exported rows are unchanged by it); the lost set is an
     **overlay** on that state, applied at the epoch's position. Only the AEAD authenticates it, with no
     header commitment: a member writes both the header and the manifest, so a commitment adds nothing
     against a member, and the AEAD already stops the service. A forged re-snapshot's set, as a
     bootstrapper sees it, falls under C.6's existing bootstrap residual.
  2. *Cumulative and permanent.* Every snapshot of epoch `e+1` or later carries the whole set: the entries of the
     snapshot it follows, plus the entries this epoch's cutover or rotation adds, each tagged with
     the `key_epoch` that added it (the position of that epoch, C.7 "Epoch position", is the
     `h'` from which the entry takes effect, below). **This includes a same-epoch re-snapshot** (`publishSnapshot`,
     C.8), because a device can bootstrap from either. **Entries are permanent: no snapshot drops
     one**, whether or not the attachment's row still exists. A set that depended on which rows are
     present would split honest replicas: a member that bootstrapped from a re-snapshot would hold a
     smaller set than one that tailed, and a link to a lost attachment whose row was since deleted
     (a valid envelope, which the tailer passes at stage 9 and refuses at apply with
     `ReferenceMissing`) would be `ArtifactClosureMismatch` for the bootstrapper, which would stop on
     a valid envelope. So two exporters at one position carry one set, the exporter's whole
     `sync_lost_attachments` table, and a test runs that race.
  3. *At the epoch position.* A member that installs the epoch record of a key-changing epoch `e'`
     records the lost set **in the transaction that installs the epoch**, and applies **no
     envelope at `seq > h'` until it has**. It reads the set **only from the snapshot whose `base_seq`
     equals `h'`**, the one published with the record, because that is the only snapshot
     attributable to the signed sealer (only the sealer held `K_{e'}` at the compare-and-swap); a
     re-snapshot or a later epoch's snapshot can come from any member and could carry old-tagged
     entries the tailer never agreed to. The position check of C.7 already needs that snapshot's
     `base_seq`, so a member that cannot fetch it cannot cross `h'` anyway: the position is **not
     determinable**, the replica stops there (recomputed at every start, never persisted) and its
     exit is to bootstrap from the latest snapshot. The tailer also checks that the entries tagged
     below `e'` equal its own table; any difference is a defect of the snapshot. A device that bootstraps from a snapshot records the set
     in the bootstrap's own transaction.
  4. *What a mark does.* It never deletes or alters any device's local bytes and never touches the
     `attachments` row, which keeps its logical metadata: it is a **display and closure state**,
     "unavailable (lost)", the same on every member. A member that still holds the bytes keeps
     them. A member that never held the bytes has a row with none of its receiver-local crypto fields
     (C.8). Lifting a mark by re-attaching is not specified here, and the table keeps it possible.
  5. *Kept across a rebase and a restore.* `sync_lost_attachments` is derived from the **epoch
     chain**, not from class-1 state at a position, so a rollback to the base image does **not**
     restore it to its state at the base: a rebase carries the live table into its scratch vault
     **before the pulled envelopes apply**, and back, and never rebuilds it from class-1 rows. A rekey re-wraps
     the vault file and changes nothing in it. A restore from a backup that predates the epoch
     leaves the device behind the epoch position, and it crosses the position again by the
     rule above.
- **Cutover and grant records.** A revocation cutover is an epoch record with
  `reason 2` naming the `revoke` record; an added device is brought in by a grant
  with `reason 3` naming the `add` record and sealing the current keys to it
  without a rotation. Both are checked under the freshness and sequencing rules of
  C.6, and two records at one chain position are equivocation.
- A future suite is introduced at a new key epoch (C.1.4).

**Requirements on clients (not enforced by this format).**

1. When a device is added, the client says, in plain language: "A device you add
   can read everything in this vault, including the change history stored on the
   server since a device was last removed. Removing it later stops it reading
   anything new, not what it has already seen."
2. When a device is revoked, the client lists every device that the revoked device
   added (the `add` records it signed) and offers to revoke those as well, because
   a compromised member can enroll devices it controls.
These requirements are carried by the client and settings beads, not by this
format.

## C.8 The logical genesis snapshot

The snapshot is an AEAD object of type `2` whose plaintext is the logical model
of Part B restricted to the Sync dispositions of the B.2 inventory.

**Full-history guarantee.** The genesis carries the complete current canonical
state, which includes **every class-1 ledger row of every age**
(`ledger_transactions`, `ledger_postings`, `transaction_details`, `split_lines`
and the rest of the class-1 tables), so a device that bootstraps from it, a phone
included, can view all historical transactions, not only recent ones. What the
genesis does **not** carry is the pre-v2 edit audit trail (`operation_log` and
`provenance_links` history). That trail stays in the portable export and on the
originating device, and each replica keeps its own local history from the point
it joins.

### Plaintext framing (`SnapshotPlaintextV1`)

`label "dohflow/sync-snapshot-plaintext/v1" ‖ u32 file_count` (at most 1024), then per file
`text(255) path ‖ blob content`. The first file is `manifest.json`; the other
files are the `data/<table>.jsonl` files in ascending path order. The manifest
(canonical JSON) lists every table file with its row count and SHA-256, and the
**complete closure manifest** of `sync_artifact_id_e` values (at most 2^20, strictly
ascending; a vault whose closure is larger fails with `SnapshotTooLarge`); its commitment is
the header's `artifact_manifest_commitment`, and the commitment of the closure's `ciphertext_sha256`
values in the same order is the header's `artifact_binding_commitment` (field 18). The snapshot opener
recomputes both commitments from `manifest.json` and refuses the snapshot as deterministically invalid
on any difference from the header: such a snapshot is deterministically invalid at every opener,
never "not determinable", so a member acting alone cannot leave every bootstrap stuck. The set of files must equal the set
the manifest names, with none missing and none extra.

The household timezone travels as the `household_timezone` column of the class-1 `households`
row in `data/households.jsonl` (Part B), never as a header field, so later changes to it
propagate by command.

### The manifest (`manifest.json`)

Canonical JSON (C.1.2), so every integer in it is a decimal string and every member name is
`[a-z0-9_]`. Its members, all required:

| Member | Meaning |
| --- | --- |
| `format` | the constant `dohflow-sync-snapshot` |
| `format_version`, `snapshot_schema_version` | the decimal string `"1"` for this revision; the layout of the plaintext and of this manifest. A reader refuses any other value |
| `inventory_version` | the version of the B.2 inventory the table set follows (`"1"`) |
| `schema_version` | the producer's database schema version (a decimal string) |
| `vault_created_at` | the origin vault's creation time, the `created_at` of its `vault_metadata` row |
| `tables` | one object per table file, ascending by `name`: `name`, `row_count` (a decimal string), `sha256` (of the file's bytes, lowercase hex), `state_digest` (below; `null` for a folded child) and `columns`, an array of `name` and `kind` in file order |
| `voids` | the honored voids the snapshot records, as `void_id` (lowercase hex), `first` and `last` (decimal strings), strictly ascending and disjoint, as the C.10 ledger encodes them (ADR 0074 Addendum D rule 8) |
| `lost_attachments` | the lost set (C.7): an array of objects `{"attachment_id": "<uuid as lowercase hex, 32 characters>", "key_epoch": "<decimal string>"}`, strictly ascending by `attachment_id`, at most 2^20, **required in every snapshot** (an empty array when nothing is lost). Each `key_epoch` is `2` or more and at most the snapshot's own; in the epoch's **own** snapshot (the one whose `base_seq` equals the epoch's position `h'`, judged by the epoch record's position), an entry tagged with that epoch names a row of `data/attachments.jsonl`; in a same-epoch re-snapshot **no** entry needs a row; and no entry's `attachment_id` is the logical id of an artifact in `artifacts`. Every other entry is permanent and need not name a row (C.7). A violation is a defect of the snapshot (deterministic, below). Not committed by a header field: it is authenticated by the AEAD, like the rest of the manifest |
| `artifacts` | the complete closure manifest: an array of objects `{"id": "<sync_artifact_id_e as lowercase hex>", "ciphertext_sha256": "<64 lowercase hex>"}`, strictly ascending by `id`, at most 2^20 (empty until the artifact closure ships, `personal-cfo-1cltt.7`). The header's fields 17 and 18 are the commitments of the ids and of the hashes |

An unknown member, a value out of its form (a count with a leading zero, a hash that is not 32
bytes of lowercase hex, a range that runs backwards or overlaps the previous one) or a manifest
that is not the canonical encoding of its own content is refused. A table file's line count must
equal its `row_count`.

**The tables.** The set is exactly the B.2 rows whose Sync disposition is `include` or `fields`.
A `fields` table carries its replicated fields only (C.1.5: `attachments`, and the `user.` keys of
`settings`, whose `device.` keys never appear), and a pseudo row of the CLASS-0 manifest is not a
table and has no file. **Every** such table has a data file, an empty one included, and the
manifest lists it. The file for `<table>` is `data/<table>.jsonl`; its rows are in ascending
unsigned primary-key byte order (C.1.5), and its values follow B.3 "Row encoding". A folded child
(`ledger_postings`, `attachment_links`) has no key: its rows are ordered bytewise by their
child-row bytes, the order of its parent's digest (C.1.5).

**What is not carried.** `vault_metadata` and `vault_meta` are excluded (B.2). In particular
`node_id` is not carried: it feeds the advisory HLC, which is per device, so a replica mints its
own. The origin's `vault_id` is the vault's Sync identity and travels as the header's `vault_id`;
the origin's creation time travels as `vault_created_at`, because a seed migration (32fmp AC5)
stamps it, and a replica installs it before any migration or mint so that the migration writes the
origin's rows.

**The state digest.** A replica proves that the rows it inserted equal the origin's by recomputing
a digest from the rows, not from the file: for each keyed table,

`SHA-256(label "dohflow/sync-state-digest/v1" ‖ text(64) table ‖ u64 row_count ‖ for each row in
ascending unsigned primary-key byte order: digest row_digest)`

where `row_digest` is the C.1.5 digest of the row (for a parent with folded children, the parent
digest of C.1.5, which includes its child section; for a `fields` table, the digest of its
projection). A table with no rows has a digest. A folded child has none of its own, because its
rows are inside its parent's, but it keeps its data file and its `sha256`. The key bytes order the
rows and are not part of the digest. The bootstrap recomputes every digest and compares it with the
manifest before it activates the vault. There is no whole-snapshot digest.

**Refusals before a snapshot exists.** The export stops with a typed error naming the table and
column, and coerces or truncates nothing, for: a stored value whose storage class is not its
column's declared kind (a REAL, a UUID column that is not 16 bytes, text that is not UTF-8), a
primary key whose C.1.5 encoding exceeds 256 bytes, a text or bytes value over `2^24` bytes, a
folded child row whose encoding exceeds 65,536 bytes (the error names the child table, since no one
column is at fault), two rows with the same key, and a folded child row with no parent row.

A snapshot's plaintext is at most `2^30` bytes (1 GiB). A larger vault fails with
the typed error `SnapshotTooLarge` until a chunked framing is specified.
Publication follows ADR 0074 Decision 1: the service accepts a snapshot only when
`base_seq` equals the current head and the snapshot, its artifact closure and
every closure pin are durable in one compare-and-swap transaction.

### Publishing a snapshot

A **genesis** (the first snapshot of a vault, sealed under epoch 1) is published by `installEpoch`
with `reason 1`, `base_seq` `0`, the genesis records exactly as the device persisted them, and the
snapshot's closure sidecar (empty until class-1b artifacts join the genesis). A later snapshot (a
re-snapshot that truncates a tail) is published by `publishSnapshot` with `base_seq` equal to the
head and to the snapshot's own; a snapshot that starts a key epoch is never sent there. A client
stages the snapshot first. **Every snapshot carries the cumulative lost set (C.7), a same-epoch
`publishSnapshot` included**: the exporter carries its own `sync_lost_attachments` table, **every entry, with no
filter**, and a same-epoch re-snapshot carries its epoch's set **exactly**: a difference in either
direction from the set the epoch's own snapshot carried is a defect of the snapshot at every opener
that has both. A refused stage while enabling is not evidence of anything, because the
service refuses the account credential at `stageSnapshot` once the genesis is installed (which is
the state after a lost `installEpoch` response): the client goes on to `installEpoch` with the same
bytes, and only that answer says the vault is known (`VaultExists`, R39), after which the genesis is
never published or re-minted and nothing in the vault is discarded.

**The genesis snapshot's id and a resume.** The genesis snapshot's `object_id` is not random: it is
the first 16 bytes of `SHA-256("dohflow/genesis-snapshot-id/v1" ‖ genesis_epoch_record_id)` with the
UUID version (4) and variant bits set, so a client that resumes after a crash or a lost response
names the snapshot its first attempt named without persisting anything more.
`genesis_epoch_record_id` is the identifier of the vault's genesis epoch record (C.6 "Signed record
container": `SHA-256` of the record's body bytes, 32 raw bytes). The body carries the `vault_id`, so
the id binds the vault: no two vaults share one. This is one of **two** `object_id`s that are not drawn
from a CSPRNG (the other is a key-changing snapshot's, below): C.5's rule is about idempotency keys, and an `object_id` is only an identifier the
service stores. The derived id is version-4 formatted for the wire and is unpredictable to anyone
without the genesis epoch record, which the service already holds, so it reveals nothing new. The
vector `genesis_snapshot_id` (C.14) pins one input and its 16 bytes. A resume sends the
**saved container** of that snapshot (C.4 "Saved sealed snapshot") exactly as it was sealed, and
reads nothing from the vault: if the vault changed in between, re-exporting would build a different
snapshot under an id the service may already hold. The client exports the live vault and seals again
**only when the service does not hold the id**. A container sealed in this attempt has never been
sent, so if the service answers `ObjectConflict` at the stage (an earlier attempt staged another
container under the derived id), or answers `installEpoch` with an exact retry of a genesis it has
already installed (the `200` of protocol 4.4), the service holds an earlier attempt's snapshot that
this device can no longer send, and publishing the new one would either be refused or leave the
service's snapshot installed while the origin holds changes no envelope carries. The client then
stops in the persisted terminal state `GenesisResumeLost` (vault-format B.2, `sync_genesis`):
nothing is published, minted or discarded, a restart does not retry (every retry would seal again
and burn a counter), and Sync status shows it with the support path. A resume that sends the **saved**
container is different: it is the container the service already holds, so a refused stage, an
`ObjectConflict` or an already-published answer all go on to `installEpoch`, whose `200` decides. The
client records the outcome (`Published`, `VaultKnown` or `GenesisResumeLost`) **before** it drops the
saved container, and for a `Published` genesis it records in the same transaction the snapshot's id and
the SHA-256 of the container it sent (`genesis_snapshot_id`, `genesis_container_sha256`). The enable sequence persists the genesis records before it installs any key from
them, and a vault that holds a persisted genesis never mints another. A vault that holds a sync base
or any outbox row and no persisted genesis never mints a genesis; it joins as a replica. And no
genesis is exported from the live vault once it holds either.

**A key-changing snapshot's id.** The snapshot that starts a key-changing epoch (a revocation cutover or a forced rotation, C.7) has an `object_id` that is not random either: it is the first 16 bytes of `SHA-256("dohflow/key-changing-snapshot-id/v1" ‖ epoch_record_id)` with the UUID version (4) and variant bits set, where `epoch_record_id` is the identifier of the epoch record that opens the epoch (`SHA-256` of the record's body bytes, 32 raw bytes). The label is not the genesis's, so the two derivations never collide. Every attempt builds a fresh `K_{e+1}` and so its own epoch record and its own id: a retry after an abandoned attempt never meets that attempt's id (a different byte string under an id the service already holds is `ObjectConflict` for good), and a resume of the same attempt names the same id with nothing more persisted. A publish of a key-changing snapshot under any other id is refused before anything is sealed or sent. The vector `key_changing_snapshot_id` (C.14) pins one input and its 16 bytes.

**The vault after the export.** The genesis snapshot is exactly the state the export read, and the
`operation_log` high-water mark of that same read transaction is persisted with the genesis
(`export_high_water`, B.2 `sync_genesis`) before anything is sealed. A command taken after the
export is not in the genesis, and until the device is armed (a `sync_base` row exists) it is not
recorded in the outbox either, so no envelope will ever carry it. Once the genesis is published the
client therefore compares the log with the mark: equal is `Enabled`; a log that has grown past it is
`EnabledWithLocalChanges`, never `Enabled`, and the device is not armed while that is so.

**Arming after the export (the genesis gap).** The device is armed on its genesis, never on its live
vault, so that the log and the device agree on what the server has seen (`personal-cfo-1cltt.5`).
The reconciliation refuses, before it writes anything to the live vault, unless: the genesis is
`Published` and `genesis_snapshot_id` and `genesis_container_sha256` are recorded (a genesis recorded
by an earlier build has neither, and the service's copy is not trusted in its place); the device has
no `sync_base` row and no outbox row; the service's log head is `0` and the snapshot it holds is the
one recorded; and every `operation_log` row after `export_high_water` has its `issued_at` and a
payload this build decodes, and can become an envelope (an `actor_id`, idempotency key and payload that a seal accepts: `dispatch` does not bound them, so a command that could never be sent is refused by name here rather than queued) (`operation_log.issued_at`, the instant the command was issued, is the
only place a command taken before arming keeps it, because it has no outbox row). It then fetches
the genesis container (streamed to a file under `max_snapshot_container_bytes`, and equal to the
recorded digest), opens it with `K_1`, installs it into a throwaway replica and takes that replica's
base image as the base: **the base is the fetched genesis, whatever the live vault holds.**
The replica is built with blobs of its own, so before the base is placed the receiver-local fields of its attachment rows, staging rows and staged mappings (C.9) are bound to this device's blobs. Where the live vault holds the blob (an `attachments` row, a retained `attachment_staging` row or a staged mapping with the same `storage_id`), they take that holder's `wrapped_content_key`, `content_key_nonce`, `content_nonce` and `content_alg`. Where it does not (the attachment was removed in the gap), they keep the replica's and the replica's blob is written into `blobs/` under its `storage_id`. Arming decrypts each such blob first and refuses, writing nothing, if one cannot be read (`BlobUnreadable`). No write set, payload or snapshot carries these fields, so the base's class-1 state is the genesis's either way, and `base_digest` is the digest of the file as placed.
The gap
is replayed on a scratch copy of that base, in log order, each command under its recorded ids and
`issued_at` (the scratch vault carries the live vault's attachment staging first, so a `CreateAttachment`
of the gap finds its fields, and arming keeps that staging for the producer), and every step is proved: the write-set hash the replay produces is the one the log
recorded, and the class-1 state at the end is the live vault's, table by table; a command that is
refused, or reproduced differently, refuses arming by name. Arming itself is one transaction in the
live vault: it re-reads the log's high-water mark (a command taken since aborts it), writes the
replayed commands into the outbox as `Pending` in log order with their recorded issue times, places
the genesis base image, and writes `sync_base` (`Ready`, position `0`) and `sync_position`
(`snapshot_root` NULL, `next_to_apply` 1). The placed base holds that same cursor and, byte for byte
and under their own `op_seq`s, the live vault's history up to the genesis: `operation_log`,
`provenance_links`, the replay-owned `audit_events` rows and the idempotency memos (none of the
replayed gap, which the outbox holds), so a rebuild on it keeps the founder's trail on this device.
None of it is in a genesis or is sent. A head that has moved past the genesis is refused; how a
device recovers from that is not this section's.

**Where the plaintext is read from.** Only a genesis is read from the live vault, at sync-enable,
before any outbox row exists. The live vault holds the effects of local commands no envelope has
sequenced, so every other snapshot is read from a state equal to the log at the snapshot's head,
and the client refuses to publish a snapshot after the genesis whose source is the live vault
(before it seals, spends a counter or makes a request).

**While halted or stopped.** A replica halted at a poisoned position, or stopped at an invalid
envelope or an engine version it does not run, publishes no snapshot (ADR 0074 Addendum D rule 5);
the client refuses locally, before it seals, spends a counter or makes a request.

### Replica bootstrap

A device with no vault becomes a replica by installing a snapshot, never by seeding (`personal-cfo-1cltt.5`).

**Install.** The installer is the exact inverse of the export. Into a new vault at the snapshot's
schema version that holds no identity and no row of any replicated table, one transaction writes the
origin's `vault_id` and `vault_created_at` (from the manifest) first, then every row of every table
the manifest lists, in the manifest's order, with foreign keys deferred to the commit (a snapshot that
carries a closure is installed with foreign keys off and without its `attachments` rows: see **The
closure** below). A new vault is
seeded only when it is created (`vault_metadata` and the seed rows are one transaction), and a replica
is never created that way: its seed rows are the origin's, so a legacy origin whose seeded rows hold
random ids keeps them. Every data-file line must be the one canonical encoding of its row (B.3: a
decimal integer with no sign, leading zero or `-0`; a lowercase hyphenated uuid; padded base64 with
zero trailing bits; exactly the table's columns). Before it commits, the installed state is exported
again inside the same transaction and must equal the snapshot table by table (the same file hash, row
count and state digest); any difference installs nothing. A snapshot that lists a table or column this
build does not replicate, or omits one it does, is refused whole. A snapshot that needs artifacts (a
non-empty closure, an attachment row) is refused by the installer on its own and built whole by the
bootstrap: its proof moves to the end of the build, after the closure is materialized. A snapshot of a **newer** schema is update-required and never installed; one of
an equal or older schema installs by migrating the new vault to the snapshot's version first and to the
build's afterwards, so no migration ever runs over rows it was not written for. **A snapshot below a row-writing migration is
refused up front:** a snapshot of a schema below a migration that writes class-1 rows outside a command
(a backfill; the build lists them in one place, and the armed-vault refusal reads the same list) is
refused before anything is created, as a deterministic failure that names the snapshot's schema and that
migration, because the migration would run over the installed rows and write class-1 rows that no log
row explains. At spec 52 those migrations are 77 and 78; a snapshot is refused for the first of them above its schema (ADR 0074 Addendum J item 7).

**The closure.** A snapshot's closure is every class-1b artifact its rows depend on, and a replica
fetches **all** of it before it exists, because a manifest binds no id to a logical row: only opening
an artifact says what it is. In the build at `<vault>.bootstrapping`, after the rows are installed
(foreign keys off, no `attachments` rows) and the vault is at the build's schema, one pass over the
manifest's ids in order fetches each artifact, checks the bytes hash to the value the manifest binds,
opens it (the outer AEAD, then the descriptor) and keeps only its id, binding, record ids and hash. An
attachment is materialized at once (its bytes re-encrypted under this device's own key). A batch is
materialized when its last part arrives; because ids are keyed hashes, the parts of different batches
interleave, so a verified part that waits for its siblings is **spooled to disk as ciphertext**, never
as plaintext, in a directory removed whatever the outcome. Then the stage-9(b) checks of C.9 run over
what the pass collected (every batch complete and its split canonical, one binding per logical
object, one batch per record). The `attachments` rows are then created: the columns that travel
(`plaintext_size`, `mime_type`, `original_filename`, `created_at`) come from the **snapshot's row**,
and only the crypto fields come from the artifact's staging (a media type that differs from the
artifact's is a later edit of the row, not an error), and the staging is cleared in the same
transaction; the row's plaintext size must equal the artifact's; `ref_count` is rebuilt from the
links; a row with no artifact, or an artifact with no row, is a defect of the snapshot, **except**
that a row named by the manifest's `lost_attachments` has no artifact **by definition**: it is
created with **no** receiver-local crypto fields, and its id is recorded in `sync_lost_attachments`
in the same transaction. This needs a schema change in the build slice (migration 81, provisional):
the five receiver-local columns of `attachments` (`storage_id`, `wrapped_content_key`,
`content_key_nonce`, `content_nonce`, `content_alg`) become nullable **together**, guarded by a CHECK
that they are all NULL or all set, following the table rebuild of migration 76, and no class-1 row is
written by it. Only an attachment in the lost set may have none; any other row without them is a
defect. Every reader handles a row without them: the byte read answers "unavailable (lost)", rekey's
re-wrap and verify skip it, the orphan sweep and the blob-ownership check count no blob for it, and
an unlink's removal of the storage id takes none. In the epoch's own snapshot (`base_seq` equal to the epoch's position `h'`), a `lost_attachments` entry
tagged with that epoch that names no row of `data/attachments.jsonl`, or, in any snapshot,
any entry whose attachment an artifact of the closure binds (checked after the artifacts are opened,
because only opening an artifact says which attachment it is), is a defect of the snapshot. Any other
entry whose row is absent (an older one, or any entry of a same-epoch re-snapshot) is recorded and
dormant. The live
closure (B.2 `sync_live_closure`) is seeded from what was fetched. Foreign keys are then turned on,
`foreign_key_check` over the whole database must return nothing (a row naming a row that is not there
is a defect of the snapshot), and the installed state is exported again and must equal the snapshot
table by table, as the installer's proof does, except that it runs at this build's schema and
does not compare the schema version (the columns were checked equal when the snapshot was installed).
A snapshot with no closure keeps foreign keys on throughout, so the install's commit-time check
stands. **A failure is one of three kinds**: deterministic (the
snapshot is bad at every replica: an object that hashes to the bound value but does not authenticate
or validate, a wrong closure, a row and an artifact that disagree, a dangling row; its root is never
picked again, and a materialize error caused by an artifact's content is deterministic exactly as the
closure check would rule, so the verdict does not depend on arrival order), transient (the service's:
`ArtifactMissing`, an unreachable service, bytes that are not the bound ones; the same root is
retried) or local (this device's disk, key or write, `ArtifactMaterializationFailed`; it never marks
the root invalid). The commit point is the rename of the build; any failure before it discards the
build.

**Valid roots.** A snapshot may be the root a replica builds on only if its `engine_version` equals
this build's (any other is update-required itself), the root is not inside the range of any void the
replica holds (a first bootstrap holds none, so it passes the ranges of the void records positioned
after the root, which it must pull anyway, before it installs anything), and every void the snapshot
records lies strictly below the root and the records ascend without overlap. A recorded range reaching
the root would make the seeded ledger skip positions every other replica applies. The same rule
admits a re-bootstrap out of a stop (C.10): there is one rule set.

**The ledger.** The replica's void ledger (B.2 `sync_voids`) is seeded from the snapshot's recorded
voids with origin `seeded`, in ascending order, and its cursor (`sync_position`) starts at
`next_to_apply = root + 1` with `snapshot_root = root`; both are written in one transaction. A
`seeded` entry is history: the engine skips its positions and a snapshot the replica later publishes
records it, but it never feeds the same-void-at-two-positions fork check or the already-covered
outcome, which concern voids this replica honored. A void whose id a snapshot recorded below the root
and which later appears past the root is judged as a new void, and is then a second entry for that id (the
ledger is keyed by position in it, not by id). A snapshot may record one id at two ranges; each is its own
entry.

**Becoming the vault.** The replica is built at `<vault>.bootstrapping` beside the vault path, under
the vault's lease: the install, the ledger, the derived class-2 state and the first base image
(`sync_base` `Ready` at `root`, credentials stripped) all land there, and so does the snapshot's closure
when it has one (**The closure** above). Only then is the file
synced and renamed to the vault path and the directory synced. A vault that exists therefore always has
its base, so no command can be taken, unrecorded, between the install and the base. A start that finds
a `<vault>.bootstrapping` file discards that file (and its journal files) and begins again; it also discards `sync/base.db` when, and only when, no vault exists at the path and that file is the base the abandoned replica recorded (its `Ready` digest equals the file's), and touches no other base image; a vault
file that already exists is never replaced.

**Class-2 state on a replica** (`personal-cfo-1cltt.8`). Class 2 is never shipped, so the replica
derives it from the class-1 rows it installed, once, before the base is captured: the transaction
display read model, the commitments, the recurring instances and the Money Inbox, by the same full
rebuilds an origin and a rebase run (the forecast tables are written by the forecast itself, from the
same class-1 inputs). No derivation reads `operation_log` to decide which rows exist, because a
replica's log holds no row for anything that came in its snapshot. Every cursor and watermark
(`projection_cursors.last_applied_op_seq`, `transaction_display_rows_read_model.last_projected_op_seq`,
the commitments and Money Inbox log head, `forecast_input_snapshots.ledger_cutoff_op_seq`) is in the
device's own `op_seq` space on every device and never a Sync position: a full rebuild sets each cursor it
maintains to the device's current `MAX(op_seq)` (0 on an empty log), and a forecast input snapshot records
`MAX(op_seq)` when it is captured; the incremental display path then processes the
operations the device logs afterwards, which are every envelope it applies and every command it runs. A
row's `last_projected_op_seq` is the device's own log position for the transaction's creating command,
0 where it holds none. Transaction lists order by the sort key, then the creating command's id (a
UUIDv7, so command order), then the transaction id, then the account id (a transfer's two legs are
on different accounts, so the last key separates them): class-1 data only, so every device orders the same
rows the same way.

## C.9 Artifact transport

A class-1b artifact (an attachment's bytes, or a source batch's records) is
published as an immutable, epoch-scoped object.

**Kinds and granularity.** `artifact_kind` 1 is an attachment: one artifact per attachment's bytes.
Kind 2 is one *part* of a source batch (below). A source record and a parser run are not artifacts of
their own (kinds 3 and 4 are reserved); each belongs to its batch's parts. Granularity is per batch,
not per row, so that a key-changing epoch (which re-addresses every live artifact) costs time
proportional to the number of batches and attachments and not to the number of imported rows, and so
that one large import cannot fill a snapshot's closure.

**Source batch parts (`SourceBatchPartV1`).** A part's blob is canonical JSON (C.1.2) whose rows use
the row encoding of B.3: part 0 is `{"batch": {...}, "parser_runs": [...], "records": [...]}`, every
later part `{"records": [...]}`. Records are in ascending `id` byte order and parser runs likewise. The
part's `logical_metadata` is `{"batch_id": "<uuid>", "part_count": "<n>", "part_index": "<i>"}`. **A
column is in the artifact if and only if production code sets it at INSERT and never UPDATEs it**; the
rest is device-local workflow state that no replica reads. So the batch carries `id`, `source_type`,
`source_name`, `file_fingerprint`, `parser_version`, `summary_json`, `imported_at`, `created_at` and
`connector_connection_id`, and does not carry `status`, `staged_count`, `committed_count`,
`skipped_count` or `updated_at`; every column of a source record and of a parser run is carried. A
receiver materializes a batch with `status` `committed`, counts `0` and `updated_at` equal to
`created_at`. If a column is later added, or later UPDATEd, this rule decides where it goes, and a
test against the column manifest makes the new column say so.

**Parts and the bounds.** The blob of one part is at most `2^22` bytes (4 MiB), far under the
service's `max_artifact_bytes`, **with no exception**, because the inputs are bounded where they enter
the vault: the canonical JSON of one source record (all its columns, B.3 encoding) is at most `2^20`
bytes, and a batch's own columns together with all its parser runs are at most `2^20` bytes. Both
bounds are inclusive; they are enforced on writes while Sync is **enabled** on the device (Part D.2),
and before a batch is admitted to Sync. While enabled, a record over its bound is refused at staging,
and a write that would take a batch's columns and runs over theirs, the batch's creation included, is
refused, each with a typed error (`SourceRecordTooLarge`, `SourceBatchHeaderTooLarge`) before the row
enters the vault. While Sync is **off**, the vault accepts otherwise valid input in full; if, and only
if, a record or a batch's columns and runs exceed their bound, it durably marks the batch as oversize
and names it when Sync is enabled or re-enabled, never first at publish; an oversize batch is not
admitted. For every admitted batch, Part 0 (the batch columns, every parser run and at least one
record) therefore always fits, and so does every later part, which holds at least one record. A batch is split
deterministically from its rows alone: part 0 holds the batch columns and the parser runs, then
records are added in ascending `id` order, and a part is closed when adding the next record's canonical
JSON would pass `2^22`. The same rows always give the same parts, and **an admitted batch of any total
size is carried whole: never refused and never truncated**. Each part has its own address (C.3: its `storage_id_raw`
is the keyed hash of its own blob bytes) and its own sealed object; all the parts of a batch are
published together.

**A batch is valid only as its canonical split.** A receiver joins the parts of a batch in index order
and checks that the deterministic split above, applied to the joined rows, reproduces **exactly** the
blobs it received, at the same indices. This covers, in one rule, two parts carrying one record, a
part that does not decode, a part (other than part 0) with no record, a part 0 with no record, records
out of order across parts, a part over `2^22` bytes, and a split that is not greedy. A batch that
fails it is `ArtifactClosureMismatch` at stage 9(b) of C.4: a producer that follows this section
cannot produce one, so it is the producer's fault and voidable. The decoder's acceptance set is part of
what the engine version names (C.13).

**Publication and immutability.** A batch is disclosed to other devices only once a **finished**
import has its first durable local commit **or claim** that references one of its records: a
transaction added, or a match to an existing transaction confirmed. Preview, parsing and an unfinished
import share nothing: until then no artifact of the batch is published and no envelope names the batch
or its records, including the commands that reference no artifact (`CreateSourceBatch`,
`AttachSourceRecord`, `UpdateBatchState`). This is a rule about when the producer sends, with no wire
or format change (Decision 64).

Under Decision 74, later **unrelated** edits may sync past a private preview (Part D.1: an import
that is not both finished and qualified, so one with a match but no finish is still a preview), while
ordinary edits keep their relative order; an edit that depends on the held work, or whose
independence is not established, waits with it. Only a new transaction or a real match records a
qualification, possibly before the import finishes, and an automatic duplicate merge is a match; a
conflict, a discrepancy alone, a failed or a skipped attempt does not. An import qualifies to be
shared only when it is also finished. A discarded import that was never shared stays
discarded through catch-up, with a local discard record. Re-uploading a previously voided file
without importing it does not share the restore question; shared questions that already exist are
unaffected. Part D gives the terms and the local contract. Recording local import history
does not itself enforce publication eligibility or change the wire.

A batch that is finished, qualified and admitted to Sync (Part D.2) is then
published as all its parts, with a durable receipt for each before the envelope that references it is
sealed. From then on
it is immutable: adding a record to it, changing a carried column, and deleting any of its rows (or
the provenance links that name its records) are refused on every local path that is **not a command**
(for example the staging cleanup `discard_batch` and the link deletion it performs) with a typed error,
and the importer starts a new batch instead. The rule does not constrain a command's `apply`: provenance
links are class-1 rows that commands write (and replicate), and the artifact carries no link. A batch
still being parsed (`parsing`) is never published.

**The closure of a payload (the delta).** The delta manifest of an envelope is **every** class-1b
artifact its payload references, whether or not an earlier envelope already published it, and nothing
else: the ids of all parts of each batch that holds a source record the payload names, and the id of the
artifact of each attachment it names. The producer computes the set from the payload alone, with a
total function over the command set (a new command variant that names an artifact makes this function
fail to compile until it says which). A reference in a payload is always a *logical* id (a source
record, a batch, an attachment); the sync artifact id appears only in the manifest (0g528 AC10).
Because a manifest is a sorted list of ids with nothing that says which id belongs to which logical
row, a receiver learns that only by opening the artifact, whose encrypted `logical_metadata` names its
`batch_id` or `attachment_id`. So a receiver **fetches and verifies every artifact in the
delta, then runs stage 9 of C.4's "When an envelope is found invalid", then materializes them, then
applies the envelope**; an envelope found invalid materializes nothing and binds nothing. Stage 9 checks
that the logical ids bound to the delta's artifacts equal the logical ids the payload
references, and that a batch's parts are exactly `0` to `part_count - 1`. An id the service cannot
deliver is `ArtifactMissing` and, like fetched bytes whose SHA-256 is not the bound hash, leaves the
envelope *not determinable*: it is retried and never a basis to honor a void. Once every artifact is held and
verified the result is deterministic (an artifact is immutable by its address), and a wrong closure
(an artifact bound to a logical id that no reference names, a reference with no artifact, a batch with
a part missing or duplicated, and the other cases of stage 9) is `ArtifactClosureMismatch`: a
receiver-check failure of the envelope at that position, to which the void rules of ADR 0074 Addendum D
apply, so junk cannot be pinned through a valid envelope. The producer runs the same check against
its local artifacts before it uploads. The check is part of what the engine version names (C.13),
from the engine that implements it. A snapshot's closure is fetched the same way at bootstrap.

*An id already held MAY be left unfetched.* An id that is already in the receiver's mapping for this
epoch counts as verified **when the hash recorded for it equals the hash bound for it**, because an
artifact is immutable by its address; only its binding enters the set-equality check. A receiver MAY
then skip the fetch, but only when it can still run every stage-9 check from what it holds (a cache
saves a fetch, never a decode); a receiver that keeps no plaintext fetches, and that is correct. A mapping
entry whose recorded hash differs, and that the live closure at the preceding position does not hold,
is a cache miss: the receiver fetches the bytes and judges them as any fetcher would (they hash to
the bound value or they are not determinable; they authenticate or the producer is at fault). A commit that references a 12-part batch need not download it again.

*One binding per logical artifact per epoch.* Within an epoch a logical batch is bound to exactly one
set of part ids and a logical attachment to exactly one id. "Already bound" is judged against the
**live closure at the preceding log position** (`N - 1`), a function of replicated state: exactly what a
snapshot at `N - 1` would carry, **as a set of `(id, ciphertext_sha256)` pairs**: the live closure
holds each id with the hash its snapshot manifest binds. It is never judged against a replica's local mapping, which is device
history and a cache used only for the no-refetch rule above (a replica that tailed the log keeps
mappings for artifacts that are no longer live; one bootstrapped from a later snapshot in the same
epoch holds only the live closure; both must reach the same verdict). A delta that binds a batch or
attachment of the live closure to a different id (set) is `ArtifactClosureMismatch`; without this rule
two envelopes could materialize two different versions of one batch. A replica holds the live closure in `sync_live_closure` (B.2), derived from the snapshot it bootstrapped from and the deltas of the envelopes it accepted; it is never rebuilt from class-1 rows alone, because an id and its hash are not a function of them.

*One batch per source record.* A source record id is held by at most one batch of the delta, and a
record id held by a batch of the delta is not held by a *different* batch of the live closure at the
preceding position; either is `ArtifactClosureMismatch`. Without it a record id could be materialized
from two batches, and the row that wins would depend on the order a replica happened to fetch in.

*The materializer judges against the live closure, never against which rows are present.* The batch
rows a replica holds locally are a cache of artifacts that were once live; a tailing replica keeps
them after an envelope stops referencing the batch, and one bootstrapped from a later snapshot never
had them. The rows of a logical batch that is **not** in the live closure at the preceding position
are therefore replaced by materialization (a re-published batch with different rows, or a reused
record id of a batch no longer live, ends the same way on both replicas), and the rows of a batch that
is live are never touched. Both kinds of replica end with equal class-1 state.

*Bounds by object type.* An envelope's delta holds at most 4096 ids: a longer list does not decode, so
the envelope is invalid at stage 7. A snapshot's closure holds at most 2^20: a longer one is refused by
the snapshot opener (and at export) with `SnapshotTooLarge`. A closure of more than 4096 ids is not
sent in the request: it is staged as a closure sidecar (sync-service-protocol 4.14) after the snapshot
and before it is published or installed, and the request then carries an empty list; a closure of 4096
ids or fewer stays in the request. A retry stages the same bytes again. A replica that bootstraps from
a snapshot reads its closure back with `getSnapshotClosure` and checks its commitment against the
header (field 17) itself, never trusting the service's bytes.

*The binding.* The fixed-plaintext rule binds honest producers; the ciphertext binding binds the rest.
Every artifact the delta (or a snapshot's closure) names is named with the `ciphertext_sha256` of its
AEAD output, committed by header field 18 (C.3, C.4), so the bytes a replica must accept for an id are
fixed by the sealed object. A member that holds `K_e` and colludes with the service can no longer
serve two valid ciphertexts under one id to different replicas: bytes that do not hash to the bound
value are "not determinable" (stage 9(a)) and never a verdict, and bytes that do are one fixed object
that every replica judges alike. A member acting **alone** can reference an id whose stored bytes fail
the outer AEAD, but it must bind a hash: bytes that fail the AEAD and match the hash are the producer's
fault (9(b), voidable), and bytes that do not match are the service's or the transport's (9(a),
retried), so a malicious member cannot make "not determinable" last forever on its own. A producer
binds **only a hash it verified** when it published the artifact or fetched it, which it records per
id in its device-local mapping; it never binds a transport or blob plaintext digest. An id already in
the mapping with a recorded hash equal to the bound one counts as verified, and the fetch may be skipped (C.9); the live closure is what decides a verdict about an id's hash. This closes the collusion
residual of C.6's malicious-member class for artifacts. What it does not close: a member that holds
`K_e` and can predict the blob an honest device will publish can squat that artifact's id with other
bytes first, and so block that device's command. That is a member denial of service in C.6's residual
class, with no data revealed and no replica corrupted; revoking the member (C.7) is the remedy. The same class holds a second case: a member that learns the random id of a batch a peer is still importing (an id that does not leave the peer's device before a finished import's first durable local commit or claim that references one of its records, "Publication and immutability" above) can publish a batch under it, which replaces the peer's uncommitted source rows and discards its staged import for that batch, so the import must be re-run and the user is told; nothing replicated is affected, and revoking the member is the remedy.

**Plaintext (`SyncArtifactTransportV1`).** `label
"dohflow/sync-artifact-transport/v1" ‖ digest sync_artifact_id ‖ u8
artifact_kind ‖ u64 plaintext_length ‖ digest plaintext_digest ‖ bytes(65536)
logical_metadata ‖ blob bytes`. `logical_metadata` is canonical JSON and carries
only logical fields such as `mime_type` and `original_filename`. The plaintext
digest and metadata exist **only** inside the encrypted object.

**Sealing.** The key is the per-artifact object key of C.3; the nonce is twelve
zero bytes; the AAD is `label "dohflow/sync-artifact-aad/v1" ‖ u16
protocol_version ‖ uuid vault_id ‖ u64 key_epoch ‖ digest sync_artifact_id`. The
nonce is safe because the key is unique per artifact and is invoked exactly once;
there is exactly one canonical ciphertext per address. An exact retry sends the
same bytes, and a different byte string for the same address fails closed.

**Fixed plaintext (normative).** The zero nonce is safe only if the transport
plaintext is a fixed function of `(vault_id, key_epoch, sync_artifact_id)` for the
life of the epoch. A client therefore fixes `logical_metadata` at the artifact's
first publication in that epoch and stores the SHA-256 of the complete transport plaintext at that
moment. Before every seal it rebuilds the plaintext, hashes it, and **never seals a second,
different plaintext under the same `(key_epoch, sync_artifact_id)`**: any mismatch (the descriptor, the
blob bytes or the id) is refused before encryption with the typed error `ArtifactDescriptorChanged`.
The record is written before the object is put, so a retry after a crash rebuilds identical bytes
(the encryption is deterministic) and the service answers with the original receipt. **Where it is
kept:** the producer's `sync_artifacts` row carries the digest (`transport_plaintext_sha256`) **and**
the `logical_metadata` bytes that plaintext carried, written in the transaction that records the
mapping, at the first seal and before the put (a crash between the put and the receipt must still leave
them). Every later seal of that logical object finds the row by the **logical id** (the attachment id,
or the batch id and part index), never by an address recomputed from a storage id, which a key
rotation changes; it rebuilds the plaintext from the stored metadata and the blob, and seals with the
stored digest as its fixity, so a changed blob, descriptor or id is `ArtifactDescriptorChanged`.
Because the metadata is stored, a later MIME or filename edit never re-seals and never strands the
artifact. A resume asks the service which artifacts it holds (`getArtifactStatus`), accepts a present
one only if its `ciphertext_sha256` is the recorded one, and puts again only a missing one, from the
stored descriptor. A later
change to a row's filename or MIME type updates only the class-1 attachment row
(which Sync already replicates as a field) and never re-seals the artifact; the
object keeps its original descriptor until the next epoch re-seals it under a new
key. The container is `magic "DFSA"`, `u16 container_version = 1`, `u64 ciphertext_len`,
then the ciphertext.

**Never service-visible.** The origin `StorageId`, wrapped or content-key fields,
content nonces, blob paths, and any bare plaintext digest never appear in a
service-visible field. The service sees only vault routing metadata, the opaque
`sync_artifact_id`, the key epoch, the ciphertext length, and the ciphertext; the
artifact kind and logical metadata stay inside the encrypted object.

**Receiver materialization.** A receiver verifies the outer AEAD, then the
descriptor's length and plaintext digest, **before** it materializes anything.
It then derives its own `StorageId_B` under its DEK. If no `attachments` row or
other artifact's staging names that blob, it generates a fresh content key,
re-encrypts the bytes, wraps the key under its DEK and writes the blob; if one
does, it decrypts the held blob under the holder's key, checks that it equals
these bytes and copies the holder's wrapped key and nonces, so identical bytes
are one blob (below). It then atomically records only a device-local mapping
from `sync_artifact_id_e` to the local identity, with the receiver-local crypto
fields staged beside it, **the SHA-256 of the complete transport plaintext it opened and the
`logical_metadata` bytes that plaintext carried** (the same pair a producer records at its first seal,
written in the same transaction), and origin `received`. Both values are device-local and never
service-visible, and a producer still binds only a hash it verified, never a plaintext digest. A failure is `ArtifactMaterializationFailed`, leaves
the live vault unchanged, and discards temporary plaintext and ciphertext. **Materialization fails only for a
reason local to the device** (the disk, the DEK, a write): every deterministic defect of an artifact or
a batch is found at stage 9(b) of C.4 *before* materialization, as `ArtifactClosureMismatch`, so no
replica can reach a materialization failure that another replica does not. A received
canonical reference keeps the origin's `sync_artifact_id_e`. Materialization **never writes the
class-1 `attachments` row**: it stores the receiver-local crypto fields beside the mapping, and the
attach command's `apply` creates the row from them, so a missing mapping at `apply` is
`ArtifactMissing` and a row never exists without bytes. For a source batch, materialization writes the
class-1b batch, record and parser-run rows (outside any command), before the envelope that references
them is applied. Origin storage ids, wrapped keys and nonces never enter a write-set hash, and an
existing blob with the same `StorageId_B` is reused, never overwritten. **Two attachment ids may carry the same bytes** (two devices attached one file), and on a receiver they share one blob: the materializer asks first whether the artifact is already here **by attachment id** (the apply may have consumed its staging), and otherwise, when an `attachments` row or another artifact's staging already holds the name, it decrypts the held blob under the holder's key, compares it with the artifact's bytes, and stages a **copy of the holder's crypto fields** (the blob is encrypted once, so nothing is re-encrypted and no nonce is reused); it never writes a second blob. A held blob that does not decrypt to the bytes (`BlobConflict`) or is missing (`BlobMissing`) is a **local** fault, never a stage-9(b) verdict and never an overwrite, and the blob and the staging are left as they were. A file that **only the base image names** (a row deleted here since the base was taken) is not an orphan: a fresh materialization never overwrites it under a new content key, and refuses with the local fault `BlobInBaseImage` until a later change reuses it under the base's own crypto fields. The blob is owned by the set of rows and stagings naming it: deleting an attachment removes its row, and the file goes only when no row, no staging, no base image and no swap or rebase in progress still names it (one rule for an unlink, the orphan sweep and a materialization's own cleanup, checked after the commit under the writer lock). A rotation renames a shared blob once. A lookup of an attachment by its bytes returns the lowest id. A local-origin row and a received row that share a blob keep their own addresses: a received row's address is its mapping's, and publishing it from its blob is refused (`AttachmentMapped`).

**Receipts and pins.** `ArtifactReceiptV1` is `label "dohflow/sync-receipt/v1" ‖
uuid vault_id ‖ u64 key_epoch ‖ digest sync_artifact_id ‖ u64 ciphertext_length ‖
digest ciphertext_sha256`, where the length and the SHA-256 are those of the AEAD output the
container carries (its `ciphertext` field), not of the container framing. It is a durability acknowledgement bound to the
address and ciphertext, with **no service signature** in v1: its integrity comes
from the client re-verifying the outer AEAD whenever it fetches. A pin is the
service's record that a retained snapshot or envelope references an artifact; the
opaque manifest sidecar the service stores is the ordered id list whose
commitment the header carries, and a client rejects a sidecar whose commitment
differs from the decrypted manifest. Upload precedes reference, and reachability,
retention and garbage collection follow ADR 0074 Decision 1; `personal-cfo-v98vd`
implements them.

**Key-changing epochs.** At a revocation cutover or a forced rotation a client
re-addresses and re-seals every live artifact under the new epoch before the
replacement snapshot is accepted. The live artifacts are the full closure at the cutover head, **minus
the lost set (C.7)**; an object that was uploaded and never referenced is not live. For each one the
client derives `sync_artifact_id_{e+1}` from the id it holds (C.3), takes the plaintext from its **local
materialized copy** if it has one whose plaintext digest matches the mapping and otherwise fetches the
epoch-`e` ciphertext and opens it under `K_e`, reseals it under the new epoch's object key in memory
(the plaintext is zeroized and never materialized by this step), puts it, and takes the receipt. It
never publishes a closure with a hole. **What it does with an artifact it cannot re-seal:**

- If the service's answer to `getArtifact` for the old object is the definitive `ArtifactNotFound`
  (404) **and** the device holds no copy whose digest matches the mapping (a staged `sync_artifacts` row
  or an `attachment_staging` row counts as a copy),
  the artifact is *gone from the service and from this device*. The cutover is refused with
  `CutoverArtifactsLost`, naming **every** such artifact, each shown to the owner by its attachment's
  filename and owning record and never by an id alone, and no snapshot is published. The refusal is
  the default: no timeout, default or agent path confirms.
- The owner may then **confirm, naming the same set**, that these attachments are lost. A confirmation
  whose set differs from the artifacts the cutover would still lose (one more, one fewer) is refused
  with `LostSetChanged` and asked again; a confirmed artifact that is held or fetchable after all is
  never marked. The confirmation is **single use** and held in memory for one cutover operation, never
  persisted: a lost compare-and-swap recomputes the set at the new head and proceeds only if it is
  equal (`LostSetChanged` otherwise), and a crash or an abandoned operation asks again. "Lost" is **this
  device's** judgment, and the confirmation says so, because another
  member's offline device may still hold the file.
- After confirmation the cutover adds each named attachment to the lost set, tagged with the new
  `key_epoch` (C.7), leaves its artifact out of the `e+1` closure and publishes as usual. The mark
  lands in the **same service transaction** as the epoch record and the snapshot, because it is a member
  of that snapshot.
- An old object that is fetched but fails the outer AEAD or the descriptor is not lost: it is refused
  with `ArtifactMaterializationFailed` carrying the artifact id. A timeout, a 5xx, an unreachable
  service or bytes whose hash is not the bound one are `ArtifactMissing` (retried), because none of them
  says the bytes are gone; only the 404 does.

**The lost set in the closure rule (stage 9 of C.4 and the snapshot check).** An entry of the lost set
takes effect **only from its epoch's position `h'`**: stage 9 of an envelope at `seq` uses only the
entries whose `h' < seq`, and an envelope at `seq <= h'` that binds that artifact (the attachment's own
create, say) is judged **without** the entry. A replica reads the position through the chain, not from
a local clock: it records `h'` with each entry, or maps the entry's `key_epoch` to the epoch record's
position. Without this rule a member that has installed the epoch and replays `(base, h']` in a rebase
would find `ArtifactClosureMismatch` where a member that applied those envelopes before the cutover did
not, which is a fork. An attachment in the receiver's lost set (`sync_lost_attachments`, as above) is
**not a reference**:
the set of logical ids a payload references, which stage 9's set equality compares with the logical
ids the delta's artifacts bind, **excludes** a lost attachment, and a delta that binds an artifact for
one is `ArtifactClosureMismatch` (the producer computes the same set, so it never names one). A
snapshot's closure is, in the same way, the attachments its rows reference **minus** the lost set;
an entry that C.8 requires to name a row (one tagged with the epoch, in the epoch's own snapshot) and
does not, or any entry whose attachment the closure still binds, is a defect of the snapshot (C.8);
every other entry whose row is absent is dormant, not a defect. Linking, unlinking and deleting a lost attachment's row follow the ordinary
commands. A member still behind `h'` that needs the artifact of a lost attachment (an envelope at
`seq <= h'` names it, and the service no longer holds it) is in the device state
`ArtifactRebootstrapRequired` (C.11): it bootstraps from a snapshot that carries the lost set. A
conformance test replays `(base, h']` on a replica that has installed the epoch and on one that has
not, and they reach one verdict.

**The attempt's rows.** A cutover or forced-rotation attempt seals under a **fresh** `K_{e+1}` (C.9), so an
earlier attempt that did not install, or one whose compare-and-swap another device won, leaves e+1 objects
under a key that was thrown away. The device therefore records an attempt's artifacts in the device-local
`sync_cutover_artifacts` (B.2), keyed by the attempt's `key_commitment_ke`, never in `sync_artifacts` at
the epoch number. For each live artifact it takes the epoch-`e` plaintext from its **local copy** when that
copy is the published plaintext and otherwise from the service's epoch-`e` object, fetched, checked
against the bound hash and opened at its expected address. **The local copy is judged by its transport
plaintext digest against the one this device recorded for that id, never by sealing it under `K_e`**: the
fixed-plaintext rule above permits one plaintext per address, and a probe seal of a different plaintext
under the same object key and zero nonce is the keystream reuse it exists to prevent. For each live entry
`(id, bound hash)` the device (a) reads its `sync_artifacts` row at `(e, id)` and, with no row or no
descriptor, has no local copy; (b) requires the row's `ciphertext_sha256` to equal the bound hash (a
producer's digest proves only its own seal, so an id someone else squatted is no local copy); (c) finds
the local bytes by the row's logical id **and part index** (the attachment's blob, or the one batch part
at that index, never by scanning the parts); (d) rebuilds the transport plaintext from the **stored**
`logical_metadata` and those bytes and compares its SHA-256 with the stored digest in constant time. Equal
means it is the published plaintext, and it is then sealed under `K_{e+1}` only, at the new id. Not equal (a
damaged or replaced blob, or rows that changed) is no local copy, never an error and never a seal, and the
service's object is the source. Because the metadata comes from the descriptor stored at the first seal or
at materialization, a later MIME or filename edit of the class-1 row cannot make an intact copy look lost.
The e+1 seal writes the row, descriptor included, **before** the put, puts the
artifact, and records the receipt after. A producer's first seal at an address where a **received** row
already holds a digest is judged against that digest, from the row's stored metadata and never the live
rows' (it seals with the expected digest, and a different plaintext is refused before any encryption), so a
second plaintext is never sealed under the one key and zero nonce. An artifact the service no longer holds and no local copy matches
is named before anything is sealed (`CutoverArtifactsLost`, carrying each such artifact); nothing is marked
lost by the refusal. A service that does not deliver, or bytes that are not the bound ones, is
`ArtifactMissing` and is retried; an epoch-`e` object that does not open, or a local failure, is
`ArtifactMaterializationFailed`. On install, the rows of the attempt whose commitment the **installed epoch
record** carries are promoted into `sync_artifacts` (descriptor and receipt kept) in one transaction with
the rebuild of `sync_live_closure` for the new epoch from those rows; the rebuild does not wait for the
outbox to empty, because it replaces the table from the accepted snapshot's closure and evaluates no prune.
A device never promotes an in-memory "current attempt", and never deletes an attempt's rows blindly at
open: a crash after the service accepted the epoch resumes by promoting the attempt the chain shows, and a
row is deleted only when the chain shows another commitment at its epoch, when the fresh-key retry has
superseded it, or when no record and no attempt are in flight. A discarded attempt's uploaded objects are
unreferenced, are never published, and are left to the service's garbage collection. A received row from before the descriptor was stored (a development or test vault only: no release has Sync) has no digest, so it is offered as lost when its service object is gone even while its bytes are held locally.

## C.10 Accepted-envelope index and retry protocol

The service's accepted-envelope index is authoritative and recovery-durable, and
survives tail truncation, snapshot bootstrap and restart. Each record is
`label "dohflow/sync-accepted/v1" ‖ uuid vault_id ‖ uuid command_id ‖ digest
idempotency_key_tag ‖ digest canonical_envelope_digest ‖ digest
immutable_metadata_commitment ‖ u64 key_epoch ‖ u64 seq ‖ opt(bytes(64))
result_ref`. It holds no plaintext key and no payload, and the exact original
command metadata is bound by `immutable_metadata_commitment`. A present `result_ref` is 1 to
64 bytes of opaque, service-chosen data (an empty one is refused), and the index holds at most
one record per `command_id` and one per tag. The service computes `canonical_envelope_digest`
itself from the received header bytes and ciphertext; a pusher's claimed digest is never
trusted.

On a push the service decides in this order:

1. look up **both** `command_id` and the tag in the index;
2. if both match one record with the same envelope digest and commitment, return
   that record's `seq` and `result_ref`, even when the request's `base_seq` is
   stale and even when its `key_epoch` is old;
3. if either lookup finds a different bound command, tag, digest or commitment, or
   the two lookups disagree, reject with `ProtocolFork`;
4. only if both identities are unknown, reject an old `key_epoch` (`EpochRejected`),
   then apply the compare-and-swap rule on `base_seq`.

A client that sees a `seq` for a command it still holds in its outbox binds the
outbox record to that `seq` and result and never replays or requeues it. A
same-identifier, different-envelope response is `ProtocolFork`, and both
envelopes are retained for diagnosis.

### Void records

A log position can be *poisoned*: an envelope that authenticates but fails the receiver checks
(C.4), or that passes them and then fails to apply deterministically. The service cannot see
this, so every replica stops there (`AuthenticatedEnvelopeInvalid`). A **void record** is how a
vault moves on. It is a signed record in the style of C.6, not a sealed object: it carries no
payload, only identifiers the service already holds, so the service can order it, verify its
claims against its own index, and mark the index.

Body: `label "dohflow/sync-void/v1" ‖ u16 protocol_version ‖ u16 suite_id ‖ uuid vault_id ‖
u64 seq ‖ uuid command_id ‖ digest envelope_digest ‖ u8 reason ‖ fingerprint signer_fingerprint ‖
i64 issued_at`. `seq` is the poisoned position `N`; `command_id` and `envelope_digest` are those
of the envelope the signer saw there; `reason` is `1` (receiver-check failure) or `2`
(deterministic apply failure). The record is `u32 body_len ‖ body ‖ 64-byte Ed25519 signature`,
identified by `SHA-256(body)`, with the strict acceptance rules and the check order of C.6. The
log position `V` the service assigns when it appends the void is not in the body, exactly as a
`seq` is not in an envelope's header.

- **Who may sign.** An authorized, unrevoked member of the chain at the epoch in force, verified
  under the key the chain holds for `signer_fingerprint`. The signature is **not authority over
  the outcome**: it makes the decision attributable, gives replicas a rollback trigger, and keeps
  spam from non-members out. What makes a replica skip a position is its own rejection of it.
- **What the service checks.** The signature and the signer (an authorized member at the
  membership head in force at the position `V` it assigns); that the vault matches; and that `seq`
  is an existing command-envelope position and that `command_id` and `envelope_digest` equal the
  index's record for it. It dedupes only an identical void (the same body id) and keeps every
  distinct void, including a second one for the exact same `seq` (corrected 2026-11-02, spec-version
  24: a same-`seq` dedupe would let a void that is inert for a signer-controlled reason block the
  genuine one for good; `03a-escalation` on `personal-cfo-g3m.26`, `personal-cfo-v98vd` AC22). It
  cannot check that the envelope is actually invalid (that needs the
  plaintext) and does not try. **It never refuses a void because an earlier void's range would
  cover it**: whether a void is honored, and so what a range covers, is decided only by replicas.
  A malicious member can append a void for a *valid* envelope; replicas ignore it, and a later
  genuine void for a poisoned position inside that range must still be accepted and honored.
- **When a replica honors it.** Only against **the stop it reached in log order**. A replica
  honors a void only if, in this order of checks (the first that fails decides the outcome, so it
  is the same on every replica): `V > seq`; no honored void already covers `seq`; `seq` is above
  the root of the snapshot the replica bootstrapped from (a position at or below the root was
  never evaluated: the void is inert as `PrecedesRoot`, and the replica treats the root as
  suspect: it checks the snapshot's recorded voids, evaluates the position from retained
  evidence, or re-bootstraps from a snapshot at or after `V`); the replica has not applied `seq`
  (one it applied it found valid); **every position below `seq` is already applied or skipped**
  (a position verified out of order is not yet "evaluated in log order", and honoring early would
  let two replicas build different ledgers and push on unreleased state); the replica is stopped
  at an invalid envelope at exactly `seq` and can judge it; the void's `envelope_digest` equals
  the digest the replica holds there; and the `command_id` is equal. A void whose digest differs
  from the replica's at its stop is a **suspected fork**, never a silent inert: an authorized
  member saw another envelope at `seq` than this replica did, which an honest service (it checks
  the digest against its index) cannot serve. The replica **halts as a log fork** (the
  `SeqConflict` class of C.4; ruled 2026-10-27 from owner decision 915.19 rules 1 and 10): the
  rule returns `ForkSuspected` and the engine halts; the same void honored at two different
  positions is the same kind of fork and halts the same way. A void with an equal digest and another `command_id` is a signer fault and is
  inert. The `reason` byte is for audit and diagnosis only. Otherwise the void is inert (retained for diagnosis, nothing
  skipped). The inert reasons `NotYetEvaluated` (the frontier is behind `seq`, or the replica is
  not stopped there yet) and `NotDeterminable` (at `seq` without a verified key) are transient: a
  replica offers the void again, in log order, when the frontier or its key state changes; every
  other reason is permanent for that void. So a malicious member cannot void a valid envelope, and
  spam does nothing. The signer must be an authorized member at the membership head in force at
  the void's position `V` (C.7 gives each position its epoch), by the same function the service
  uses, so a member revoked after `V` still signs a valid void for it. A replica stopped or
  halted keeps verifying membership and epoch records past its stop, or it could not judge a void
  that follows. `issued_at` is for audit only and is never compared with a clock. `V` comes only
  from the replica's own in-order pull of the void, never from an index-replay "void claimed by"
  response, and the same void honored at two different positions is a suspected fork, not an idempotent repeat.
  **Apply failures.** An envelope that passes the receiver checks and then fails to apply for a
  deterministic reason (the classification below) stops the replica at its position exactly as an
  invalid envelope does: nothing at or past it is applied, the outbox is untouched, and the apply
  is one transaction that leaves no partial write. The stop is the same state with a different
  audit reason (an apply-failure code), so every rule above (first stop wins, another digest at
  the position is a fork, the honor order of checks) covers both. A reason-`2` void is honored
  at a stop of either kind with an equal digest and command id; the `reason` byte and the stop's
  code are audit only. **Version scope falls out of the digest:** the void names the envelope
  digest, which binds the envelope's `engine_version`, and a replica of another `engine_version`
  never evaluates the position (R40): it is update-required there (C.13), forms no verdict, is
  not stopped on the envelope, and can neither find it invalid nor honor the void (the void is
  inert and transient for it; voids for positions BELOW its update-required stop are judged
  normally, because those envelopes were of its own version). The exits of an update-required replica are a build whose
  `engine_version` equals the envelope's, or a re-bootstrap from a snapshot rooted past the
  position of this build's `engine_version` and not inside any void range the replica holds; for
  a stop covered by an honored void, a snapshot rooted past the void that records it. A snapshot
  rooted inside a voided range is never an exit, and EVERY exit (for every kind of stop) requires a
  snapshot of this build's `engine_version` that is not rooted inside any void range the replica
  holds. The ranges counted are those of every verified void, honored or not (an update-required
  replica cannot judge them), and the service keeps every distinct void (it dedupes only an
  identical one), so a member can keep appending voids for early positions and keep recent roots inside some
  range: the snapshot exit is best-effort under such spam. The other exit, a build whose
  `engine_version` equals the envelope's, is unaffected; until one of them is available the
  replica shows "update required" at that position and applies nothing past it. A snapshot is installed only against a permit
  the status machine itself issues for the current stop after the engine verified the snapshot, so
  a stop cannot be cleared with an unverified one. A re-bootstrap whose root reaches the position
  also ends a write-set mismatch and an applied position found invalid (the recovery ADR 0074
  names), and never a fork, an equivocation, a position conflict or a void honored at two
  positions (key quarantine and re-enrollment). After a stop ends, the engine observes again from
  its cursor: the machine discards later stops while an earlier one stands. **Not an apply failure:** a replica whose apply SUCCEEDS with a write-set hash other than
  the envelope's has forked from the apply semantics (ADR 0074): it halts, with its own
  evidence, and no void answers it. Transient errors (I/O, lock, resource exhaustion,
  cancellation) never produce an apply failure. An `issued_at` outside 1970 to 9999
  is invalid at the receiver checks (C.4), so on a conforming log it never reaches apply; the
  engine's own metadata check shares the same bound and rejects it as `IssuedAtOutOfRange`.

  **What counts as deterministic.** An apply failure is a pure function of the command's payload
  and metadata and the **class-1** base state at the `engine_version`; the engine classifies by
  SITE, never by error variant. A validator that has been audited as reading nothing else raises a
  typed deterministic rejection with a stable code; every other error, including an unclassified
  invalid-command error and any SQLite error, is NOT a verdict and never stops a replica. The audit
  is proven behaviorally (the same rejection, the same code and the same write set, under two device
  time zones and two class-3 states) and the sites are listed in the engine's ledger, which a
  ratchet test enforces. A foreign-key error counts only under the schema rule that a class-1
  table's foreign keys target class-1 tables (so no class-3 or class-2 state can decide an apply),
  which a schema test enforces. The code is audit-only (honoring never depends on it). The
  registry:

  | Code | Name | Meaning |
  | --- | --- | --- |
  | `1` | `IssuedAtOutOfRange` | The command's `issued_at` is outside 1970-01-01T00:00:00Z to 9999-12-31T23:59:59.999999Z. |
  | `2` | `PayloadInvalid` | A payload field is outside its domain. |
  | `3` | `ReferenceMissing` | A row the command references does not exist on the base. |
  | `4` | `StateConflict` | The base state forbids the command. |

  A new code is a change under C.13. Moving a site from unclassified to deterministic changes only
  whether a void can name its failure, never what the command writes (both outcomes apply nothing),
  so it is not an `engine_version` change.

  **An unclassified failure is a stall, not a verdict.** A replica that meets an apply error that
  is not a deterministic rejection (an unclassified invalid-command error, a database constraint
  error, a transient error) can neither apply the command nor skip it, because no void can name
  it. With compare-and-swap and a deterministic apply, an honest producer never seals a command
  its own apply rejects, so a replica meets such an error only from a faulty or malicious
  producer; the engine therefore treats it as "blocked, transient": nothing past the position is
  applied, skipped or pushed, it retries with backoff, and the block is a typed, surfaced state
  that persists across restarts and tells the user an update may be needed (elciw). The engine
  keeps a shrink-only ledger of the unclassified sites; the follow-up bead drives it to zero
  before Sync ships to users.
  **What the engine supplies.** The replica's cursor `next_to_apply` (the lowest position neither
  applied nor skipped) never passes the stop (chain records verified past a stop do not advance
  it), starts at `root + 1` for a bootstrapped replica, and moves past a range once a void for it
  is honored; an offer whose state contradicts this is refused, never answered with a permanent
  "found valid". Voids are offered in ascending position order, and the offer stops at the first
  that is honored (or is a suspected fork), because the context is then stale. The same void
  offered again at the same position is `AlreadyHonored` and must not drive rollback and re-issue
  a second time. A position that an honored void skips, or that lies below the cursor, is not
  evaluated again when re-verified. A snapshot-bootstrapped replica seeds its ledger from the
  voided ranges the snapshot records. The ledger's canonical encoding lists ranges in strictly
  ascending order, so it is unique.
- **Range.** An honored void at position `V` skips every command envelope at positions `seq`
  through `V - 1`: later objects were built on a base that included `seq`. Membership and epoch
  records are never skipped (C.6 verifies them independently); an epoch record inside the range
  still takes effect for keys. A **snapshot** inside the range (including the snapshot coupled to
  a key-changing epoch) was built on poisoned state: it is never a valid bootstrap root, and a
  bootstrapping device uses one before `seq` or one at or after `V` that records the void. A void
  whose `seq` an earlier **honored** void already covers is inert, so the range is exactly the
  first honored void's; an earlier void that was itself inert (it named a valid envelope, or one
  the replica had not yet evaluated) covers nothing. A void for a position at or after `V` is an
  independent poisoning and is honored on its own.
- **No snapshot and no cutover while halted.** A replica stopped at a poisoned position publishes
  no snapshot, performs no key-epoch cutover and pushes nothing.
- **The index.** The accepted-envelope index (above) keeps the record of every position a void
  names and records **"void claimed by `<void id>`"** against that position only. The service
  cannot know whether a void was honored, so it never says a position *is* voided: an exact replay
  returns the original `seq` plus any void claims, and the client decides from its own verdict,
  rolling back and re-issuing only if it honored that void (after an inert void on a valid
  envelope, which every replica applied, the claim is just a claim). A replica never re-applies a
  position it skipped. A claimed position's `command_id` and idempotency-key tag are never
  reusable, either way.
- **Re-issue.** The issuer of every voided command rolls it back through rebase (ADR 0074
  Decision 2) and re-issues it as a **new command with a new `command_id` and a new idempotency
  key** (reusing the key is a `ProtocolFork`), through the producer rule of C.4.
- **Evidence.** The poisoned ciphertext and the void are retained, not garbage-collected before a
  snapshot that supersedes the range, and a snapshot taken past a void records the voided ranges
  and the void ids in its metadata.

## C.11 Typed Sync failures

`NonceStateLost`, `ProtocolFork`, `InvalidIdempotencyKey`, `MalformedObject`
(any CBE1 or container violation), `UnsupportedProtocol`, `UnsupportedSuite`,
`EpochRejected`, `EpochRecordInvalid`, `KeyCommitmentMismatch`,
`MembershipChainInvalid`, `NoAuthorizedDevice`, `SnapshotTooLarge`,
`StaleMembershipHead`, `BadEpochSequence`, `CutoverHeadNotRevoke`,
`GrantHeadNotAdd`, `EpochRecordMissing`, `EpochEquivocation`,
`MembershipChainFork`, `SyncHalted`, `StateRolledBack`, `ArtifactDescriptorChanged`,
`ArtifactMaterializationFailed`, `ArtifactRebootstrapRequired`, `ArtifactClosureMismatch`,
`ArtifactBindingMismatch`,
`AuthenticatedEnvelopeInvalid` (an envelope that authenticates but fails the receiver checks at a
log position, C.4 "Push and producer rules"; neither a fork nor retryable) and
`ArtifactMissing` (an artifact id the service cannot deliver; a cutover that cannot fetch the old
bytes of an artifact while the service is unreachable is refused with it, C.9),
`CutoverArtifactsLost` (a cutover or rotation that would leave artifacts gone from the service and from
this device out of its closure, naming each one; it publishes nothing and changes nothing, and only the
owner's explicit confirmation of the same set moves past it, C.7 and C.9) and `LostSetChanged` (a
confirmation that names a set other than the one the cutover would lose). Each fails closed,
mutates nothing, and retains diagnostic evidence.

`SnapshotTooLarge` covers a snapshot plaintext above 2^30 bytes (C.8) and a closure above 2^20 ids
(C.3). `ArtifactClosureMismatch` is a delta whose artifacts, once held and verified, are not a valid closure
of the payload: a wrong set, a batch that cannot be joined, or a rebinding; stage 9(b) of C.4 and C.9
list the cases. `ArtifactBindingMismatch` is the **service's** refusal, made only where every receipt is
already required (a push after the receipt check, `publishSnapshot`, `installEpoch`), when header field
18 is not the binding commitment (C.3) of the stored ciphertexts' SHA-256 values in the order of field 17's
list; the protocol document names the steps. `ArtifactRebootstrapRequired` is a **device** state, not a service error: a
required artifact is neither held by this device nor fetchable from the service within its published
retention window (ADR 0074 Decision 1; sync-service-protocol 4.10). The device retains its outbox,
bootstraps from the current complete snapshot, and uploads any artifact it still holds locally before it
reissues a reference; it never drops the reference or rebuilds it from a stale base. A cutover that
cannot re-address an artifact (C.9) is not this state: it is refused with `ArtifactMissing`,
`ArtifactMaterializationFailed` or `CutoverArtifactsLost`, each carrying the artifact id or ids.

## C.12 Portable bundle container

The portable export of Part B is protected by the vault password alone, with no
separate export secret, as an encrypted container. This applies the owner's
decision on the bundle, including the conditions of the adversarial review.

### Header

`magic "DFPX"` (4 ASCII bytes), `u16 container_version = 1`, `u32 header_len`,
then the header, which is also the manifest's authenticated context:
`label "dohflow/export-header/v1" ‖ u16 container_version ‖ u8 kdf_profile ‖ u32
memory_kib ‖ u32 time_cost ‖ u32 parallelism ‖ 32 raw bytes salt ‖ u32
object_count ‖ u32 chunk_size`. `chunk_size` is `1048576`.

- **KDF allowlist.** `kdf_profile` is exactly `1` (Argon2id, 65,536 KiB, time 3,
  parallelism 1) or `2` (Argon2id, 262,144 KiB, time 4, parallelism 1). A writer
  uses at least profile `1` and **never** the legacy 19 MiB profile. A reader
  accepts only those two, requires the stored three values to equal the profile's
  exact values, and rejects anything else **before** it spends memory on the KDF.
- **Fresh salt.** The 32-byte salt is random and fresh for every export, never the
  vault envelope's salt. A retry draws a new salt and therefore a new header hash.

### Keys

`KEK = Argon2id` (version `0x13`) over the password, the salt and the profile
parameters, with a 32-byte output. With
`header_hash = SHA-256(header bytes)`, object `i` (counting the manifest as
object 0) uses the key `Expand(KEK, label ‖ digest header_hash ‖ u32 i)`, where
the label is `"dohflow/export-manifest-key/v1"` for `i = 0` and
`"dohflow/export-object-key/v1"` for `i >= 1`. **Each derived key seals exactly
one plaintext** under the fixed zero nonce.

### Objects

Every logical file is split into chunks of at most `chunk_size` plaintext bytes;
each chunk is one object, so a large document is chunked rather than sealed whole.
A zero-length logical file is one object: an empty final chunk (`chunk_index` 0,
`final` 1, `plaintext_length` 0).
After the header the container holds `object_count` objects, each `u32 length`
then ciphertext. `object_count` is at least 1 and at most `2^20`. Object 0 is the
canonical-JSON `manifest.json` of Part B: it is a single object, never chunked,
with a plaintext of at most `2^28` bytes. The AAD of object `i` is `label
"dohflow/export-object-aad/v1" ‖ digest header_hash ‖ text(255) path ‖ u32 index ‖
u32 chunk_index ‖ u8 final ‖ u64 plaintext_length`, which binds the header, path,
position and length. `chunk_index` counts the chunks of one path from 0, and
`final` is `1` for the last chunk of a path and `0` otherwise. The manifest's
own AAD uses path `manifest.json`, index `0`, chunk index `0` and `final` `1`.

The manifest **commits the object set**: it lists the object count and, for every
object after the manifest, its index, path, chunk, ciphertext length and
ciphertext SHA-256, and a reader enforces the exact set (an object not listed, or
a listed object absent, is `Corrupt`). The manifest's `object_count` equals the
header's, and the manifest lists exactly the objects `1` to `object_count - 1`.

### Outcomes

A malformed header or container is `Corrupt`. A failure to authenticate object 0
is `WrongPassword` (it can also mean a tampered header, which the AAD binds). A
failure on any later object, or a mismatch with the manifest, is `Corrupt`. The
typed outcomes of Part B apply unchanged.

## C.13 Compatibility and change control

- A reader supports an explicit, documented range of `protocol_version`,
  `container_version` and `suite_id` values and refuses the rest with a typed
  error. No version promises that every future version opens.
- Any new field, label, kind or registry value is a new version of its structure,
  and a changed derivation is a new label version (`/v2`), never a silent edit.
- The first bytes of every clear header and container are frozen across all protocol
  versions: a header starts with `label "dohflow/sync-header/v1" ‖ u16 protocol_version`
  and a container with `magic "DFSY" ‖ u16 container_version`. A newer layout changes
  `protocol_version` or `container_version` and leaves those prefixes alone, so an older
  reader reports `UnsupportedProtocol` or `UnsupportedContainer` (an update-required
  state) instead of `MalformedObject`. A reader checks the version before it trusts any
  later field.
- `engine_version` is checked as it is parsed: a header whose value is not 1 to 64
  bytes of printable ASCII is `MalformedObject`.
- A change to this part bumps `spec-version` and requires new reviewed vectors.
- `engine_version` and `schema_version` skew is handled by ADR 0074 (R40): the
  client asks the user to update before continuing.
- `engine_version` is opaque printable ASCII (`0x21..=0x7e`), 1 to 64 bytes, compared byte
  for byte for equality and never ordered. It names the **apply semantics**, not the
  release: two builds with the same value produce the same rows and the same write-set hash
  from the same payload, metadata and base state. DohFlow writes `dohflow-engine-N` for a
  positive integer N, and increments N, in the same change, whenever a change to `apply`
  alters what it writes for an unchanged payload and base. A replica that receives an
  envelope or snapshot whose `engine_version` it does not equal is in the update-required
  state; it never guesses compatibility. For an envelope that state is a stop at its position
  (nothing at or past it is evaluated or applied; no verdict is formed), recomputed on every
  start and so not persisted; its exits are in C.10. A change to what the receiver checks accept
  (such as the `issued_at` bound of spec-version 15) is a change of `engine_version` under this
  rule; it is made before `dohflow-engine-1` is pinned, so no envelope of the first value exists
  without it. (A vault reading back its own operation-log rows
  is not gated by this.) The value
  an operation-log row stores is the one the producing build wrote, unchanged. (The first
  value is `dohflow-engine-1`.) The stage-9(b) verdicts of C.4 (the canonical-split rule, the record-id
  rules and the hash binding of C.9) and the batch decoder's acceptance set are part of what the engine
  version names; the change that adds them is `dohflow-engine-3`. The restore question's five commands and the `authorization` member of `CommitImportedTransaction` (spec-version 54) are `dohflow-engine-6`. The snooze and dismiss retirement (spec-version 56) is `dohflow-engine-7`, and the three attachment commands (spec-version 57) are `dohflow-engine-8`. The household-day stamp of a new account's opening balance (spec-version 69) is `dohflow-engine-9` (provisional; it settles at merge). The `lost_attachments` manifest member, the receiver's lost set and the stage-9 and snapshot closure rules that exclude it (spec-version 58) are `dohflow-engine-10` (provisional; it settles at merge).

## C.14 Conformance tests and vectors

**Vector file versions.** Each JSON vector file carries two version numbers, and a consumer pins
both. The `-vN` in the file name is the **schema** (layout) version of the file: it changes only
when the layout of the file changes, so a parser written for `-v1` keeps reading `-v1`. The
`vectors_version` field inside is the **content** version: it bumps whenever any case's input or
expected outcome changes, so a consumer that pinned an older content version knows its cases are
stale. Adding a case is a content change too.

The membership chain and its epoch records have their own **public conformance vectors**,
`docs/architecture/vectors/membership-chain-v1.json` (`vectors_version` 1): valid chains
(genesis only, add with a grant, revoke with a cutover, forced rotation, incremental extension,
idempotent duplicates) and invalid ones (unsigned and mis-signed records, signer not a member or
revoked, wrong version or `prev_id`, forks, fingerprint, device-id and public-key reuse, revoke
that does not repeat its add, revoke of the last member, small-order and non-canonical keys and
signature parts, missing, mis-ordered or equivocating epoch records, wrong recipients, a reused
key, a changed `S`, unsupported protocol and suite). Each case is a list of steps and each step
states the outcome as the C.11 failure name and the position of the offending record, never an
implementation's own error names. The file holds only public data; the seeds that produced it live
only in the Rust generator (`crates/sync-core/tests/membership_vectors.rs`), which fails if the file
drifts. A change to the file is a change to this part and follows C.13.

`docs/architecture/vectors/void-honor-v1.json` (`vectors_version` 1) pins the honor rule of C.10
"Void records" as semantic inputs only: each case is a sequence of offers of a void (its position
`V`, the `seq`, command id and digest it names) to one replica in a stated state (its status, the
lowest position it has not applied or skipped, the root of the snapshot it bootstrapped from, and
whether it can judge the position), with the outcome: honored for the range `seq` to `V - 1`,
inert for a named reason, or a suspected fork. It includes the in-order requirement, a transient
void honored once the replica catches up, an inert void that never blocks a later genuine one, and
the precedence of the checks. A change to the file follows C.13.

`docs/architecture/vectors/envelope-invalid-v1.json` (`vectors_version` 1) pins the pipeline-level
verdict of C.4 "When an envelope is found invalid": sealed envelope containers built from
synthetic keys over a sample membership chain (device A adds device B in epoch 1, then revokes it
in a cutover into epoch 2), each with the state of the replica (its verified chain, which epoch
keys it holds, and the newest epoch record positioned before the envelope) and the expected
verdict: valid, invalid, or not determinable. Flipped ciphertext and tag bytes, a truncated
ciphertext, an undecodable plaintext, a rejected receiver check, a device revoked before the
position, a device granted after it (identical on a short and a long chain), a past and a future
epoch at the position, and an unparseable container (invalid even with nothing else known) are
invalid; no verified key, a position the replica has not reached, and a bad envelope while either
is missing are not determinable. The epoch keys are not in the file: they derive from a labeled
formula the file states. A change to the file follows C.13.

`docs/architecture/vectors/check-envelope-v1.json` (`vectors_version` 2) pins the receiver checks
of C.4 for every implementation that decrypts: a header and a plaintext as bytes, the idempotency
tag the receiver's own tagger returns for the plaintext's key (an input, because the tag secret is
not in the file), and the expected outcome, which is `ok`, `MalformedHeader` or
`MalformedPlaintext` (the bytes do not decode), or the name of the **first** failing check in the
order `NotAnEnvelope`, `ObjectIdMismatch`, `DeviceMismatch`, `TagMismatch`,
`MetadataCommitmentMismatch`, `NonceDomainMismatch`, `ManifestCommitmentMismatch`,
`IssuedAtOutOfRange` (the last also pins the exact bounds, with cases at 1970-01-01T00:00:00Z,
9999-12-31T23:59:59.999999Z and one microsecond outside each). What is normative is that the envelope is valid or invalid (any outcome but `ok` is invalid, decode
failures included); the specific error is normative for every single-defect case and informative
(the reference order) for the multi-defect cases, where another implementation must agree the
envelope is invalid but may report a different first error. The tagger answer in each case is
`HMAC-SHA256` under the sample tag key over the label and the plaintext's canonical 16-byte
idempotency key, so an implementation that tags the wrong input fails a vector. Valid cases
(including empty and non-empty delta manifests), one or more single-defect cases for every check,
decode failures (truncation, trailing bytes, unknown actor types, a non-v4 idempotency key) and
multi-defect cases that pin the order are included. Because the void rules of ADR 0074
Addendum D make these checks consensus-critical, two implementations that disagree on any case
would split a vault, so the file is part of the protocol: adding a check without a vector fails the
reference test, and a change to the file follows C.13. The checks that need the membership chain
or the AEAD key are the caller's (C.4) and are not in this file.

The reference test recomputes every vector below and fails if the document and
the code differ. Every input is synthetic and listed here, so a third
implementation can reproduce each vector from this part alone. A repeated byte is
written `N x 0xNN`.

| Input | Value |
| --- | --- |
| `vault_id` | 16 x `0x11` |
| Protocol constants | `protocol_version` 1, `suite_id` 1, `kem_id` `0x0020`, `key_epoch` 1 |
| Device A | `device_id` 16 x `0xa1`; Ed25519 public key 32 x `0xe1`; KEM (X25519) public key 32 x `0xc1` |
| Device B | `device_id` 16 x `0xb1`; Ed25519 public key 32 x `0xe2`; KEM (X25519) public key 32 x `0xc2` |
| `K_e` (epoch 1) | the 32 bytes `00 01 02 ... 1f` |
| `K_e` (epoch 2, used only by `artifact_id_epoch2` and `artifact_id_readdress_epoch2`) | the 32 bytes `40 41 42 ... 5f` |
| `S` | the 32 bytes `20 21 22 ... 3f` |
| Idempotency key | `4a3b2c1d-9e8f-4a7b-8c6d-5e4f3a2b1c0d` as 16 raw bytes |
| Command metadata | `command_id` `01938f2e-7c1a-7b3d-9a4e-123456789abc`; `correlation_id` 16 x `0x22`; `causation_id` absent; `actor_type` 1; `actor_id` `device-a-user`; `issued_at` 1_790_000_000_000_000; `device_id` = device A |
| Sample header fields | `base_seq` 41; `payload_schema_version` 1; `engine_version` `dohflow-0.3.0`; `schema_version` 55; `invocation_counter` 0; the snapshot's `object_id` 16 x `0x33`; `nonce_domain` and fingerprint as derived for device A |
| Genesis snapshot id | `genesis_epoch_record_id` 32 x `0x5a` (the input of `genesis_snapshot_id`, C.8) |
| Key-changing snapshot id | `epoch_record_id` 32 x `0x5a` (the input of `key_changing_snapshot_id`, C.8) |
| Envelope plaintext | `write_set_hash` 32 x `0x44`; payload `{"amount_minor":"-1250","currency":"USD"}`; the delta manifest is the two sample artifact ids in ascending byte order, each followed by its ciphertext hash (32 x `0x31` for `artifact_id_epoch1`, 32 x `0x32` for the other); the sample envelope and snapshot headers carry field 17 `artifact_manifest_commitment` and field 18 `artifact_binding_commitment` (the binding of those two hashes in id order) |
| Local storage ids | 32 x `0x5a` and 32 x `0x6b`; the manifest commitment covers the two epoch-1 artifact ids |
| Attachment ids (the attachment-address vectors) | 16 x `0x07` for `attachment_artifact_id_epoch1`, 16 x `0x08` for `attachment_artifact_id_epoch1_other_id`; both over the storage id 32 x `0x5a` and `K_e` of epoch 1 |
| Sample artifact | `artifact_kind` 1; plaintext `synthetic document` (18 bytes); `logical_metadata` `{"mime_type":"text/plain"}`; the address and keys of the first storage id at epoch 1 |
| Void | `seq` 42; `command_id` and `envelope_digest` those of the sample envelope; `reason` 1; signer device A; `issued_at` 1_790_000_003_000_000 |
| Membership | record 1: `version` 1, `prev_id` absent, `action` 1 (add), signer and added device A, `issued_at` 1_790_000_001_000_000; record 2: `version` 2, `prev_id` the id of record 1, `action` 1, signer device A, added device B, `issued_at` 1_790_000_002_000_000 |
| Epoch records | genesis sample (`epoch_header_genesis`): `reason` 1, `key_epoch` 1, `membership_head` the id of membership record 1, `prev_epoch_id` absent, sealer device A. Grant sample (`epoch_header`, `hpke_info_recipient_b`, `hpke_aad_recipient_b`): `reason` 3, `key_epoch` 1, `membership_head` the id of membership record 2, `prev_epoch_id` 32 x `0x99` (the id of a genesis record whose body no vector computes), sealer device A, recipient device B |
| Write-set sample | rows `(ledger_transactions, 16 x 0x01, 32 x 0x51)`, `(accounts, 16 x 0x02, 32 x 0x52)`, `(accounts, 16 x 0x01, 32 x 0x53)` |
| Export | password `synthetic-export-password`; profile 1; salt 32 x `0x77`; `object_count` 2; `chunk_size` 1048576 |
| Export objects | object 0 path `manifest.json`, index 0, chunk 0, final 1; object 1 path `data/accounts.jsonl`, index 1, chunk 0, final 1, plaintext `{"id":"1","name":"Checking"}` followed by a line feed (29 bytes) |
| Export manifest values | `app_version` `dohflow-0.3.0`; `schema_version` `"55"`; `inventory_version` `"1"`; `object_count` `"2"`; `artifacts` empty; one `tables` entry with `name` `accounts`, `class` `"1"`, `row_count` `"1"`, `sha256` the SHA-256 of the row file's 29 bytes, and `columns` `id` with `kind` `text` and `name` with `kind` `text`; one `objects` entry for object 1 (`index` `"1"`, `chunk` `"0"`, `path` `data/accounts.jsonl`, with the ciphertext's length and SHA-256) |

The vectors `aead_key_a_envelope` and `aead_key_b_envelope`, and
`nonce_domain_a_envelope` and `nonce_domain_b_envelope`, are computed from the
**same** `K_e` and two device fingerprints: they differ, so two devices sealed the
same epoch key by a grant never share an AEAD key or a nonce domain.

The 199-byte HPKE `info` is confirmed against the HPKE crate that `personal-cfo-1cltt.2`
selected (`hpke` 0.13.0; see the known-answer vectors file below). The grant sample's `prev_epoch_id` is a declared
placeholder, so the epoch-chain link has no byte vector here; the implementing
bead's real-hash tests cover it.

Beyond the byte vectors, the reference test enforces: rejection of trailing
bytes, truncation, a wrong label, an oversize length, a bad presence byte, invalid
UTF-8, an unsupported version and a counter above the cap; the dual-identity field
rules per object type; the UUIDv4-only idempotency rule; tamper of the clear tag
or commitment failing authentication; distinct AEAD keys for devices with equal
counters even when a hostile service offers overlapping nonce domains;
`NonceStateLost` on a register rollback and a forced rotation at the cap; the
service backstop accepting only exact retries; unlinkable artifact addresses
across epochs and vaults; an order-independent, exact manifest commitment and its
presence rule (absent for an envelope with no artifacts, always present for a
snapshot); strictly ascending manifest lists; the raw-byte ordering of
`write_set_hash`; a fingerprint that covers the suite, the KEM id and a
variable-length key; the freshness, sequencing and catch-up rules of C.6 (a stale-head anchor from a
since-revoked member; catch-up across two cutovers and across a cutover followed by
an add; a forged intermediate and a non-newest anchor; the reason and head
coupling; a membership record with no epoch record; a forced rotation; equivocation
at the newest position and at a genesis position; a forked chain with its recovery;
a rolled-back state, an add racing a cutover whose grant seals the pre-cutover key,
and its retry at the new head; a forced rotation that moves the membership head
(refused, so an add or revoke cannot bypass its coupled grant or cutover); the
epoch-position rule with its exact boundary (an envelope at `seq` equal to the
position belongs to the old epoch); exact 32-byte suite-1 key lengths with a layout
that still carries longer keys; and duplicate write-set rows (refused);
refusal, before encryption, of a changed descriptor for a published artifact
address; rejection of an altered artifact object or a wrong address; HPKE `info`
binding every recipient, epoch, sealer, membership head and record header; and the
export header's exact KDF allowlist, object-count bound and per-object AAD binding.

The implementing beads must add, with the crates they choose, these tests that
the reference cannot run: the RFC 8032 and RFC 9180 known-answer vectors;
`verify_strict` rejection of small-order and non-canonical signatures; a forged,
unsigned sealed-key set; a replayed old-epoch sealed blob; a record that seals
different keys to different recipients; a membership chain with a gap, a fork, a
reused fingerprint and a revoked signer; the stale-head record signed by a
since-revoked member, the catch-up walk and the equivocating epoch records, with
real signatures and real hashes of full bodies; an add whose `prev_id` is stale
refused by the service, and the grant that seals the pre-cutover key refused by a
recipient (`personal-cfo-v98vd` and `personal-cfo-1cltt`);
a changed artifact descriptor refused before encryption, end to end;
cross-implementation canonical-JSON vectors for 64-bit integer strings, duplicate
keys and lone surrogates; and the revocation-cutover simulator suite extended with
the F5 retry-order case.

`docs/architecture/vectors/hpke-rfc9180-x25519-v1.json` holds the RFC 9180 known-answer
vectors for the key-set sealing suite. RFC 9180 Appendix A has no DHKEM(X25519, HKDF-SHA256)
with AES-256-GCM entry (A.1 is AES-128-GCM), so the file vendors the two entries of the CFRG
vector file (commit `5f503c5`, SHA-256 `61fc662f...3ede6`) with mode 0, KEM `0x0020`, KDF
`0x0001` and AEAD `0x0001` (A.1) or `0x0002` (suite 1), keeping the sequence-0 encryption of
each, with the provenance in the file. The Rust test opens the published ciphertext with the
published recipient key and reproduces `enc` and the ciphertext from the published `ikmE`, both
through the code that seals in production. The same test file seals and opens the 199-byte
`hpke_info_recipient_b` of this part, which settles the note above that it should be
confirmed against the HPKE crate. The RFC 8032 section 7.1 vectors (TEST 1 to 3) are in
`crates/vault-crypto/tests/sync_records.rs`.

## Vector listing

Each line below is one vector as lowercase hex, in the order the reference test
computes them. A name's meaning is the derivation of the same name in C.3 to
C.12: for example `header_envelope` is the clear header of the sample envelope,
`envelope_container` is the complete wire object, and `export_manifest_json` is
the canonical manifest whose bytes the export vectors seal.

<!-- sync-vector: fingerprint_a=d3804ba59759f53af251f158f18364a228fa5c5db0f31edd8fcb5d4fde71c608 -->
<!-- sync-vector: fingerprint_b=388483da46033bcf0263edfdbb306bb56114a32c56ebb500cc52813227fdff17 -->
<!-- sync-vector: aead_key_a_envelope=0c5c10840d720abfc446d20b9f510c3c064583c62fd2ace6a6911347a3e7b5f6 -->
<!-- sync-vector: aead_key_b_envelope=98327c534570f357b1ddffb66ef9ea12fea8e53420dc4067a3d013ffb452dde0 -->
<!-- sync-vector: aead_key_a_snapshot=fc9bee5ab472d6afc355b6f6e943f0877b7bc3799b9e9e8836a106bc89e21f8c -->
<!-- sync-vector: nonce_domain_a_envelope=03f7cf26 -->
<!-- sync-vector: nonce_domain_b_envelope=7051fcce -->
<!-- sync-vector: nonce_a_envelope_counter0=03f7cf260000000000000000 -->
<!-- sync-vector: nonce_a_envelope_counter1=03f7cf260000000000000001 -->
<!-- sync-vector: idempotency_tag_key=4404ee3c509bd231d87b0adc99c1e40ad3da12199898bb827e34d6f21c890e3f -->
<!-- sync-vector: idempotency_tag=06fa9d92e5203243401aa8c29e960bb67d25c7f9b7d148279ce2ad2fea1a5e1b -->
<!-- sync-vector: immutable_metadata_commitment=885a1199f22775ad785e88bac193d96ef2c4ba0d84665d83c77ae72035b68053 -->
<!-- sync-vector: key_commitment_ke=c7c2f442f9197f13cd691a7ced1edf498d263a16fd0d0604091294e616fb9eb0 -->
<!-- sync-vector: key_commitment_s=4576446220850b7883789181f26831271e57bc082d0a24074466a53a21405644 -->
<!-- sync-vector: artifact_id_epoch1=d250092c040686d891c21151a01b44a593e22451b71f872fbf367c9327fd90de -->
<!-- sync-vector: artifact_id_epoch2=b8532c2b8f48fc07410d0fcaab93293882b32a0dc4cbb6d9263ddd4d5b708273 -->
<!-- sync-vector: artifact_id_readdress_epoch2=684c15bc0b06fbaa3d36a0ee22f46e32c230390ab1b98f934c004016d0dba999 -->
<!-- sync-vector: attachment_artifact_id_epoch1=82d7d60728017d61dfb971b8d8ac4f484cb432b88bd4ddef742880aa787e4f3f -->
<!-- sync-vector: attachment_artifact_id_epoch1_other_id=347c6a6e9d8143f366d297b4616729b5e0c6d92e542cbd1486b3a868c5344185 -->
<!-- sync-vector: genesis_snapshot_id=2485cd189d53493584d44603bc2083d4 -->
<!-- sync-vector: key_changing_snapshot_id=5320606013114aeca889f16a2e205224 -->
<!-- sync-vector: artifact_manifest_commitment=e9f048d0e627a918249c19bd2df94315be7373469a5af23869cd32c65cd88631 -->
<!-- sync-vector: artifact_binding_commitment=f646c659aaa2849bee882e638824f465c31be3d29ecdd49416278e34c3d71817 -->
<!-- sync-vector: artifact_binding_commitment_empty=e30750db1b856820b86032ab3235ce315e98dec24c6e34ef76243ad2a1be7bef -->
<!-- sync-vector: artifact_binding_commitment_2=92bae898ceb1bdb96c06faec67b4812accb9f066056b01debd998d00da274990 -->
<!-- sync-vector: write_set_hash_sample=5e2ef15d19742bcf1f39b0071f115a9c5b1f427f11eb3eb3468cf08bbdfe3f11 -->
<!-- sync-vector: artifact_object_key=57441986f4b6610011f5efa0aa280eb3dd5f415d6275d4e823e03048851944e1 -->
<!-- sync-vector: artifact_aad=001c646f68666c6f772f73796e632d61727469666163742d6161642f76310001111111111111111111111111111111110000000000000001d250092c040686d891c21151a01b44a593e22451b71f872fbf367c9327fd90de -->
<!-- sync-vector: artifact_object_ciphertext=f1f50189e96ae26161ba2f22e85de9e62984dcab08765606008cca460cc1fb9196f03d2e5812253729b9deb7ea32b967dba157284121dd8874b4594124d7db5a4b935776569576d048cbd279d2086033abafa954db60a99b90f37fcdc750299eaccf4906b3a9c7203ba567abfbd4c32d2e550266430b335d6c540338abfbb4f6a8e8bf06eec43c19e20b7446e292e714976718297e6deecfe928162de967c50141ffd6f4e76eccf2a7425b7b6f2765dd684badf75a -->
<!-- sync-vector: artifact_container=44465341000100000000000000b5f1f50189e96ae26161ba2f22e85de9e62984dcab08765606008cca460cc1fb9196f03d2e5812253729b9deb7ea32b967dba157284121dd8874b4594124d7db5a4b935776569576d048cbd279d2086033abafa954db60a99b90f37fcdc750299eaccf4906b3a9c7203ba567abfbd4c32d2e550266430b335d6c540338abfbb4f6a8e8bf06eec43c19e20b7446e292e714976718297e6deecfe928162de967c50141ffd6f4e76eccf2a7425b7b6f2765dd684badf75a -->
<!-- sync-vector: artifact_receipt=0017646f68666c6f772f73796e632d726563656970742f7631111111111111111111111111111111110000000000000001d250092c040686d891c21151a01b44a593e22451b71f872fbf367c9327fd90de00000000000000b543fbedf8f595f55a08335e9d8615ed1d5a4f84c20370464082af140c2dc0cec2 -->
<!-- sync-vector: header_envelope=0016646f68666c6f772f73796e632d6865616465722f763100011111111111111111111111111111111100000000000000010101938f2e7c1a7b3d9a4e123456789abc0106fa9d92e5203243401aa8c29e960bb67d25c7f9b7d148279ce2ad2fea1a5e1b01885a1199f22775ad785e88bac193d96ef2c4ba0d84665d83c77ae72035b68053a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1d3804ba59759f53af251f158f18364a228fa5c5db0f31edd8fcb5d4fde71c60803f7cf2600000000000000000000000000000029000000010000000d646f68666c6f772d302e332e300000003701e9f048d0e627a918249c19bd2df94315be7373469a5af23869cd32c65cd8863101f646c659aaa2849bee882e638824f465c31be3d29ecdd49416278e34c3d71817 -->
<!-- sync-vector: header_snapshot=0016646f68666c6f772f73796e632d6865616465722f7631000111111111111111111111111111111111000000000000000102333333333333333333333333333333330000a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1d3804ba59759f53af251f158f18364a228fa5c5db0f31edd8fcb5d4fde71c608fc89840d00000000000000000000000000000029000000010000000d646f68666c6f772d302e332e300000003701e9f048d0e627a918249c19bd2df94315be7373469a5af23869cd32c65cd8863101f646c659aaa2849bee882e638824f465c31be3d29ecdd49416278e34c3d71817 -->
<!-- sync-vector: envelope_plaintext=0022646f68666c6f772f73796e632d656e76656c6f70652d706c61696e746578742f763101938f2e7c1a7b3d9a4e123456789abc2222222222222222222222222222222200010000000d6465766963652d612d757365724a3b2c1d9e8f4a7b8c6d5e4f3a2b1c0d00065bfeda25e000a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a144444444444444444444444444444444444444444444444444444444444444440000000233a46ad663dbac24a2db72929a54f8d144a68eb05f092048e4952a187c02d0b33232323232323232323232323232323232323232323232323232323232323232d250092c040686d891c21151a01b44a593e22451b71f872fbf367c9327fd90de3131313131313131313131313131313131313131313131313131313131313131000000297b22616d6f756e745f6d696e6f72223a222d31323530222c2263757272656e6379223a22555344227d -->
<!-- sync-vector: envelope_ciphertext=269513d4bfcfeed5008ee354fe9fb09a4c87f5fb50f5ad2dfdf339b51f68d87fe7c4bc4b71e2df9aa4a90c49dd0235908081d9552773d5b820257dccca1abdf35763f16fbe8313bded923fe001c9b413b7ebbfcb39b2d7a97720992fca3b2f62c886f6854422267face5c2c68598cdafba37d9ec070967180e3c12baaa495002c9bb98c824c03a52fb8e3820f9d712cd1fa2633fbd38c02390cb80bac93f8192a0ada76eb353e300b5f9239c99c9987e8d369f0c3bc5351283db45172723d044efa955aeadb5f89581adfe8959b2913e023fe02732347575185d6bb06dd3eca6b0f5a5ebc0b2dd13cdabaa2f7d4e8580ed09f7bce253f524206ae83a356c5e0d44c5290095f450a3d7fc7ccfb5553723fb126a193828cb2ba35915498eaa774abf4a8479785698a8a43ffc3924ec0823f17ab4b186b3c9c474d897650862298d42cadc90add534dede7d469b12b7d0f6bc077e9d0d3b5130d602eb99e045837c -->
<!-- sync-vector: envelope_digest=797caa9d50d0c4b068714acae83eded976d7a26972817cbbdffab5eb99096c95 -->
<!-- sync-vector: envelope_container=444653590001000001240016646f68666c6f772f73796e632d6865616465722f763100011111111111111111111111111111111100000000000000010101938f2e7c1a7b3d9a4e123456789abc0106fa9d92e5203243401aa8c29e960bb67d25c7f9b7d148279ce2ad2fea1a5e1b01885a1199f22775ad785e88bac193d96ef2c4ba0d84665d83c77ae72035b68053a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1d3804ba59759f53af251f158f18364a228fa5c5db0f31edd8fcb5d4fde71c60803f7cf2600000000000000000000000000000029000000010000000d646f68666c6f772d302e332e300000003701e9f048d0e627a918249c19bd2df94315be7373469a5af23869cd32c65cd8863101f646c659aaa2849bee882e638824f465c31be3d29ecdd49416278e34c3d718170000000000000160269513d4bfcfeed5008ee354fe9fb09a4c87f5fb50f5ad2dfdf339b51f68d87fe7c4bc4b71e2df9aa4a90c49dd0235908081d9552773d5b820257dccca1abdf35763f16fbe8313bded923fe001c9b413b7ebbfcb39b2d7a97720992fca3b2f62c886f6854422267face5c2c68598cdafba37d9ec070967180e3c12baaa495002c9bb98c824c03a52fb8e3820f9d712cd1fa2633fbd38c02390cb80bac93f8192a0ada76eb353e300b5f9239c99c9987e8d369f0c3bc5351283db45172723d044efa955aeadb5f89581adfe8959b2913e023fe02732347575185d6bb06dd3eca6b0f5a5ebc0b2dd13cdabaa2f7d4e8580ed09f7bce253f524206ae83a356c5e0d44c5290095f450a3d7fc7ccfb5553723fb126a193828cb2ba35915498eaa774abf4a8479785698a8a43ffc3924ec0823f17ab4b186b3c9c474d897650862298d42cadc90add534dede7d469b12b7d0f6bc077e9d0d3b5130d602eb99e045837c -->
<!-- sync-vector: void_body=0014646f68666c6f772f73796e632d766f69642f76310001000111111111111111111111111111111111000000000000002a01938f2e7c1a7b3d9a4e123456789abc797caa9d50d0c4b068714acae83eded976d7a26972817cbbdffab5eb99096c9501d3804ba59759f53af251f158f18364a228fa5c5db0f31edd8fcb5d4fde71c60800065bfeda53a6c0 -->
<!-- sync-vector: void_id=1710501ef2390f7bfb2350b142bd2b2a2ab466bc98376df39390892e5504e62d -->
<!-- sync-vector: membership_body_1=001a646f68666c6f772f73796e632d6d656d626572736869702f76310001000100201111111111111111111111111111111100000000000000010001d3804ba59759f53af251f158f18364a228fa5c5db0f31edd8fcb5d4fde71c608a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e100000020c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c100065bfeda352240 -->
<!-- sync-vector: membership_id_1=453a0ac4429a0e0a7d7e8b425defb17fe6f56833361f1a07e9290725bf9e82a0 -->
<!-- sync-vector: membership_body_2=001a646f68666c6f772f73796e632d6d656d626572736869702f763100010001002011111111111111111111111111111111000000000000000201453a0ac4429a0e0a7d7e8b425defb17fe6f56833361f1a07e9290725bf9e82a001d3804ba59759f53af251f158f18364a228fa5c5db0f31edd8fcb5d4fde71c608b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e200000020c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c200065bfeda446480 -->
<!-- sync-vector: membership_id_2=1e1545a55b67c5e70ab2a771b9a6d090f53ba38dc4f2b001bae9443697e73a3e -->
<!-- sync-vector: epoch_header_genesis=001c646f68666c6f772f73796e632d65706f63682d7265636f72642f763100010001002011111111111111111111111111111111000000000000000101453a0ac4429a0e0a7d7e8b425defb17fe6f56833361f1a07e9290725bf9e82a000c7c2f442f9197f13cd691a7ced1edf498d263a16fd0d0604091294e616fb9eb04576446220850b7883789181f26831271e57bc082d0a24074466a53a21405644d3804ba59759f53af251f158f18364a228fa5c5db0f31edd8fcb5d4fde71c608 -->
<!-- sync-vector: epoch_header=001c646f68666c6f772f73796e632d65706f63682d7265636f72642f7631000100010020111111111111111111111111111111110000000000000001031e1545a55b67c5e70ab2a771b9a6d090f53ba38dc4f2b001bae9443697e73a3e019999999999999999999999999999999999999999999999999999999999999999c7c2f442f9197f13cd691a7ced1edf498d263a16fd0d0604091294e616fb9eb04576446220850b7883789181f26831271e57bc082d0a24074466a53a21405644d3804ba59759f53af251f158f18364a228fa5c5db0f31edd8fcb5d4fde71c608 -->
<!-- sync-vector: epoch_header_hash=7ad4d10215dae6361f512d0f37da58bd87344f957c75ba0af0e2522aedaee206 -->
<!-- sync-vector: hpke_info_recipient_b=0019646f68666c6f772f73796e632d68706b652d696e666f2f763100010001111111111111111111111111111111110000000000000001b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1388483da46033bcf0263edfdbb306bb56114a32c56ebb500cc52813227fdff17d3804ba59759f53af251f158f18364a228fa5c5db0f31edd8fcb5d4fde71c6081e1545a55b67c5e70ab2a771b9a6d090f53ba38dc4f2b001bae9443697e73a3e7ad4d10215dae6361f512d0f37da58bd87344f957c75ba0af0e2522aedaee206 -->
<!-- sync-vector: hpke_aad_recipient_b=0018646f68666c6f772f73796e632d68706b652d6161642f76317ad4d10215dae6361f512d0f37da58bd87344f957c75ba0af0e2522aedaee206388483da46033bcf0263edfdbb306bb56114a32c56ebb500cc52813227fdff17 -->
<!-- sync-vector: sealed_keys_plaintext=001b646f68666c6f772f73796e632d7365616c65642d6b6579732f7631000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f -->
<!-- sync-vector: export_header=0018646f68666c6f772f6578706f72742d6865616465722f763100010100010000000000030000000177777777777777777777777777777777777777777777777777777777777777770000000200100000 -->
<!-- sync-vector: export_header_hash=d4f9f4348e70fd109ac7c4fd76ff4ad83bf4744c0f42544904ecaf017544d67b -->
<!-- sync-vector: export_kek=2fe8f3c867e80cbdc7461e1b03743c20dab7db956f8bd4eef8f822953ee3b84b -->
<!-- sync-vector: export_manifest_key=bf5c481f4725ae2c0610cd1b9d5eb9e92e4b7f438f4661e9c3bb274bf96c8674 -->
<!-- sync-vector: export_object_key_1=481ef4530c89ba2764bc0d8e71e817c91921b928f126adcf4938cc15d9f54a0a -->
<!-- sync-vector: export_object_aad_1=001c646f68666c6f772f6578706f72742d6f626a6563742d6161642f7631d4f9f4348e70fd109ac7c4fd76ff4ad83bf4744c0f42544904ecaf017544d67b00000013646174612f6163636f756e74732e6a736f6e6c000000010000000001000000000000001d -->
<!-- sync-vector: export_object_ciphertext_1=e16256a8851d0f66d0d8360b4064c104cb83cb0242e4850f900b98a927230e2beec4c55f1c4be66873e4a82b69 -->
<!-- sync-vector: export_manifest_json=7b226170705f76657273696f6e223a22646f68666c6f772d302e332e30222c22617274696661637473223a5b5d2c22666f726d6174223a22646f68666c6f772d706f727461626c652d6578706f7274222c22666f726d61745f76657273696f6e223a2231222c22696e76656e746f72795f76657273696f6e223a2231222c226f626a6563745f636f756e74223a2232222c226f626a65637473223a5b7b226368756e6b223a2230222c22636970686572746578745f6c656e677468223a223435222c22636970686572746578745f736861323536223a2261366133396434316139656666333262653639626365376563373865376564666332376433383761396130376262366663653336666131356238646133316136222c22696e646578223a2231222c2270617468223a22646174612f6163636f756e74732e6a736f6e6c227d5d2c22736368656d615f76657273696f6e223a223535222c227461626c6573223a5b7b22636c617373223a2231222c22636f6c756d6e73223a5b7b226b696e64223a2274657874222c226e616d65223a226964227d2c7b226b696e64223a2274657874222c226e616d65223a226e616d65227d5d2c226e616d65223a226163636f756e7473222c22726f775f636f756e74223a2231222c22736861323536223a2266383134323961336333383632666137653463646361656439323462666339303439303931633466666566376537626230636364383439363065353233356562227d5d7d -->
<!-- sync-vector: export_manifest_ciphertext=ff7c9d0f8f9d38240cc360284be24fb83451202bbb6d0980af71e19cea06f1a518130d91aee2c3aa3546cf7a3f5e73f99ac01d83d59749450e1c8987e4619b790695149664649d88470b509912a26c6856d733c0a1a4376f2c0e0c19cde5274ddd21fa985a419210256dd739b4ae6baf14ad0d4438876baefa46439eb38b9f1e7d62bc3c7b3f813076b69151cd5520359c929660e13385896ea03532ed126d5cf9f5eb2da291f52bf8575653033fe8237a9605e1224969cab2808d280b05f90e881e909843a5fb4e03a3b8d3ff496af8c0937eec8563b2fed4f0bf3bb789b6221f743a111b0fa9fd7dc69cde6a2dd0ce63c0a69fa3dcad09f37e980d4e0e340aed9bcd9c1399b3d72e9b475661f7e3a836c7f768e32fece07186c55932876b7823c30d096369262cfa73347d0f42d6af0439553ce5483b4adac8ef0f6e6f6a2f68e8b56a89d3c49cf0ba26d267f6977ff2c567f84aa90f272d3ba412f7812ffa444b1a899a7d8f2fb63f0a2d73520a8cc45f4be1f8efc1c22eaf8e4e5e592f0fe1b5aebba7898c39cf729725b8ae63eff7f217908339c27f96d79876868d52121a04ba3d993b3cec88c695d628d709a684a7a038717907f95b9957193965b718ab72c30878b925118eecde79f33f13c94eb0949d63903e55db9e4099eb39fa1247ecf8e169f4a577c71208a619bc2b96895b0d0fbd2b1eb9fd4f393bde7e597e4fe4edba70eb99be4ce97ed90501c7e269782d65c9def1727dc69c592925437acad2d54a12f818a6f133b33911c3262fc3c7de671ba611 -->

# Part D — Private import history (local recording implemented)

Migration 82 creates the D.3 tables. The database worker binds the local epoch
and records original local commands, direct inputs, their ownership and outcomes,
and the first qualification. An explicit producer finish checks the revision and
binds the input inventory; a workflow status change alone does not finish it.
The D.5 outbox sender holds are in place. Preview retirement and the D.2
lifecycle mode are not.

This part is the contract for keeping an import on the device that made it until
it qualifies to be shared (C.9 "Publication and immutability", owner Decisions 64
and 74), and for discarding one that never did. It adds no wire layout, command,
payload, write-set rule or `engine_version` change.

## D.1 Terms

- A batch is **finished** when its importer's successful final step has made the
  complete inventory of its records and parser runs durable. A manual producer
  says so explicitly. A failed or interrupted run does not finish by inference,
  and a resumed run rechecks its exact inputs. A closed input takes no additions
  or changes to carried columns (C.9): later input starts a new batch.
  Workflow-only status and counts are not carried columns.
- A batch is **qualified** by an actual, durable local new transaction, or by a
  confirmed match: an automatic equal-identity `merged` decision, even when the
  content-keyed decision already exists, or a successful record-bound claim,
  which counts at the winning `import_anyway` transition and makes no
  transaction for the purpose. A claim request, a stale or losing answer, a
  conflict, a discrepancy, a voided no-op, a duplicate screening or flag, a
  failure, a skip, a review, marking a staged row, and status or counts alone
  never qualify.
- Qualification may come before the batch finishes. The batch is shared only when
  it is both finished and qualified, and then as a whole: one qualifying record
  releases the entire input, not only the reviewed rows.
- A **private preview** is a batch that is not both.

## D.2 Lifecycle mode contract

The device's Sync setting for a vault is **enabled** or **off**, and it is
authoritative.

- **Armed is recording state, not consent.** Off with a retained base is off.
  Enabled while offline, or before arming, is enabled.
- The mode is not a caller's boolean and is not inferred from the outbox,
  connectivity or the base. A writer that depends on it reads it serialized with
  the write and checks it again at commit. An unknown mode is a typed state
  error, never permission to publish.
- **Bounds.** In both modes the writer measures canonical JSON before the insert,
  against C.9's bounds (`2^20` bytes each, inclusive: exactly `2^20` passes with no
  flag, one byte more is an excess):
  - when a batch is **created**, its initial header: the carried columns together
    with any parser runs written with it, even when there is no run and no record
    yet. An excess is refused or flagged by that write, atomically with the batch,
    and never deferred until a child arrives;
  - before each record is inserted, that record;
  - before each parser run is inserted, the prospective header: the carried columns
    and **all** the runs including the new one, counting the separators (one byte
    for each run).

  What an excess does depends on the mode:
  - **Enabled:** an excess refuses that write with `SourceRecordTooLarge` or
    `SourceBatchHeaderTooLarge`. It leaves no member, log row, memo, outbox row
    or finish. Earlier committed steps stay incomplete and are not released by
    the failure.
  - **Off:** only those two outcomes become flags on the batch
    (`oversize_record`, `oversize_header`) instead of errors. The input is
    accepted in full, through finish and review, with no splitting, truncation,
    dropped runs or relaxed validation, and its content bindings are computed
    over the full canonical fields. A failed flag write rolls back its input.
  - A flag is never cleared: not by a retry, finishing, qualification, turning
    Sync off or on, reopening, a local backup, or a rebuild of the vault.
    Qualification does not override it. These are local admission rules: apply of
    a shared command does not refuse differently from one replica to another.
- **Enable and re-enable.** After the device's witness is admitted, and before an
  enable or re-enable reports success, mints, exports, resumes a saved attempt or
  makes any external request, the client checks every batch that is not retired,
  including an unfinished preview, under writer exclusion. It checks the flags
  against the complete effective rows and runs and also finds an excess that
  carries no flag. A refusal names each oversize batch and which bound or bounds
  it passed, in stable id order, with no names, paths or content, leaves Sync off
  and preserves the saved work: nothing is reserved, staged, probed or sent. An
  excess is named even when a missing proof or inconsistent facts hold admission
  as well, and those never pass. Turning Sync from off to on runs the same check
  when the device is already armed. A pass allows the change to enabled bounds
  under the same exclusion, is void if the mode or inventory changes before it
  is used, and is run again after a restart or resume. No lock is held across a
  network wait. A racing oversize write either commits while off and blocks the
  enable, or sees enabled bounds and is refused. Every direct publisher is held
  to the same check.
- The check discards nothing. Only a successful retirement (D.4) removes a batch
  from it, and a qualified batch is never discarded to allow an enable.

**The stored setting** (owner Decision 77, as are the rules below; not
implemented). One device-local class-3 value per vault in the encrypted database,
`sync_mode`, exactly `off` or `enabled`, added by an additive migration that takes
the next free number. Nothing else stands in for it: not a preference, a retained
base, a genesis, the outbox, an account or a connection. A base means keep
recording and a genesis says how far setup got; neither is permission. A missing,
duplicate, unreadable or other value is a typed unavailable state, never repaired
or defaulted: it refuses the affected local write, setup, resume, reconnect and
every exchange. It does not by itself block unlock or unrelated local work.

- **Initial value.** The migration seeds `off` once for every vault that has no
  setting: a newly created vault, and an existing one, including one with a base
  or a genesis. The seed is written once; a row found missing later is
  unavailable, not `off`.
- **Upgrade.** The upgrade sends nothing, preserves setup and saved work, and
  recording continues where the device is armed. Exchange needs an explicit
  checked reconnect of an established replica, or an explicit checked
  continuation of unfinished setup.
- **Turning on.** Only an explicit authorized request (first setup, continuing
  setup, or reconnect) moves `off` to `enabled`. The transaction that passes the
  check above commits `enabled` before any setup side effect. That commit does not
  say that setup succeeded or that a request may leave the device. A repeated
  request never mints again and never skips a required check.
- **Interrupted enable.** After a passing check, an unfinished setup stays
  `enabled` with enabled bounds, through a crash (even before the genesis is
  persisted), an offline retry or a lost answer. Continuing it takes an explicit
  request; reopening starts no setup in the background. Before enabling, the
  person is told that large imports can then be refused even if setup does not
  finish, and that this increment offers them no switch back to `off`. A refusal
  or failure below still settles `off`.
- **Refusal and failure.** A conclusive bounds or proof refusal of an enable,
  re-enable or resumed setup, with a readable setting, commits `off` under the
  same writer exclusion, preserves setup and saved work and sends nothing. A
  definitive founder setup failure (`VaultKnown`, `GenesisResumeLost`) commits
  `off` together with that outcome. Neither is the person turning Sync off. An
  unknown state, a read failure, a lost reply, an ordinary network failure or a
  stale attempt never changes the setting, and a commit whose result is not known
  is never reported as `off`. A publisher's later check stops publication only.
- **Restore or device change.** A backup carries the setting, to keep bounds and
  saved state, not as authority to exchange. After a known restore or device
  change, even for the same vault, exchange waits for an explicit checked
  readmission, and that hold survives reopening. An open that cannot reliably
  tell fails closed: no exchange without fresh confirmation. This does not claim
  to detect a rollback that leaves no trace.
- **Carry.** The live value is kept through reopening, key rotation, gap replay,
  rebase and rebuild, and is never taken from a base image or a remote snapshot
  (B.2). A joining device does not inherit the sender's value.

`enabled` is required for exchange and never sufficient: every other setup,
witness, access and publication rule still applies.

**Not specified here.** The interface of the setting, the person turning Sync
off, abandoning a setup, and how joining a device sets the value.

**Not decided.** No remedy is specified for a **qualified** batch that carries a
flag: it cannot be retired, so enabling stays refused.

## D.3 Schema and recording contract (migration 82)

Migration **82**, `private_import_history`, is provisional: it takes the next free
number if another migration lands first. It is additive, one migration
transaction with foreign-key checks on, with no class-1 backfill, no edit of
earlier SQL or hashes and no read-model rewrite. Its relations are device-local
class 3. There is one vault per database: every key and join is scoped to it and
validated against `vault_metadata`. Ids are checked 16-byte BLOB UUIDs, keys are
non-null, enums are constrained, ordinals are positive integers, digests have
exact lengths and optional tuples are all set or all NULL. The relation names are
fixed.

| Relation and key within the vault | Content and invariants |
| --- | --- |
| `private_imports` / `batch_id` | The local origin operation or seed; the original Create id (unique); the input phase `open`, `finished` or `failed`; a revision; the closed canonical-input digest and record and run counts, present only when finished; the first qualifying member with its actual outcome, effective record, and target transaction or question and generation; the first publication-intent id if frozen; `oversize_record` and `oversize_header` (NOT NULL, checked 0 or 1, initially 0), each observed excess OR-ed in with the accepted effective input and revision in one transaction. Facts only move forward; `failed` is terminal and is not finished. A local batch id is never reused. Flags stay on retired history; only an exactly validated retirement leaves the enable check. |
| `private_import_members` / `batch_id`, `kind`, `member_id` | The exact typed inventory: commands, effective records, parser runs, staged rows by table and associated operations, each with its original order, parent or owner, originating command or direct writer, requested-to-effective aliases, content binding, actual per-command result (nonqualifiers included), ties to a question and generation, correlation and cause. Reverse lookups are indexed. One source child has one owner; command dependencies are explicit many-to-many edges, never duplicated ownership by guess. Ids and bindings are kept, not a second copy of the raw file. |
| `private_import_discards` / `local_origin`, `batch_id` | An immutable retirement: a unique action id; the cause, `explicit` or a separately validated `received_replacement`; the captured revision; the digest of the exact ordered retired member set and its counts; local time; the removed count. The member rows stay, locked, as its inventory, with original command ids and idempotency bindings. No foreign key to deletable staging or source rows or to a volatile `op_seq`. No UPDATE or DELETE path, including when Sync is turned off. A later accepted object is never merged with a retired local one. |
| `sync_publication_units` / `unit_id` and `sync_publication_members` / `unit_id`, `ordinal` | Durable local intent recorded before the first external effect: the kind (log, genesis, snapshot, cutover, artifact repair), vault and device, epoch, verified base and head, engine and schema, capture binding, state; the ordered command identities, tags, exact container references and bindings, and the frozen set of batches, parts and attachments, with the saved snapshot's identity where it applies. It links the existing sealed outbox, mapping, receipt and saved-file storage and duplicates no secret. At most one log unit is outstanding per vault. Prepared and unsent, `Approved`, `Bound` and settled are distinct states. Approval and membership are bound atomically; evidence is recorded per member, and the history of exposure is kept after the active unit is retired. No ownership is ambiguous or dangling. |
| `private_import_epoch` / singleton | The migration's local log boundary and the vault lineage, set on the first bound vault use before any new import write, also on new and installed vaults. A rebuild keeps the original lineage; it is not compared with a later, renumbered sequence. |

**Closed values.** A member written without a command names its writer:
`record_parser_run`, `record_connector_run`, `stage_parsed_batch` or
`stage_sync_batch`. A command member, and no other kind, carries a result:
`applied` (it decides no match), `new_transaction`, `merged`, `claim`, `conflict`
(the identity exists with other fields), `voided` (the identity's transaction is
voided), `already_present` (the transaction exists and no identity decided it) or
`stale` (a claim that did not win). Only `new_transaction`, `merged` and `claim`
qualify. A publication member belongs by foreign key to a unit of its vault,
whose key epoch is at least 1; its tag is 32 bytes. An artifact member carries the
16-byte `logical_id` and, once sealed, the 32-byte `artifact_address`. The unit's
key epoch and this address form the primary key (`key_epoch`, `sync_artifact_id`)
of its `sync_artifacts` receipt row.

**Recording.** Every writer of import data records each member in the transaction
of its effect, also while Sync is off or unarmed: file, routed, connector and job
imports, resumed held rows, manual, forced and automatic paths, direct record and
parser-run writes, the balance and merchant work caused by them, and generic
command dispatch. The effective record id is taken after the
`(batch, source_hash)` dedupe. Qualification is taken from the branch the original
issuer actually took, before the log row, memo and outbox row commit; a later
staged-row mark, a replayed result, replay, retry, a receiver, a migration or a
queue disposition never creates it. A writer that released its lock between
planning and writing checks ownership and revision again. A claim won locally and
later lost on replay keeps its history but authorizes nothing to be sent. The
exact upload that causes a restore question to be raised is recorded even when
the question was already pending, as are the inputs an answer actually used; a
raise, dismissal, confirmation, claim, repoint and authorized row are tied to
their real dependencies. A question that exists only because of a private preview,
and its dependent nonqualifying answer, stay local. A genuinely independent
answer to an accepted question is not hidden because file names match. An
operation that needs several batches needs all of them, without splitting a
shared group or rewriting metadata, and a shared effect that still cannot be sent
is a visible hold, not a success. No money effect of a restore confirmation is
silently retired.

**Freshness of evidence.** A fresh vault is empty. Upgrading from schema 81
creates empty relations, which are **not** evidence that nothing happened before.
Eligibility needs original same-transaction evidence or independently verified
historical provenance, checked against source rows, log, genesis gap, queue,
mappings across epochs, saved attempts and provenance; what a peer accepted comes
from verified roots and replay. Unknown earlier history, damaged evidence, a
partial mapping or an untraceable earlier discard is a typed recovery hold on the
affected export, rebuild or destructive action, never a guessed backfill and never
a refusal of ordinary local unlock. A missing fact after the recorded boundary is
never permission. An older base image is migrated and revalidated on a scratch
copy, never rewritten in place.

**Compatibility.** The relations are excluded from Sync plaintext, deltas, write
sets, the portable export and receiver verdicts. They stay in the encrypted local
backup and survive a local rekey and swap. Newer or incompatible images and
older-engine attempts are refused by the existing gates. The down migration runs
only on empty test fixtures and refuses a non-empty table, retirement and attempt
data included. Once data exists, a fault stops the affected operations and is
fixed forward: no field downgrade, no dropped proof, no return to an older sender.

Before migration 82 ships it must be in `table_classes.toml`,
`table_columns.toml`, overlay coverage, the B.2 inventory, the schema version
pin, version fixtures and migration tests.

## D.4 Retirement contract

Explicit discard retires a private preview. It is an internal operation with a
batch id, the expected revision and an action id, and answers removed, already
retired (each with a count) or a typed refusal. It is distinct from the
replacement of a cache by a peer's published batch and its `import_discarded`
notice. Marking a batch discarded, skipping or cleanup is not a substitute, and a
discard is never inferred from missing data.

Under healthy writer exclusion it first matches an exact repeat (the same action
returns the original receipt; a mismatched reuse is refused), then requires all of
the following, and checks them again at commit:

- the expected revision, no active importer, and exact owners and membership;
- every command unarmed, or proven `Pending` and never attempted;
- no qualification (including a success before finish), freeze, approval,
  binding, past publication, mapping, receipt, snapshot exposure, queued key,
  committed, dedupe or provenance reference, external dependent, mixed group or
  accepted effect.

Committed rows and shared links, ledger or not, refuse the discard rather than
being deleted. A missing parent without proof is not success. Stale in-flight
writers and later reuse, including a delayed finish or retry, are refused.

**One transaction** writes the retirement, retires only the matching unsent
`Pending` outbox rows by exact identity and count (none when unarmed), removes the
owned staged transactions, balances and accounts, then runs, records and the
batch, and updates the local projections. A count mismatch or a fault rolls it all
back. The operation log, provenance history, audit rows and idempotency keys are
kept. There is no synthetic command, remote tombstone, acknowledgment, void,
queued disposition or network call.

A restore question raised by a private preview alone can change class-1
`import_dispositions`. Its exact rows before and after, and the sole ownership of
that generation, are captured locally at the original apply. The earlier local
view is restored only for a fully proven private-only chain (an earlier absence
removes the private insertion; an older shared question is never erased), with no
surviving consumer and no concurrent accepted change, proven equal to replay
without that chain. This is a private rebuild, not an unlogged change to shared
truth: an isolated replacement with the retirement and history is prepared,
proven and installed through the existing swap journal. Without a trusted
rebuild, or with mixed financial or shared effects, the discard is refused with
nothing cleaned up. For unarmed origins the pre-effect image this needs is kept in
the member evidence; a private predecessor is never inferred from the current
generation alone.

**Retired history stays retired.** Gap replay, rebase, overlay and re-bootstrap
use one partition: accepted history, active local work, retired history and queue.
The full capture is validated **before** anything is excluded, and whole facts
(member rows, before-images and local intent) are frozen inputs, not copied from
an old base over newer live values. A retired command is never dispatched,
re-enqueued, counted as active or used to restore a run, staging row, source or
prompt. Its history is carried without effect: history already in the starting
vault is verified identical by command and key; otherwise history-only copies are
appended in their original relative order with new local `op_seq` values and
consistently remapped memo, audit and provenance links, with no outbox row and no
dispatch. The original ordering evidence is kept separately; nothing is
duplicated, orphaned or given a reused sequence number, and no projection rebuild
replays the effects. A change is refused even when command ids are identical. An
explicit discard never suppresses a verified remote row whose id collides, and
repeated catch-up keeps both distinctions.

## D.5 Until publication respects these facts

Recording and retirement alone do not make Sync safe. Until the publication rules
of C.9 are enforced by every publisher and rebuild path, the dormant Sync
boundaries fail closed for affected work: today's sender must not treat a private
fact as ordinary work. Unarmed local use stays available. The outbox sender
holds the whole outbox before publication, retry, rebase probe or confirmation if any
command can carry import work, including restore, connector balance and merchant
effects. It cannot yet distinguish independent uses of those commands safely.
Neither a finished input nor missing local history grants permission to send.

# Part E — Local admission of Sync evidence (specified, not implemented)

Owner Decision 78. This is a local rule of the receiving device. It refers to the
checks of C.6 and changes nothing in Part C. A service need not show the same
bytes twice, so a verdict reached before its evidence is on disk can be lost in
a restart.

- Before any check that can reach a verdict which a later fetch might not
  reproduce (equivocation or a chain fork in C.6, and likewise a log or
  accepted-index verdict whose inputs cannot be rebuilt), the device durably
  saves the received evidence, with what it is compared against, privately and
  encrypted on that device. Only bounded transport framing comes first.
- Without a confirmed save the check does not run.
- The saved evidence is kept at least until the verdict is durably recorded.
  Records that C.6 says are retained stay retained.
- After a restart, unresolved evidence comes first. It is judged again from the
  saved copy, before anything that depends on it, and a later response never
  replaces it. If it is missing or cannot be judged again, the device holds that
  work: it reports neither a healthy state nor a fork it cannot show.
- This adds no network sharing, enables nothing and does not block local unlock.

**Not specified here.** How an older restored copy of the vault is prevented from
silently dropping saved evidence or a recorded verdict. This rule alone does not
claim to prevent it.
