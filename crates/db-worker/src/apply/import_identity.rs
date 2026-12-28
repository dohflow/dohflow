//! The commit rule of `CommitImportedTransaction` for a row that claims a cross-device identity
//! (`personal-cfo-0g528.3`, ADR 0074 Addendum J items 3, 4 and 9; `dohflow-engine-5`, and `-6` for the
//! authorization).
//!
//! The claim is **checked, never trusted**: apply recomputes the id from the components and refuses a
//! mismatch, binds the components to the row being committed (the source record and its batch, which
//! are class-1b rows every replica holds), looks the identity up in `import_identities` (never by
//! ledger id: transactions committed before identity keep their old ids), and computes the comparison
//! snapshot itself. Every verdict here reads the payload and class-1 and class-1b state only.
//!
//! | Situation | Result |
//! | --- | --- |
//! | No identity row | the commit proceeds, and the identity is recorded with its snapshot |
//! | Identity present, snapshot fields equal | a no-op returning the identity's transaction, one `merged` decision and an audit line |
//! | Identity present, provider fields differ | nothing is committed; one `provider_revision` disposition is recorded or its detail updated |
//! | Identity present, file fields differ | nothing is committed; one `file_row_conflict` disposition is recorded |
//! | The identity's transaction is voided | a no-op; a refresh never resurrects it |
//! | The identity's transaction is voided, the row carries an `authorization` and the question it names is resolved `import_anyway` at that generation for this row's own batch | the row commits as an ordinary commit and the identity is **replaced** (its transaction and snapshot; the committed decision moves with it) |

use chrono::{DateTime, Utc};
use core_ids::{DerivedIds, FileFingerprint};
use core_ledger::{AccountId, SourceRecordId, TransactionId};
use core_money::Money;
use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;

use crate::apply::restore_question;
use crate::{
    ingestion, CommandMeta, DbError, ImportIdentityClaim, ImportIdentityComponents, RejectCode,
    RestoreAuthorization,
};

/// The audit event recorded when two commits of one identity meet.
pub(crate) const IMPORT_MERGED_EVENT: &str = "import.identity_merged";

/// Original branch, independent of whether a content-keyed decision was already present.
#[derive(Clone, Copy)]
pub(crate) enum CommitResult {
    NewTransaction,
    AlreadyPresent,
    Voided,
    Merged,
    Conflict,
}

/// What the commit does with a claimed identity.
pub(crate) enum Resolution {
    /// No identity row: commit the transaction, then record this identity.
    Commit(Box<NewIdentity>),
    /// The identity decided the command: nothing more is written. The transaction to return.
    Settled(Uuid, CommitResult),
}

/// The identity to record after a commit, with the snapshot a later commit is compared against.
pub(crate) struct NewIdentity {
    id: Uuid,
    components: ImportIdentityComponents,
    snapshot: Snapshot,
    /// The identity row exists and points at a voided transaction: the commit replaces its
    /// transaction and snapshot instead of inserting it (an authorized row of a claimed batch).
    supersede: bool,
}

impl NewIdentity {
    pub(crate) const fn id(&self) -> Uuid {
        self.id
    }
}

/// What a committed identity's row looked like, compared field by field on a later commit of it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) account_id: Uuid,
    pub(crate) amount_minor: i64,
    pub(crate) currency: String,
    pub(crate) posted_date: String,
    pub(crate) provider_description: Option<String>,
}

impl Snapshot {
    /// The snapshot of an incoming row: the provider's posted date and description are the
    /// record's own (`provider`), and a file row's date is the UTC day of the instant it commits as.
    pub(crate) fn of(
        provider: Option<(String, Option<String>)>,
        account_id: Uuid,
        amount: &Money,
        occurred_at: &DateTime<Utc>,
    ) -> Self {
        let (posted_date, provider_description) = match provider {
            Some((posted_date, description)) => (posted_date, description),
            None => (occurred_at.date_naive().to_string(), None),
        };
        Self {
            account_id,
            amount_minor: amount.minor_units(),
            currency: amount.currency().code().to_owned(),
            posted_date,
            provider_description,
        }
    }

