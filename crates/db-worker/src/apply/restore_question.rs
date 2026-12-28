//! The restore question of a re-uploaded file whose committed rows are all voided, and its answers
//! (`personal-cfo-0g528.3`, S3c part 1; ADR 0074 Addendum J items 5 and 9; `dohflow-engine-6`).
//!
//! One question row per file lives in `import_dispositions` (`kind = 'restore_question'`), keyed by a
//! content id of the file's decoded fingerprint, so every device names the same row. Five commands move
//! it, every verdict a function of the payload and class-1 and class-1b state only:
//!
//! | Command | Effect |
//! | --- | --- |
//! | [`apply_raise`] | opens the question: generation 1 when there is none, nothing while it is pending, `stored + 1` when it is resolved. It acts only when the file has identities and none is active, and not while the interim rows of [`interim_copies`] stand |
//! | [`apply_confirm`] | pending at the carried generation only: commits a fresh copy of every voided row, repoints the identity at it, resolves the question `restored` |
//! | [`apply_dismiss`] | pending at the carried generation only: resolves `dismissed` |
//! | [`apply_claim`] | pending at the carried generation only: resolves `import_anyway` and records the claimant's batch; the claimed batch's rows then commit over the identities (the row gate in `import_identity`) |
//! | [`apply_repoint`] | the interim: an identity that points at a voided row while an active copy exists in a batch of the same fingerprint is pointed at the copy |
//!
//! **A stale answer settles as a no-op** (N4): `ConfirmRestore`, `DismissRestore` and
//! `ClaimImportAnyway` carry the generation they answer, and a question that is not pending at exactly
//! that generation (or is not there) is left as it is, so two devices that answer settle as whichever
//! applies first. **The raise carries the fingerprint only** (C1): apply computes the generation, so a
//! re-upload made from a stale view is never a silent no-op.
//!
//! A restore commits copies and leaves the voided originals voided (the ledger stays append-only). A
//! copy carries the original's transaction and postings, details (memo, counterparty, note, date),
//! categorization **with its real source and confidence**, review state, tags and split lines, and is
//! linked to the original's source record. Attachment links and obligation confirmations do not come
//! back: attachments are another class, and a confirmation is a person's action a copy would
//! double-count.
//!
//! The commands write the question row, identity rows, the copies and `dedupe_decisions` (class 1) and
//! append an `audit_events` line keyed by the command (class 3, kept by the overlay).

use core_ids::{DerivedIds, FileFingerprint};
use core_ledger::SourceRecordId;
use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;

use super::import_identity::{point_identity_at, Snapshot};
use crate::{ingestion, CommandMeta, DbError, RejectCode};

/// The content-id tag of a restore question: derived from the decoded fingerprint, never carried.
pub(crate) const QUESTION_TAG: &str = "import.restore-question";
/// The content-id tag of a restore's copy of a voided transaction (not `txn.import`).
const COPY_TAG: &str = "import.restore-copy";
/// The content-id tag of a copy's split line, over the copy id and the original line id.
const SPLIT_TAG: &str = "import.restore-split";

/// The audit events, one per command that changed something.
const EVENT_RAISED: &str = "import.restore_question_raised";
const EVENT_RESTORED: &str = "import.restore_confirmed";
const EVENT_DISMISSED: &str = "import.restore_dismissed";
/// The claim's event type is constant: the winning batch is named by `claimed_source_batch_id`, by the
/// disposition's `detail`, and by the audit row's `command_id`, which joins to the logged claim.
const EVENT_CLAIMED: &str = "import.restore_claimed";
const EVENT_REPOINTED: &str = "import.identities_repointed";

fn invalid(message: &str) -> DbError {
    DbError::reject(RejectCode::PayloadInvalid, message.to_owned())
}

fn fingerprint_of(text: &str) -> Result<FileFingerprint, DbError> {
    FileFingerprint::parse(text)
        .map_err(|_| invalid("a restore question names a malformed file fingerprint"))
}