    /// The snapshot of a committed import row, read from its class-1 ledger rows: the user's posting
    /// (its account, signed amount and currency) and the UTC day of the instant it is dated. For a
    /// file row this is what [`Snapshot::of`] gave when it committed, so a row repointed at an
    /// existing transaction (a restore's copy, an interim active copy) compares like the row itself.
    /// `None` when the transaction has no posting on a user account. Provider rows carry the
    /// record's own description, which is not on the ledger, so this is the file-row derivation.
    pub(crate) fn of_transaction(
        tx: &Connection,
        transaction_id: Uuid,
    ) -> rusqlite::Result<Option<Self>> {
        let row: Option<(Uuid, i64, String, String)> = tx
            .query_row(
                "SELECT a.id, lp.minor_units, lp.currency, lt.occurred_at
                   FROM ledger_postings lp
                   JOIN accounts a ON a.ledger_account_id = lp.ledger_account_id
                   JOIN ledger_transactions lt ON lt.id = lp.transaction_id
                  WHERE lp.transaction_id = ?1
                  ORDER BY a.id LIMIT 1",
                [transaction_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        Ok(
            row.and_then(|(account_id, amount_minor, currency, occurred_at)| {
                let day = DateTime::parse_from_rfc3339(&occurred_at)
                    .ok()?
                    .with_timezone(&Utc)
                    .date_naive()
                    .to_string();
                Some(Self {
                    account_id,
                    amount_minor,
                    currency,
                    posted_date: day,
                    provider_description: None,
                })
            }),
        )
    }
}

/// What `import_identities` holds for an identity: its transaction, its snapshot and whether that
/// transaction is voided.
pub(crate) struct Held {
    pub(crate) transaction_id: Uuid,
    pub(crate) snapshot: Snapshot,
    pub(crate) voided: bool,
}

/// The identity's row, by identity (never by ledger id).
pub(crate) fn held(tx: &Connection, identity_id: Uuid) -> rusqlite::Result<Option<Held>> {
    tx.query_row(
        "SELECT i.transaction_id, i.account_id, i.amount_minor, i.currency, i.posted_date,
                i.provider_description, lt.voided_at IS NOT NULL
           FROM import_identities i
           LEFT JOIN ledger_transactions lt ON lt.id = i.transaction_id
          WHERE i.identity_id = ?1",
        [identity_id],
        |r| {
            Ok(Held {
                transaction_id: r.get(0)?,
                snapshot: Snapshot {
                    account_id: r.get(1)?,
                    amount_minor: r.get(2)?,
                    currency: r.get(3)?,
                    posted_date: r.get(4)?,
                    provider_description: r.get(5)?,
                },
                voided: r.get::<_, Option<bool>>(6)?.unwrap_or(false),
            })
        },
    )
    .optional()
}

fn invalid(message: &str) -> DbError {
    DbError::reject(RejectCode::PayloadInvalid, message.to_owned())
}

/// The refusal of a restore authorization on a row that claims no identity: it has nothing to be
/// authorized against.
pub(crate) fn authorization_without_identity() -> DbError {
    invalid("a restore authorization needs an import identity")
}

/// The fields of the claimed row's source record and batch that bind the identity to it.
struct Source {
    source_type: String,
    connection_id: Option<Uuid>,
    file_fingerprint: Option<String>,
    batch_id: Uuid,
    external_id: Option<String>,
    normalized_json: String,
}

fn read_source(tx: &Connection, source_record_id: Uuid) -> Result<Source, DbError> {
    Ok(tx.query_row(
        "SELECT sb.source_type, sb.connector_connection_id, sb.file_fingerprint, sb.id,
                sr.external_id, sr.normalized_json
           FROM source_records sr JOIN source_batches sb ON sb.id = sr.source_batch_id
          WHERE sr.id = ?1",
        [source_record_id],
        |r| {
            Ok(Source {
                source_type: r.get(0)?,
                connection_id: r.get(1)?,
                file_fingerprint: r.get(2)?,
                batch_id: r.get(3)?,
                external_id: r.get(4)?,
                normalized_json: r.get(5)?,
            })
        },
    )?)
}

/// Check the claim and decide what the commit does. See the module docs.
#[allow(clippy::too_many_arguments)] // the command's fields plus its metadata
pub(crate) fn resolve(
    tx: &Connection,
    meta: &CommandMeta,
    ids: &DerivedIds,
    claim: &ImportIdentityClaim,
    transaction_id: &TransactionId,
    account_id: &AccountId,
    source_record_id: &SourceRecordId,
    occurred_at: &DateTime<Utc>,
    amount: &Money,
    authorization: &Option<RestoreAuthorization>,
) -> Result<Resolution, DbError> {
    let source = read_source(tx, source_record_id.as_uuid())?;
    let mut provider_snapshot: Option<(String, Option<String>)> = None;

    // 1. The id is the components' derived id, and 2. the components are this row's own.
    match &claim.components {
        ImportIdentityComponents::Provider {
            connection_id,
            provider_account_key,
            provider_txn_id,
        } => {
            let derived = ids
                .provider_txn_id(connection_id, provider_account_key, provider_txn_id)
                .map_err(|_| invalid("an import identity component is not a valid provider id"))?;
            if derived != claim.identity_id {
                return Err(invalid("the import identity does not match its components"));
            }
            if authorization.is_some() {
                return Err(invalid("only a file row may carry a restore authorization"));
            }
            // Only a SimpleFIN transaction has a provider identity (a LunchFlow row has none until its
            // account-key function is verified).
            if source.source_type != "simplefin" {
                return Err(invalid(
                    "only a SimpleFIN transaction has a provider identity",
                ));
            }
            // The record's own normalized payload, through the migration-77 backfill's parser (one
            // function), so a backfilled row's first refresh compares equal.
            let (account_key, posted_date, description) =
                crate::import_identity_backfill::parse_normalized(&source.normalized_json)
                    .ok_or_else(|| invalid("the source record has no readable provider fields"))?;
            if source.connection_id != Some(*connection_id)
                || source.external_id.as_deref() != Some(provider_txn_id.as_str())
                || account_key != *provider_account_key
            {
                return Err(invalid(
                    "the import identity is not the identity of its source record",
                ));
            }
            // A provider row's ledger id IS its derived id, so two devices mint one transaction.
            if transaction_id.as_uuid() != derived {
                return Err(invalid(
                    "a provider transaction's id is its derived identity",
                ));
            }
            provider_snapshot = Some((posted_date, description));
        }
        ImportIdentityComponents::File {
            file_fingerprint,
            row_ordinal,
        } => {
            let fingerprint = FileFingerprint::parse(file_fingerprint)
                .map_err(|_| invalid("an import identity names a malformed file fingerprint"))?;
            let derived = ids
                .file_row_id(&fingerprint, *row_ordinal)
                .map_err(|_| invalid("an import identity names an invalid row ordinal"))?;
            if derived != claim.identity_id {
                return Err(invalid("the import identity does not match its components"));
            }
            if let Some(authorization) = authorization {
                // The question id is derived from the file, so an authorization cannot name another
                // file's question.
                if authorization.question_id != restore_question::question_id(ids, &fingerprint)? {
                    return Err(invalid(
                        "the restore authorization names another file's question",
                    ));
                }
            }
            if source.file_fingerprint.as_deref() != Some(file_fingerprint.as_str()) {
                return Err(invalid(
                    "the import identity is not the identity of its source batch",
                ));
            }
            // The ledger id stays the (batch, ordinal) id of the upload.
            let expected = ids
                .content(
                    "txn.import",
                    &[
                        source.batch_id.as_bytes(),
                        i64::from(*row_ordinal).to_be_bytes().as_slice(),
                    ],
                )
                .map_err(|_| invalid("the row's ledger id cannot be derived"))?;
            if transaction_id.as_uuid() != expected {
                return Err(invalid(
                    "a file row's transaction id is the id of its batch and ordinal",
                ));
            }
        }
    }

    let snapshot = Snapshot::of(provider_snapshot, account_id.as_uuid(), amount, occurred_at);

    // 3. What the table holds for this identity (by identity, never by ledger id).
    let Some(Held {
        transaction_id: held_transaction,
        snapshot: held_snapshot,
        voided,
    }) = held(tx, claim.identity_id)?
    else {
        return Ok(Resolution::Commit(Box::new(NewIdentity {
            id: claim.identity_id,
            components: claim.components.clone(),
            snapshot,
            supersede: false,
        })));
    };
    // A refresh never resurrects what the person voided: only a row of the batch the person claimed
    // through the restore question (`import_anyway`, at that generation) commits over it.
    if voided {
        if row_is_authorized(tx, ids, claim, authorization, source.batch_id)? {
            return Ok(Resolution::Commit(Box::new(NewIdentity {
                id: claim.identity_id,
                components: claim.components.clone(),
                snapshot,
                supersede: true,
            })));
        }
        return Ok(Resolution::Settled(held_transaction, CommitResult::Voided));
    }
    let changed = changed_fields(&claim.components, &held_snapshot, &snapshot);
    if changed.is_empty() {
        record_merged(
            tx,
            meta,
            ids,
            claim.identity_id,
            held_transaction,
            source.batch_id,
        )?;
        return Ok(Resolution::Settled(held_transaction, CommitResult::Merged));
    }
    let kind = match claim.components {
        ImportIdentityComponents::Provider { .. } => "provider_revision",
        ImportIdentityComponents::File { .. } => "file_row_conflict",
    };
    record_disposition(tx, meta, ids, claim.identity_id, kind, &changed)?;
    Ok(Resolution::Settled(
        held_transaction,
        CommitResult::Conflict,
    ))
}

/// The row gate (ADR 0074 Addendum J item 9(b)): the row carries an authorization, and the one
/// question row of its file says `resolved`, `import_anyway`, at the authorization's generation, with
/// this row's own batch as the claimed one. It reads `status`, `outcome`, `generation` and
/// `claimed_source_batch_id` and never `detail`. A file row only: a provider claim never carries one.
fn row_is_authorized(
    tx: &Connection,
    ids: &DerivedIds,
    claim: &ImportIdentityClaim,
    authorization: &Option<RestoreAuthorization>,
    batch_id: Uuid,
) -> Result<bool, DbError> {
    let (Some(authorization), ImportIdentityComponents::File { .. }) =
        (authorization, &claim.components)
    else {
        return Ok(false);
    };
    let disposition = restore_question::disposition_id(ids, authorization.question_id)?;
    Ok(tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM import_dispositions
                         WHERE disposition_id = ?1 AND kind = 'restore_question'
                           AND status = 'resolved' AND outcome = 'import_anyway'
                           AND generation = ?2 AND claimed_source_batch_id = ?3)",
        params![disposition, i64::from(authorization.generation), batch_id],
        |r| r.get(0),
    )?)
}

/// The names of the compared fields that differ: the provider's amount, currency, posted date and
/// description, and for a file row the account, amount, currency and posted date. User-editable fields
/// are never compared.
pub(crate) fn changed_fields(
    components: &ImportIdentityComponents,
    held: &Snapshot,
    claimed: &Snapshot,
) -> Vec<&'static str> {
    let mut changed = Vec::new();
    let provider = matches!(components, ImportIdentityComponents::Provider { .. });
    if !provider && held.account_id != claimed.account_id {
        changed.push("account");
    }
    if held.amount_minor != claimed.amount_minor {
        changed.push("amount");
    }
    if held.currency != claimed.currency {
        changed.push("currency");
    }
    if held.posted_date != claimed.posted_date {
        changed.push("posted_date");
    }
    if provider && held.provider_description != claimed.provider_description {
        changed.push("description");
    }
    changed
}

/// Two commits of one identity met: one `merged` decision (its id is a content id of the identity and
/// `merged`, so a repeat writes nothing) and an audit line keyed by the command.
fn record_merged(
    tx: &Connection,
    meta: &CommandMeta,
    ids: &DerivedIds,
    identity_id: Uuid,
    transaction_id: Uuid,
    batch_id: Uuid,
) -> Result<(), DbError> {
    let id = ids
        .content(
            "import.dedupe-decision",
            &[identity_id.as_bytes(), b"merged"],
        )
        .map_err(|_| invalid("the merged decision's id cannot be derived"))?;
    let at = crate::apply::issued_at_text(meta);
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM dedupe_decisions WHERE id = ?1)",
        [id],
        |r| r.get(0),
    )?;
    if !exists {
        ingestion::record_dedupe_decision(
            tx,
            id,
            &ingestion::NewDedupeDecision {
                source_batch_id: batch_id,
                layer: "transaction",
                transaction_id: Some(transaction_id),
                identity_id: Some(identity_id),
                matched_entity_type: Some("ledger_transaction"),
                matched_entity_id: Some(transaction_id),
                decision: "merged",
                reason: "the same import identity was committed on another device",
            },
            &at,
        )?;
    }
    tx.execute(
        "INSERT OR IGNORE INTO audit_events (id, event_type, command_id, correlation_id, created_at)
         VALUES (?1, ?2, ?1, ?3, ?4)",
        params![
            meta.command_id,
            IMPORT_MERGED_EVENT,
            meta.correlation_id,
            at
        ],
    )?;
    Ok(())
}