fn fingerprint_text(fingerprint: &FileFingerprint) -> String {
    use std::fmt::Write as _;
    let mut text = String::from("sha256:");
    for byte in fingerprint.as_bytes() {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// The question id of a file: a content id of its decoded fingerprint.
pub(crate) fn question_id(
    ids: &DerivedIds,
    fingerprint: &FileFingerprint,
) -> Result<Uuid, DbError> {
    ids.content(QUESTION_TAG, &[fingerprint.as_bytes().as_slice()])
        .map_err(|_| invalid("the restore question's id cannot be derived"))
}

/// The `disposition_id` of a question: a content id of its subject (the question id) and its kind,
/// the one derivation every disposition uses.
pub(crate) fn disposition_id(ids: &DerivedIds, question_id: Uuid) -> Result<Uuid, DbError> {
    ids.content(
        "import.disposition",
        &[question_id.as_bytes().as_slice(), b"restore_question"],
    )
    .map_err(|_| invalid("the disposition's id cannot be derived"))
}

/// What a file's identities say: one per ordinal, with the state of the transaction each names.
struct FileIdentity {
    identity_id: Uuid,
    ordinal: i64,
    transaction_id: Uuid,
    voided: bool,
}

fn file_identities(
    tx: &Connection,
    fingerprint: &FileFingerprint,
) -> rusqlite::Result<Vec<FileIdentity>> {
    let mut stmt = tx.prepare(
        "SELECT i.identity_id, i.row_ordinal, i.transaction_id, lt.voided_at IS NOT NULL
           FROM import_identities i
           LEFT JOIN ledger_transactions lt ON lt.id = i.transaction_id
          WHERE i.kind = 'file' AND i.file_fingerprint = ?1
          ORDER BY i.row_ordinal",
    )?;
    let rows = stmt
        .query_map([fingerprint.as_bytes().as_slice()], |r| {
            Ok(FileIdentity {
                identity_id: r.get(0)?,
                ordinal: r.get(1)?,
                transaction_id: r.get(2)?,
                voided: r.get::<_, Option<bool>>(3)?.unwrap_or(false),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The interim rows (C4): a voided-pointing identity of the file whose ordinal has an **active**
/// transaction at `content('txn.import', (B, ordinal))` for a batch `B` of the same fingerprint,
/// created from a record of `B`. When several batches have one, the lowest ledger id wins (the tie
/// rule of item 7). Every condition is read from class-1 and class-1b rows, so it is the same on
/// every replica. Returns `(identity, ordinal, copy)` in ordinal order.
fn interim_copies(
    tx: &Connection,
    ids: &DerivedIds,
    fingerprint: &FileFingerprint,
    identities: &[FileIdentity],
) -> Result<Vec<(Uuid, i64, Uuid)>, DbError> {
    let text = fingerprint_text(fingerprint);
    let batches: Vec<Uuid> = {
        let mut stmt =
            tx.prepare("SELECT id FROM source_batches WHERE file_fingerprint = ?1 ORDER BY id")?;
        let rows = stmt
            .query_map([&text], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let mut out = Vec::new();
    for identity in identities.iter().filter(|i| i.voided) {
        let mut best: Option<Uuid> = None;
        for batch in &batches {
            let copy = ids
                .content(
                    "txn.import",
                    &[
                        batch.as_bytes().as_slice(),
                        identity.ordinal.to_be_bytes().as_slice(),
                    ],
                )
                .map_err(|_| invalid("a row's ledger id cannot be derived"))?;
            let active_from_this_batch: bool = tx.query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM ledger_transactions lt
                       JOIN source_provenance_links pl
                         ON pl.entity_type = 'ledger_transaction' AND pl.entity_id = lt.id
                        AND pl.relationship = 'created_from'
                       JOIN source_records sr ON sr.id = pl.source_record_id
                      WHERE lt.id = ?1 AND lt.voided_at IS NULL AND sr.source_batch_id = ?2)",
                params![copy, batch],
                |r| r.get(0),
            )?;
            if active_from_this_batch && best.is_none_or(|b| copy.as_bytes() < b.as_bytes()) {
                best = Some(copy);
            }
        }
        if let Some(copy) = best {
            out.push((identity.identity_id, identity.ordinal, copy));
        }
    }
    Ok(out)
}

/// A question row's state.
struct Question {
    pending: bool,
    generation: i64,
    /// The batch a won `import_anyway` claim names; `None` unless the question is resolved that way.
    claimed_batch: Option<Uuid>,
}

fn read_question(tx: &Connection, disposition: Uuid) -> rusqlite::Result<Option<Question>> {
    tx.query_row(
        "SELECT status, generation, claimed_source_batch_id FROM import_dispositions
          WHERE disposition_id = ?1 AND kind = 'restore_question'",
        [disposition],
        |r| {
            Ok(Question {
                pending: r.get::<_, String>(0)? == "pending",
                generation: r.get(1)?,
                claimed_batch: r.get(2)?,
            })
        },
    )
    .optional()
}

/// Whether any transaction, active or voided, was created from a record of `batch`: the claimed
/// batch's rows have landed. Read from class 1 and 1b only.
fn rows_landed_from(tx: &Connection, batch: Uuid) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM source_provenance_links pl
               JOIN ledger_transactions lt ON lt.id = pl.entity_id
               JOIN source_records sr ON sr.id = pl.source_record_id
              WHERE pl.entity_type = 'ledger_transaction' AND pl.relationship = 'created_from'
                AND sr.source_batch_id = ?1)",
        [batch],
        |r| r.get(0),
    )
}

/// The gate of an answer (N4): the question is there, pending, at exactly the carried generation.
fn pending_at(tx: &Connection, disposition: Uuid, generation: u32) -> rusqlite::Result<bool> {
    Ok(read_question(tx, disposition)?
        .is_some_and(|q| q.pending && q.generation == i64::from(generation)))
}

fn require_generation(generation: u32) -> Result<(), DbError> {
    if generation == 0 {
        return Err(invalid("a restore question's generation is at least 1"));
    }
    Ok(())
}

fn audit(tx: &Connection, meta: &CommandMeta, event_type: &str) -> Result<(), DbError> {
    tx.execute(
        "INSERT OR IGNORE INTO audit_events (id, event_type, command_id, correlation_id, created_at)
         VALUES (?1, ?2, ?1, ?3, ?4)",
        params![
            meta.command_id,
            event_type,
            meta.correlation_id,
            crate::apply::issued_at_text(meta)
        ],
    )?;
    Ok(())
}

/// Resolve a pending question with `outcome`.
fn resolve_question(
    tx: &Connection,
    meta: &CommandMeta,
    disposition: Uuid,
    outcome: &str,
    claimed_batch: Option<Uuid>,
    detail: Option<&str>,
) -> Result<(), DbError> {
    tx.execute(
        "UPDATE import_dispositions
            SET status = 'resolved', outcome = ?2, claimed_source_batch_id = ?3, detail = ?4,
                decided_at = ?5
          WHERE disposition_id = ?1",
        params![
            disposition,
            outcome,
            claimed_batch,
            detail,
            crate::apply::issued_at_text(meta)
        ],
    )?;
    Ok(())
}

/// A no-op can mean either a live question or no question at all.
#[derive(Clone, Copy)]
pub(crate) enum RaiseEffect {
    Raised,
    Pending,
    Suppressed,
}

/// Applies `RaiseRestoreQuestion { file_fingerprint }`. Returns the file's question id.
pub(crate) fn apply_raise(
    tx: &Connection,
    meta: &CommandMeta,
    ids: &DerivedIds,
    file_fingerprint: &str,
) -> Result<(Uuid, RaiseEffect), DbError> {
    let fingerprint = fingerprint_of(file_fingerprint)?;
    let question = question_id(ids, &fingerprint)?;
    let identities = file_identities(tx, &fingerprint)?;
    // A question is only asked about a file that was imported and whose rows are all voided: a file
    // with an active row is "already imported" and asks nothing.
    if identities.is_empty() || identities.iter().any(|i| !i.voided) {
        return Ok((question, RaiseEffect::Suppressed));
    }
    // Nor over rows the person already re-imported: while an interim active copy exists the
    // identities are to be repointed (`apply_repoint`), not asked about (C4(c)).
    if !interim_copies(tx, ids, &fingerprint, &identities)?.is_empty() {
        return Ok((question, RaiseEffect::Suppressed));
    }
    let disposition = disposition_id(ids, question)?;
    let at = crate::apply::issued_at_text(meta);
    match read_question(tx, disposition)? {
        // No question yet: generation 1.
        None => {
            tx.execute(
                "INSERT INTO import_dispositions
                     (disposition_id, subject_id, kind, status, generation, created_at)
                 VALUES (?1, ?2, 'restore_question', 'pending', 1, ?3)",
                params![disposition, question, at],
            )?;
        }
        // A re-upload while the question is pending does not raise the generation.
        Some(q) if q.pending => return Ok((question, RaiseEffect::Pending)),
        // A claim that won closes the question everywhere (ADR 0074 Addendum J item 9(d)): until a
        // transaction made from the claimed batch has landed, a re-upload's raise reopens nothing, or
        // it would undo the claim before its rows arrive.
        Some(Question {
            claimed_batch: Some(batch),
            ..
        }) if !rows_landed_from(tx, batch)? => return Ok((question, RaiseEffect::Suppressed)),
        // A resolved question reopens at the next generation, clearing what the answer recorded.
        Some(_) => {
            tx.execute(
                "UPDATE import_dispositions
                    SET status = 'pending', generation = generation + 1, outcome = NULL,
                        claimed_source_batch_id = NULL, detail = NULL, decided_at = NULL
                  WHERE disposition_id = ?1",
                [disposition],
            )?;
        }
    }
    audit(tx, meta, EVENT_RAISED)?;
    Ok((question, RaiseEffect::Raised))
}

/// Applies `DismissRestore { question_id, generation }`: the voided rows stay voided.
pub(crate) fn apply_dismiss(
    tx: &Connection,
    meta: &CommandMeta,
    ids: &DerivedIds,
    question_id: Uuid,
    generation: u32,
) -> Result<Uuid, DbError> {
    require_generation(generation)?;
    let disposition = disposition_id(ids, question_id)?;
    if !pending_at(tx, disposition, generation)? {
        return Ok(question_id);
    }
    resolve_question(tx, meta, disposition, "dismissed", None, None)?;
    audit(tx, meta, EVENT_DISMISSED)?;
    Ok(question_id)
}

/// The validated upload and the transition made by this invocation, not the
/// current disposition (which can name the same batch on a stale repeat).
pub(crate) struct ClaimResult {
    pub(crate) batch: Uuid,
    pub(crate) won: bool,
}

/// Applies `ClaimImportAnyway { question_id, generation, source_record_id }`: the third answer. The
/// claimant's batch is derived from the record (never carried), must carry the question's fingerprint,
/// and is stored as `claimed_source_batch_id`, which the row gate compares with each row's own batch.
pub(crate) fn apply_claim(
    tx: &Connection,
    meta: &CommandMeta,
    ids: &DerivedIds,
    question_id: Uuid,
    generation: u32,
    source_record_id: &SourceRecordId,
) -> Result<ClaimResult, DbError> {
    require_generation(generation)?;
    let batch: Option<(Uuid, Option<String>)> = tx
        .query_row(
            "SELECT sb.id, sb.file_fingerprint
               FROM source_records sr JOIN source_batches sb ON sb.id = sr.source_batch_id
              WHERE sr.id = ?1",
            [source_record_id.as_uuid()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((batch_id, Some(batch_fingerprint))) = batch else {
        return Err(invalid(
            "the claim names a source record with no file batch",
        ));
    };
    let fingerprint = fingerprint_of(&batch_fingerprint)?;
    if self::question_id(ids, &fingerprint)? != question_id {
        return Err(invalid(
            "the claimed batch does not carry the question's file fingerprint",
        ));
    }
    let disposition = disposition_id(ids, question_id)?;
    if !pending_at(tx, disposition, generation)? {
        return Ok(ClaimResult {
            batch: batch_id,
            won: false,
        });
    }
    resolve_question(
        tx,
        meta,
        disposition,
        "import_anyway",
        Some(batch_id),
        Some(&format!("claimed by batch {batch_id}")),
    )?;
    audit(tx, meta, EVENT_CLAIMED)?;
    Ok(ClaimResult {
        batch: batch_id,
        won: true,
    })
}

/// Applies `ConfirmRestore { question_id, file_fingerprint, generation }`: a fresh copy of every voided
/// row of the file, in ordinal order, each identity pointed at its copy, then the question resolved
/// `restored`. The fingerprint is carried because a question's own row names no file (its id is a one-way
/// content id), and apply derives the question id from it and refuses a mismatch.
pub(crate) fn apply_confirm(
    tx: &Connection,
    meta: &CommandMeta,
    ids: &DerivedIds,
    question_id: Uuid,
    file_fingerprint: &str,
    generation: u32,
) -> Result<Vec<Uuid>, DbError> {
    require_generation(generation)?;
    let fingerprint = fingerprint_of(file_fingerprint)?;
    if self::question_id(ids, &fingerprint)? != question_id {
        return Err(invalid("the restore names another file's question"));
    }
    let disposition = disposition_id(ids, question_id)?;
    if !pending_at(tx, disposition, generation)? {
        return Ok(Vec::new());
    }
    let mut originals = Vec::new();
    for identity in file_identities(tx, &fingerprint)?
        .iter()
        .filter(|i| i.voided)
    {
        copy_voided(tx, meta, ids, &fingerprint, generation, identity)?;
        originals.push(identity.transaction_id);
    }
    resolve_question(tx, meta, disposition, "restored", None, None)?;
    audit(tx, meta, EVENT_RESTORED)?;
    Ok(originals)
}

/// Commit a copy of `identity`'s voided transaction and point the identity at it.
fn copy_voided(
    tx: &Connection,
    meta: &CommandMeta,
    ids: &DerivedIds,
    fingerprint: &FileFingerprint,
    generation: u32,
    identity: &FileIdentity,
) -> Result<(), DbError> {
    let original = identity.transaction_id;
    let copy = ids
        .content(
            COPY_TAG,
            &[
                fingerprint.as_bytes().as_slice(),
                identity.ordinal.to_be_bytes().as_slice(),
                i64::from(generation).to_be_bytes().as_slice(),
            ],
        )
        .map_err(|_| invalid("a restored row's id cannot be derived"))?;
    let now = crate::apply::issued_at_text(meta);

    let exists: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM ledger_transactions WHERE id = ?1)",
        [copy],
        |r| r.get(0),
    )?;
    // The original's source record: the copy is created from it (the link is what tells an imported
    // row from a manual one, and carries the row's default review state).
    let record: Option<(Uuid, Uuid)> = tx
        .query_row(
            "SELECT pl.source_record_id, sr.source_batch_id
               FROM source_provenance_links pl
               JOIN source_records sr ON sr.id = pl.source_record_id
              WHERE pl.entity_type = 'ledger_transaction' AND pl.entity_id = ?1
                AND pl.relationship = 'created_from'
              ORDER BY pl.id LIMIT 1",
            [original],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if !exists {
        // Postings first, then the transaction, the order a commit writes them.
        tx.execute(
            "INSERT INTO ledger_postings
                 (transaction_id, ledger_account_id, minor_units, currency, currency_exponent,
                  posting_date)
             SELECT ?2, ledger_account_id, minor_units, currency, currency_exponent, posting_date
               FROM ledger_postings WHERE transaction_id = ?1",
            params![original, copy],
        )?;
        tx.execute(
            "INSERT INTO ledger_transactions (id, operation_id, occurred_at, currency)
             SELECT ?2, ?3, occurred_at, currency FROM ledger_transactions WHERE id = ?1",
            params![original, copy, meta.command_id],
        )?;
        if let Some((record_id, _)) = record {
            ingestion::link_provenance(
                tx,
                ids.content(
                    "import.provenance-link",
                    &[copy.as_bytes().as_slice(), b"created_from"],
                )
                .map_err(|_| invalid("a restored row's provenance link cannot be derived"))?,
                &ingestion::NewProvenanceLink {
                    entity_type: "ledger_transaction",
                    entity_id: copy,
                    source_record_id: record_id,
                    relationship: "created_from",
                },
                &now,
            )?;
        }
        tx.execute(
            "INSERT INTO transaction_details
                 (transaction_id, memo, counterparty, created_at, note, transaction_date)
             SELECT ?2, memo, counterparty, ?3, note, transaction_date
               FROM transaction_details WHERE transaction_id = ?1",
            params![original, copy, now],
        )?;
        // The category with the source and confidence it really had (never `import_alias`).
        tx.execute(
            "INSERT INTO transaction_categorizations
                 (transaction_id, category_id, source, confidence_bps, assigned_at)
             SELECT ?2, category_id, source, confidence_bps, assigned_at
               FROM transaction_categorizations WHERE transaction_id = ?1",
            params![original, copy],
        )?;
        tx.execute(
            "INSERT INTO transaction_reviews (transaction_id, reviewed, reviewed_at)
             SELECT ?2, reviewed, reviewed_at FROM transaction_reviews WHERE transaction_id = ?1",
            params![original, copy],
        )?;
        tx.execute(
            "INSERT INTO transaction_tags (transaction_id, tag_id)
             SELECT ?2, tag_id FROM transaction_tags WHERE transaction_id = ?1",
            params![original, copy],
        )?;
        copy_splits(tx, ids, original, copy)?;
    }

    // The identity follows the copy, with the snapshot the copy's own rows give (the one derivation).
    let snapshot = Snapshot::of_transaction(tx, copy)?
        .ok_or_else(|| invalid("a restored row has no posting on an account"))?;
    point_identity_at(tx, identity.identity_id, copy, &snapshot)?;
    if let Some((_, batch_id)) = record {
        put_committed_decision(
            tx,
            ids,
            &now,
            copy,
            identity.identity_id,
            batch_id,
            "restored from a voided import",
        )?;
    }
    Ok(())
}

/// Copy the split lines of `original` onto `copy`, with ids that are content ids of the copy id and
/// the original line id, and their tags.
fn copy_splits(
    tx: &Connection,
    ids: &DerivedIds,
    original: Uuid,
    copy: Uuid,
) -> Result<(), DbError> {
    let lines: Vec<Uuid> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM split_lines WHERE transaction_id = ?1 ORDER BY sort_order, id",
        )?;
        let rows = stmt
            .query_map([original], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for line in lines {
        let new_line = ids
            .content(
                SPLIT_TAG,
                &[copy.as_bytes().as_slice(), line.as_bytes().as_slice()],
            )
            .map_err(|_| invalid("a restored split line's id cannot be derived"))?;
        tx.execute(
            "INSERT INTO split_lines
                 (id, transaction_id, amount_minor, currency, category_id, note, sort_order)
             SELECT ?3, ?2, amount_minor, currency, category_id, note, sort_order
               FROM split_lines WHERE id = ?1",
            params![line, copy, new_line],
        )?;
        tx.execute(
            "INSERT INTO split_line_tags (split_line_id, tag_id)
             SELECT ?2, tag_id FROM split_line_tags WHERE split_line_id = ?1",
            params![line, new_line],
        )?;
    }
    Ok(())
}

/// Put `identity_id` on `transaction_id`'s `committed` decision, writing the decision when the
/// transaction has none yet. The caller has taken the identity off its previous decision
/// ([`point_identity_at`]), so exactly one committed decision carries it.
fn put_committed_decision(
    tx: &Connection,
    ids: &DerivedIds,
    at: &str,
    transaction_id: Uuid,
    identity_id: Uuid,
    batch_id: Uuid,
    reason: &str,
) -> Result<(), DbError> {
    let id = ids
        .content(
            "import.dedupe-decision",
            &[transaction_id.as_bytes().as_slice(), b"committed"],
        )
        .map_err(|_| invalid("a committed decision's id cannot be derived"))?;
    let updated = tx.execute(
        "UPDATE dedupe_decisions SET identity_id = ?2 WHERE id = ?1 AND decision = 'committed'",
        params![id, identity_id],
    )?;
    if updated == 0 {
        ingestion::record_dedupe_decision(
            tx,
            id,
            &ingestion::NewDedupeDecision {
                source_batch_id: batch_id,
                layer: "transaction",
                transaction_id: Some(transaction_id),
                identity_id: Some(identity_id),
                matched_entity_type: None,
                matched_entity_id: None,
                decision: "committed",
                reason,
            },
            at,
        )?;
    }
    Ok(())
}

/// Applies `RepointImportIdentities { file_fingerprint }`: the interim. A vault that re-imported a
/// voided file silently (before the question existed) holds identities that point at the voided
/// originals while the file's rows are active under another batch. Each such identity is pointed at the
/// active copy (lowest ledger id across batches), with the copy's own snapshot, and the committed
/// decision moves with it. Idempotent: an identity on an active transaction is not touched.
pub(crate) fn apply_repoint(
    tx: &Connection,
    meta: &CommandMeta,
    ids: &DerivedIds,
    file_fingerprint: &str,
) -> Result<(Uuid, Vec<Uuid>), DbError> {
    let fingerprint = fingerprint_of(file_fingerprint)?;
    let question = question_id(ids, &fingerprint)?;
    let identities = file_identities(tx, &fingerprint)?;
    let copies = interim_copies(tx, ids, &fingerprint, &identities)?;
    let mut batches = Vec::new();
    let now = crate::apply::issued_at_text(meta);
    for (identity_id, _ordinal, copy) in &copies {
        let snapshot = Snapshot::of_transaction(tx, *copy)?
            .ok_or_else(|| invalid("an active copy has no posting on an account"))?;
        point_identity_at(tx, *identity_id, *copy, &snapshot)?;
        let batch: Uuid = tx.query_row(
            "SELECT sr.source_batch_id
               FROM source_provenance_links pl
               JOIN source_records sr ON sr.id = pl.source_record_id
              WHERE pl.entity_type = 'ledger_transaction' AND pl.entity_id = ?1
                AND pl.relationship = 'created_from'
              ORDER BY pl.id LIMIT 1",
            [copy],
            |r| r.get(0),
        )?;
        batches.push(batch);
        put_committed_decision(
            tx,
            ids,
            &now,
            *copy,
            *identity_id,
            batch,
            "pointed at the active re-import",
        )?;
    }
    if !copies.is_empty() {
        audit(tx, meta, EVENT_REPOINTED)?;
    }
    Ok((question, batches))
}

/// What a file's identities say about uploading it again (read-only, class 1 and 1b only). The file
/// layer decides from this which of "already imported", "ask", "settle the interim first" or "new"
/// applies, so the decision is the one apply itself uses for the raise and the repoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileStanding {
    /// The file has no identities: it was never imported here, or is under a fallback fingerprint.
    NoIdentities,
    /// At least one identity points at an active transaction: the file is already imported.
    Active,
    /// Every identity points at a voided transaction, and an active copy of at least one row exists
    /// in a batch of the same fingerprint (C4): the identities are to be repointed, not asked about.
    Interim,
    /// Every identity points at a voided transaction and nothing active stands in for them: the
    /// restore question is asked.
    AllVoided,
}

pub(crate) fn file_standing(
    conn: &Connection,
    ids: &DerivedIds,
    fingerprint: &FileFingerprint,
) -> Result<FileStanding, DbError> {
    let identities = file_identities(conn, fingerprint)?;
    if identities.is_empty() {
        return Ok(FileStanding::NoIdentities);
    }
    if identities.iter().any(|i| !i.voided) {
        return Ok(FileStanding::Active);
    }
    if interim_copies(conn, ids, fingerprint, &identities)?.is_empty() {
        Ok(FileStanding::AllVoided)
    } else {
        Ok(FileStanding::Interim)
    }
}

/// A file's question row as stored: what the file layer reads to authorize a claimed batch's rows and
/// to derive the question's machine state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuestionRow {
    pub(crate) question_id: Uuid,
    pub(crate) generation: u32,
    pub(crate) pending: bool,
    pub(crate) outcome: Option<String>,
    pub(crate) claimed_batch: Option<Uuid>,
    /// When the question was first raised (the row's `created_at`): a stable surfacing time.
    pub(crate) raised_at: String,
}

/// The question row of a file, if one was ever raised.
pub(crate) fn question_row(
    conn: &Connection,
    ids: &DerivedIds,
    fingerprint: &FileFingerprint,
) -> Result<Option<QuestionRow>, DbError> {
    let question_id = question_id(ids, fingerprint)?;
    let disposition = disposition_id(ids, question_id)?;
    Ok(conn
        .query_row(
            "SELECT status, generation, outcome, claimed_source_batch_id, created_at
               FROM import_dispositions
              WHERE disposition_id = ?1 AND kind = 'restore_question'",
            [disposition],
            |r| {
                Ok(QuestionRow {
                    question_id,
                    pending: r.get::<_, String>(0)? == "pending",
                    generation: u32::try_from(r.get::<_, i64>(1)?).unwrap_or(u32::MAX),
                    outcome: r.get(2)?,
                    claimed_batch: r.get(3)?,
                    raised_at: r.get(4)?,
                })
            },
        )
        .optional()?)
}

/// Whether any transaction was made from a record of `batch`: its rows have landed.
pub(crate) fn claimed_rows_landed(conn: &Connection, batch: Uuid) -> Result<bool, DbError> {
    Ok(rows_landed_from(conn, batch)?)
}

/// Every file the vault holds identities of, by its decoded fingerprint: the files a question can
/// name, read from class 1 only, so every device lists the same ones.
pub(crate) fn identity_fingerprints(conn: &Connection) -> rusqlite::Result<Vec<FileFingerprint>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT file_fingerprint FROM import_identities
          WHERE kind = 'file' AND file_fingerprint IS NOT NULL
          ORDER BY file_fingerprint",
    )?;
    let rows = stmt
        .query_map([], |r| r.get::<_, Vec<u8>>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .map(FileFingerprint::from_digest)
        .collect())
}

/// How many of a file's rows are voided: the identities of it that point at a voided transaction.
pub(crate) fn voided_identity_count(
    conn: &Connection,
    fingerprint: &FileFingerprint,
) -> rusqlite::Result<u32> {
    // Summed, not `.count()`: the apply clock ratchet reads a call named `count` as the clock-reading
    // `forecast_actualize::count`.
    let voided: usize = file_identities(conn, fingerprint)?
        .iter()
        .map(|identity| usize::from(identity.voided))
        .sum();
    Ok(u32::try_from(voided).unwrap_or(u32::MAX))
}

/// A file's fingerprint in the form a batch stores (`sha256:` and 64 lowercase hex digits).
pub(crate) fn fingerprint_label(fingerprint: &FileFingerprint) -> String {
    fingerprint_text(fingerprint)
}