/// Record one pending disposition for the identity, or update its detail (a second differing revision,
/// in command order). Never surfaced: nothing reads a pending `provider_revision` or
/// `file_row_conflict` until the resolution that Addendum B item 7 describes exists.
fn record_disposition(
    tx: &Connection,
    meta: &CommandMeta,
    ids: &DerivedIds,
    identity_id: Uuid,
    kind: &str,
    changed: &[&str],
) -> Result<(), DbError> {
    let id = ids
        .content(
            "import.disposition",
            &[identity_id.as_bytes(), kind.as_bytes()],
        )
        .map_err(|_| invalid("the disposition's id cannot be derived"))?;
    tx.execute(
        "INSERT INTO import_dispositions
             (disposition_id, subject_id, kind, status, generation, detail, created_at)
         VALUES (?1, ?2, ?3, 'pending', 1, ?4, ?5)
         ON CONFLICT(disposition_id) DO UPDATE SET detail = excluded.detail",
        params![
            id,
            identity_id,
            kind,
            changed.join(","),
            crate::apply::issued_at_text(meta)
        ],
    )?;
    Ok(())
}

/// Record the identity of a row just committed, with the snapshot a later commit is compared against.
pub(crate) fn record_identity(
    tx: &Connection,
    meta: &CommandMeta,
    transaction_id: Uuid,
    new: &NewIdentity,
) -> Result<(), DbError> {
    let s = &new.snapshot;
    if new.supersede {
        return point_identity_at(tx, new.id, transaction_id, s);
    }
    let at = crate::apply::issued_at_text(meta);
    match &new.components {
        ImportIdentityComponents::Provider {
            connection_id,
            provider_account_key,
            provider_txn_id,
        } => {
            tx.execute(
                "INSERT INTO import_identities
                     (identity_id, kind, connection_id, provider_account_key, provider_txn_id,
                      transaction_id, account_id, amount_minor, currency, posted_date,
                      provider_description, created_at)
                 VALUES (?1, 'provider', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    new.id,
                    connection_id,
                    provider_account_key,
                    provider_txn_id,
                    transaction_id,
                    s.account_id,
                    s.amount_minor,
                    s.currency,
                    s.posted_date,
                    s.provider_description,
                    at
                ],
            )?;
        }
        ImportIdentityComponents::File {
            file_fingerprint,
            row_ordinal,
        } => {
            let fingerprint = FileFingerprint::parse(file_fingerprint)
                .map_err(|_| invalid("an import identity names a malformed file fingerprint"))?;
            tx.execute(
                "INSERT INTO import_identities
                     (identity_id, kind, file_fingerprint, row_ordinal, transaction_id, account_id,
                      amount_minor, currency, posted_date, created_at)
                 VALUES (?1, 'file', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    new.id,
                    fingerprint.as_bytes().as_slice(),
                    i64::from(*row_ordinal),
                    transaction_id,
                    s.account_id,
                    s.amount_minor,
                    s.currency,
                    s.posted_date,
                    at
                ],
            )?;
        }
    }
    Ok(())
}

/// Point an existing identity at another transaction with that transaction's snapshot, and take the
/// identity off the committed decision it had (a restore's copy, a claimed row, an interim repoint):
/// at any time exactly one `committed` decision carries a given `identity_id` (the superseded one
/// keeps its transaction, so the trail of the voided original survives). The caller then puts the
/// identity on the new transaction's committed decision.
pub(crate) fn point_identity_at(
    tx: &Connection,
    identity_id: Uuid,
    transaction_id: Uuid,
    snapshot: &Snapshot,
) -> Result<(), DbError> {
    tx.execute(
        "UPDATE import_identities
            SET transaction_id = ?2, account_id = ?3, amount_minor = ?4, currency = ?5,
                posted_date = ?6
          WHERE identity_id = ?1",
        params![
            identity_id,
            transaction_id,
            snapshot.account_id,
            snapshot.amount_minor,
            snapshot.currency,
            snapshot.posted_date
        ],
    )?;
    tx.execute(
        "UPDATE dedupe_decisions SET identity_id = NULL
          WHERE identity_id = ?1 AND decision = 'committed'",
        [identity_id],
    )?;
    Ok(())
}
