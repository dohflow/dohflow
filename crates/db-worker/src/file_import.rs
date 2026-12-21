//! The file layer of the restore question (`personal-cfo-0g528.3`, S3c part 2; ADR 0074 Addendum J
//! items 5, 6 and 9).
//!
//! Uploading a file again asks one of four things of the vault, and [`DbWorker::file_import_check`]
//! answers from class-1 and class-1b rows only, so a device that never staged the file answers the
//! same way: the file is **new**, is **already imported** (an identity of it points at an active
//! transaction), has an **interim** state to settle first (every identity points at a voided
//! transaction while an active copy of its row stands under another batch: a vault that re-imported
//! silently before the question existed), or is **all voided** and the restore question is asked.
//!
//! A question's machine state (pending, answered on another device, being imported on another device)
//! is derived on read by [`DbWorker::restore_questions`] from the class-1 question row, the class-3
//! staging this device holds and its own logged answers, and never stored.

use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

use crate::apply::restore_question::{self, FileStanding, QuestionRow};
use crate::{DbError, DbWorker, WriteCommand};

/// What uploading a file with a given fingerprint asks of the vault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileImportCheck {
    /// Nothing of this file is held: stage it and commit its rows.
    New,
    /// The file is already imported, by the batch named: skip it without parsing.
    AlreadyImported(Uuid),
    /// Settle the interim first (`RepointImportIdentities`), then check again.
    SettleInterim,
    /// Every row of the file was voided: raise the restore question, and stage the upload and hold it
    /// (C3), never dropping it.
    RestoreQuestion,
}

impl DbWorker {
    /// Decide what uploading a file with `fingerprint` asks of the vault (see the module docs). A
    /// fingerprint that is not in section 12's form has no identity and keeps the local, staging-only
    /// check of [`DbWorker::batch_with_fingerprint`].
    ///
    /// # Errors
    /// [`DbError`] on a storage failure.
    pub fn file_import_check(&self, fingerprint: &str) -> Result<FileImportCheck, DbError> {
        let local = |worker: &Self| -> Result<FileImportCheck, DbError> {
            Ok(match worker.batch_with_fingerprint(fingerprint)? {
                Some(batch) => FileImportCheck::AlreadyImported(batch),
                None => FileImportCheck::New,
            })
        };
        let Ok(parsed) = core_ids::FileFingerprint::parse(fingerprint) else {
            return local(self);
        };
        let standing = {
            let conn = self.read_connection()?;
            let ids = derived_ids(&conn)?;
            restore_question::file_standing(&conn, &ids, &parsed)?
        };
        match standing {
            FileStanding::NoIdentities | FileStanding::Active => local(self),
            FileStanding::Interim => Ok(FileImportCheck::SettleInterim),
            FileStanding::AllVoided => Ok(FileImportCheck::RestoreQuestion),
        }
    }
}

/// An allocator for reads: content ids ignore the instant and the command, so the vault's key is all
/// the derivation needs.
pub(crate) fn derived_ids(conn: &rusqlite::Connection) -> Result<core_ids::DerivedIds, DbError> {
    let vault_id: Uuid = conn.query_row(
        "SELECT vault_id FROM vault_metadata WHERE singleton = 1",
        [],
        |r| r.get(0),
    )?;
    Ok(core_ids::DerivedIds::new(
        core_ids::DerivedIdKey::for_vault(&vault_id),
        crate::IssuedAt::now(),
        Uuid::nil(),
    ))
}

/// What a restore question resolved to, as the row stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// Every voided row came back as a fresh copy.
    Restored,
    /// The voided rows stay voided.
    Dismissed,
    /// An upload's rows were imported over the voided identities instead.
    ImportAnyway,
}

impl RestoreOutcome {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "restored" => Some(Self::Restored),
            "dismissed" => Some(Self::Dismissed),
            "import_anyway" => Some(Self::ImportAnyway),
            _ => None,
        }
    }
}

/// The three machine states of a question this device holds an upload for, derived on read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreQuestionState {
    /// Nobody has answered: the person is asked.
    Pending,
    /// The question resolved `import_anyway` for a batch this device holds: its rows are being
    /// committed over the voided identities (it resumes if the app stopped partway).
    ImportingHere {
        /// The claimed batch, which is one of this device's.
        batch: Uuid,
    },
    /// Resolved `import_anyway` for a batch this device does not hold, whose rows have not landed
    /// here yet (residual (i): its device may not have pushed them).
    BeingImportedElsewhere {
        /// The claimed batch.
        batch: Uuid,
    },
    /// Answered, and nothing is in flight for this device's upload: it was answered on another device
    /// first, or this device's own answer won and the held rows are left to settle.
    Answered {
        /// What the answer did.
        outcome: RestoreOutcome,
        /// The batch whose rows were imported, for `ImportAnyway`.
        claimed_batch: Option<Uuid>,
        /// Whether this device sent an answer of its own that lost the race (an applied no-op).
        own_answer_lost: bool,
    },
}

/// A restore question the vault holds, as this device reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreQuestionInfo {
    /// The question's id (a content id of the file's decoded fingerprint).
    pub question_id: Uuid,
    /// The file's fingerprint, in the form the batches store.
    pub file_fingerprint: String,
    /// The generation the question stands at now.
    pub generation: u32,
    /// When the question was first raised: a stable time for the Money Inbox to surface it at.
    pub raised_at: String,
    /// The derived machine state.
    pub state: RestoreQuestionState,
    /// This device's batches of the file that are held: their rows are staged and not yet committed or
    /// skipped. Oldest first. Empty on a device that never staged the file.
    pub held_batches: Vec<Uuid>,
    /// The file's name (the base name of the earliest batch of it the vault holds), when a batch of it
    /// is here.
    pub file_name: Option<String>,
    /// How many rows of the file are voided: the rows a restore would bring back.
    pub voided_rows: u32,
}

impl DbWorker {
    /// The restore questions this device lists, each with its derived state. Read-only, and read from
    /// the class-1 question rows, so a device that never staged the file lists the same questions as
    /// the one that did (with no held batch). A question is listed while it is pending, while an
    /// upload of it is held here, while its claimed upload is being imported elsewhere, and while this
    /// device's own answer to it lost (so the person is told).
    ///
    /// # Errors
    /// [`DbError`] on a storage failure.
    pub fn restore_questions(&self) -> Result<Vec<RestoreQuestionInfo>, DbError> {
        restore_questions_on(&self.read_connection()?)
    }
}

/// [`DbWorker::restore_questions`] on a connection the caller already holds, so the Money Inbox read
/// derives its card without keying a second connection.
pub(crate) fn restore_questions_on(
    conn: &rusqlite::Connection,
) -> Result<Vec<RestoreQuestionInfo>, DbError> {
    let ids = derived_ids(conn)?;
    let mut out = Vec::new();
    for fingerprint in restore_question::identity_fingerprints(conn)? {
        let Some(row) = restore_question::question_row(conn, &ids, &fingerprint)? else {
            continue;
        };
        let text = restore_question::fingerprint_label(&fingerprint);
        let held_batches = held_batches_of(conn, &text)?;
        let (state, listed) = derive_state(conn, &row, &held_batches)?;
        // A question still pending over a file that is no longer all voided (its rows came back
        // another way) has nothing left to ask.
        let moot = row.pending
            && restore_question::file_standing(conn, &ids, &fingerprint)?
                != FileStanding::AllVoided;
        if !listed || moot {
            continue;
        }
        out.push(RestoreQuestionInfo {
            question_id: row.question_id,
            file_name: file_name_of(conn, &text)?,
            voided_rows: restore_question::voided_identity_count(conn, &fingerprint)?,
            file_fingerprint: text,
            generation: row.generation,
            raised_at: row.raised_at.clone(),
            state,
            held_batches,
        });
    }
    out.sort_by(|a, b| (&a.raised_at, a.question_id).cmp(&(&b.raised_at, b.question_id)));
    Ok(out)
}

/// This device's held batches of one file, oldest first: a batch with at least one staged row that is
/// neither committed, flagged nor skipped.
fn held_batches_of(conn: &rusqlite::Connection, fingerprint: &str) -> Result<Vec<Uuid>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT sb.id
           FROM source_batches sb
          WHERE sb.file_fingerprint = ?1
            AND EXISTS (SELECT 1 FROM staged_transactions st
                          JOIN source_records sr ON sr.id = st.source_record_id
                         WHERE sr.source_batch_id = sb.id AND st.commit_status = 'staged')
          ORDER BY sb.created_at, sb.id",
    )?;
    let rows = stmt
        .query_map([fingerprint], |r| r.get::<_, Uuid>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The base name of the earliest batch of the file the vault holds that has a name.
fn file_name_of(conn: &rusqlite::Connection, fingerprint: &str) -> Result<Option<String>, DbError> {
    let name: Option<String> = conn
        .query_row(
            "SELECT source_name FROM source_batches
              WHERE file_fingerprint = ?1 AND source_name IS NOT NULL AND source_name != ''
              ORDER BY created_at, id LIMIT 1",
            [fingerprint],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    Ok(name.map(|name| {
        name.rsplit(['/', '\\'])
            .next()
            .unwrap_or(name.as_str())
            .to_owned()
    }))
}

/// The state of a question and whether this device lists it.
fn derive_state(
    conn: &rusqlite::Connection,
    row: &QuestionRow,
    held_batches: &[Uuid],
) -> Result<(RestoreQuestionState, bool), DbError> {
    if row.pending {
        return Ok((RestoreQuestionState::Pending, true));
    }
    let outcome = row.outcome.as_deref().and_then(RestoreOutcome::parse);
    if let (Some(RestoreOutcome::ImportAnyway), Some(batch)) = (outcome, row.claimed_batch) {
        if held_batches.contains(&batch) {
            return Ok((RestoreQuestionState::ImportingHere { batch }, true));
        }
        if !restore_question::claimed_rows_landed(conn, batch)? {
            return Ok((RestoreQuestionState::BeingImportedElsewhere { batch }, true));
        }
    }
    let own_answer_lost = own_answer_lost(conn, row)?;
    let listed = !held_batches.is_empty() || own_answer_lost;
    Ok((
        RestoreQuestionState::Answered {
            outcome: outcome.unwrap_or(RestoreOutcome::Dismissed),
            claimed_batch: row.claimed_batch,
            own_answer_lost,
        },
        listed,
    ))
}

/// One answer command of a question the operation log holds.
struct LoggedAnswer {
    /// Whether this device issued it (see [`own_answer_lost`]).
    own: bool,
    question_id: Uuid,
    generation: u32,
    /// Whether it is a claim (as opposed to a confirm or a dismissal).
    is_claim: bool,
    command_id: Uuid,
    correlation_id: Uuid,
    actor_type: String,
    actor_id: String,
}

/// Every confirm, dismiss and claim in the operation log, in log order, decoded.
///
/// A command is **this device's own** by the rule the rebase itself uses to tell its own accepted
/// envelopes from pulled ones: it has a `sync_outbox` row (every local apply while Sync is on writes
/// one in the same transaction, and nothing deletes one except the rebase's rebuild), or its log row
/// carries `rebased_from` (the rebuild re-applies the device's own commands with it). A pulled
/// envelope has neither. `node_id` is no help: it is this vault's id on every row. With Sync off no
/// command has either, so nothing reads as this device's loss; the call's own result covers that case.
fn logged_answers(conn: &rusqlite::Connection) -> Result<Vec<LoggedAnswer>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT ol.payload, ol.command_id, ol.correlation_id, ol.actor_type, ol.actor_id,
                (ol.rebased_from IS NOT NULL
                  OR EXISTS (SELECT 1 FROM sync_outbox so WHERE so.command_id = ol.command_id))
           FROM operation_log ol
          WHERE ol.operation_type IN ('confirm_restore', 'dismiss_restore', 'claim_import_anyway')
          ORDER BY ol.op_seq",
    )?;
    let rows = stmt
        .query_map(params![], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, Uuid>(1)?,
                r.get::<_, Uuid>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, bool>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for (bytes, command_id, correlation_id, actor_type, actor_id, own) in rows {
        let Ok(command) =
            crate::payload::decode_payload(crate::payload::PAYLOAD_SCHEMA_VERSION, &bytes)
        else {
            continue;
        };
        let (question_id, generation, is_claim) = match command {
            WriteCommand::ConfirmRestore {
                question_id,
                generation,
                ..
            }
            | WriteCommand::DismissRestore {
                question_id,
                generation,
            } => (question_id, generation, false),
            WriteCommand::ClaimImportAnyway {
                question_id,
                generation,
                ..
            } => (question_id, generation, true),
            _ => continue,
        };
        out.push(LoggedAnswer {
            own,
            question_id,
            generation,
            is_claim,
            command_id,
            correlation_id,
            actor_type,
            actor_id,
        });
    }
    Ok(out)
}

/// Whether this device's own answer to the question lost the race at the generation it resolved at.
///
/// Apply acts on the first answer carrying a generation and makes the rest no-ops, and a rebase puts a
/// device's own commands after the envelopes it pulled, so the winner at a generation is the first
/// logged answer carrying it. The device lost when it logged an answer at that generation and the
/// winner was not one of them. Only the generation the question stands resolved at counts: an answer
/// that lost at an earlier generation, or a pulled answer of another device, says nothing about it.
pub(crate) fn own_answer_lost(
    conn: &rusqlite::Connection,
    row: &QuestionRow,
) -> Result<bool, DbError> {
    let at_generation: Vec<LoggedAnswer> = logged_answers(conn)?
        .into_iter()
        .filter(|a| a.question_id == row.question_id && a.generation == row.generation)
        .collect();
    let Some(winner) = at_generation.first() else {
        return Ok(false);
    };
    Ok(!winner.own && at_generation.iter().any(|a| a.own))
}

impl DbWorker {
    /// Whether the answer command `command_id` changed its question: an answer that acts appends an
    /// audit line keyed by its command, and one that finds the question already answered (or at
    /// another generation) is an applied no-op that appends none. A call decides its own win from this,
    /// never from a scan of the log.
    ///
    /// # Errors
    /// [`DbError`] on a storage failure.
    pub fn answer_took_effect(&self, command_id: Uuid) -> Result<bool, DbError> {
        let conn = self.read_connection()?;
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM audit_events
                             WHERE command_id = ?1
                               AND event_type IN ('import.restore_confirmed',
                                                  'import.restore_dismissed',
                                                  'import.restore_claimed'))",
            [command_id],
            |r| r.get::<_, bool>(0),
        )?)
    }

    /// The claim that resolved the question `import_anyway` at `generation`, as the seed the claimed
    /// rows' metadata derives from (same correlation id, the claim's command id as their cause): what
    /// resuming an interrupted import needs. `None` when the log holds no such claim.
    ///
    /// # Errors
    /// [`DbError`] on a storage failure.
    pub fn restore_claim_seed(
        &self,
        question_id: Uuid,
        generation: u32,
    ) -> Result<Option<crate::CommandMeta>, DbError> {
        let conn = self.read_connection()?;
        let claim = logged_answers(&conn)?
            .into_iter()
            .find(|a| a.question_id == question_id && a.generation == generation && a.is_claim);
        Ok(claim
            .and_then(|a| claim_seed(a.command_id, a.correlation_id, &a.actor_type, a.actor_id)))
    }

    /// The answer a retried call's idempotency key was already applied as, or `None` when the key
    /// names no applied answer command. A retry after an answer applied and its call stopped (a crash
    /// between the command and the rows it releases or skips) must report what the **original**
    /// command did and finish what it left, not act as a new answer with a fresh command id.
    ///
    /// # Errors
    /// [`DbError`] on a storage failure.
    pub fn replayed_answer(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<ReplayedAnswer>, DbError> {
        let conn = self.read_connection()?;
        let row = conn
            .query_row(
                "SELECT ol.payload, ol.command_id, ol.correlation_id, ol.actor_type, ol.actor_id
                   FROM command_idempotency_keys k
                   JOIN operation_log ol ON ol.op_seq = k.op_seq
                  WHERE k.idempotency_key = ?1
                    AND ol.operation_type IN ('confirm_restore', 'dismiss_restore',
                                              'claim_import_anyway')",
                [idempotency_key],
                |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, Uuid>(1)?,
                        r.get::<_, Uuid>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((bytes, command_id, correlation_id, actor_type, actor_id)) = row else {
            return Ok(None);
        };
        let Ok(command) =
            crate::payload::decode_payload(crate::payload::PAYLOAD_SCHEMA_VERSION, &bytes)
        else {
            return Ok(None);
        };
        Ok(match command {
            WriteCommand::ConfirmRestore {
                question_id,
                generation,
                ..
            }
            | WriteCommand::DismissRestore {
                question_id,
                generation,
            } => Some(ReplayedAnswer {
                question_id,
                generation,
                command_id,
                claim: None,
            }),
            WriteCommand::ClaimImportAnyway {
                question_id,
                generation,
                source_record_id,
            } => {
                let batch = conn
                    .query_row(
                        "SELECT source_batch_id FROM source_records WHERE id = ?1",
                        [source_record_id.as_uuid()],
                        |r| r.get::<_, Uuid>(0),
                    )
                    .optional()?;
                claim_seed(command_id, correlation_id, &actor_type, actor_id)
                    .zip(batch)
                    .map(|(seed, batch)| ReplayedAnswer {
                        question_id,
                        generation,
                        command_id,
                        claim: Some((batch, seed)),
                    })
            }
            _ => None,
        })
    }
}

/// An answer command a retried call's idempotency key was already applied as.
#[derive(Debug, Clone)]
pub struct ReplayedAnswer {
    /// The question it answered.
    pub question_id: Uuid,
    /// The generation it answered at.
    pub generation: u32,
    /// The original command's id: its audit line says whether it took effect.
    pub command_id: Uuid,
    /// For an import-anyway claim: the claimed batch and the seed its rows' metadata derives from.
    pub claim: Option<(Uuid, crate::CommandMeta)>,
}

/// The metadata an import-anyway claim's rows derive from: the claim's correlation id, its command id
/// as their cause (condition C). `None` for an actor type this build does not know.
fn claim_seed(
    command_id: Uuid,
    correlation_id: Uuid,
    actor_type: &str,
    actor_id: String,
) -> Option<crate::CommandMeta> {
    let actor_type = match actor_type {
        "user" => crate::ActorType::User,
        "system" => crate::ActorType::System,
        "importer" => crate::ActorType::Importer,
        "agent" => crate::ActorType::Agent,
        _ => return None,
    };
    Some(crate::CommandMeta {
        command_id,
        correlation_id,
        causation_id: None,
        actor_type,
        actor_id,
        idempotency_key: String::new(),
        issued_at: crate::IssuedAt::now(),
    })
}

impl DbWorker {
    /// Reset this device's staged rows of a file that name a transaction that does not exist to
    /// `skipped`, and return how many. A claim that won here and lost on a rebase leaves its rows
    /// marked committed against transactions the rebase never creates (the replayed claim and rows
    /// no-op through the row gate); the import was lost, so those rows are not imported. Device-local
    /// (class 3): no command, nothing replicates. A committed row whose transaction exists is left
    /// alone.
    ///
    /// # Errors
    /// [`DbError`] on a storage failure.
    pub fn skip_dangling_staged_rows(&self, file_fingerprint: &str) -> Result<u32, DbError> {
        let guard = self.lock();
        let reset = guard.conn.execute(
            "UPDATE staged_transactions SET commit_status = 'skipped'
              WHERE commit_status = 'committed'
                AND committed_transaction_id IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM ledger_transactions lt
                                 WHERE lt.id = staged_transactions.committed_transaction_id)
                AND source_record_id IN (
                      SELECT sr.id FROM source_records sr
                        JOIN source_batches sb ON sb.id = sr.source_batch_id
                       WHERE sb.file_fingerprint = ?1)",
            [file_fingerprint],
        )?;
        Ok(u32::try_from(reset).unwrap_or(u32::MAX))
    }
}

/// An account as one preview reads it, in the vocabulary `AccountView` ships. The values are the
/// account's current ones in the snapshot the preview is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountFacts {
    pub(crate) account_id: Uuid,
    pub(crate) account_name: String,
    pub(crate) account_subtype: Option<String>,
    pub(crate) account_cashflow_role: String,
    pub(crate) account_active: bool,
}

/// One destination of a preview: an account and the rows a restore or an import would put in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreviewTarget {
    pub(crate) account: AccountFacts,
    pub(crate) rows: u32,
    /// Every other account of the vault, active or archived, whose name equals this one's after
    /// trimming outer whitespace and lowercasing, sorted by id. It leans toward listing.
    pub(crate) same_name_accounts: Vec<AccountFacts>,
}

/// What a restore of one question would do, read from class-1 rows only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RestorePreview {
    /// Computed and not verified: no number and no account is given.
    Unavailable { reason: &'static str },
    /// Exact: `rows` is the question's voided rows and the sum of the targets' rows.
    Verified {
        rows: u32,
        targets: Vec<PreviewTarget>,
    },
}

/// The name a person would read as the same: outer whitespace trimmed, Unicode lowercased.
fn same_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// The targets of a preview, in the order the payload lists them (rows descending, then the
/// normalized name, then the id), each with the account as it is now. `None` when a counted
/// account is not in the vault, which the caller reports as inconsistent.
pub(crate) fn preview_targets_on(
    conn: &rusqlite::Connection,
    counts: &std::collections::BTreeMap<Uuid, u32>,
) -> Result<Option<Vec<PreviewTarget>>, DbError> {
    let mut stmt =
        conn.prepare("SELECT id, name, subtype, cashflow_role, active FROM accounts ORDER BY id")?;
    let accounts = stmt
        .query_map([], |r| {
            Ok(AccountFacts {
                account_id: r.get(0)?,
                account_name: r.get(1)?,
                account_subtype: r.get(2)?,
                account_cashflow_role: r.get(3)?,
                account_active: r.get::<_, i64>(4)? != 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let keys: Vec<String> = accounts
        .iter()
        .map(|account| same_name_key(&account.account_name))
        .collect();
    let mut targets = Vec::with_capacity(counts.len());
    for (id, rows) in counts {
        let Some(at) = accounts
            .iter()
            .position(|account| account.account_id == *id)
        else {
            return Ok(None);
        };
        let same_name_accounts = accounts
            .iter()
            .zip(&keys)
            .filter(|(other, key)| other.account_id != *id && **key == keys[at])
            .map(|(other, _)| other.clone())
            .collect();
        targets.push((
            keys[at].clone(),
            PreviewTarget {
                account: accounts[at].clone(),
                rows: *rows,
                same_name_accounts,
            },
        ));
    }
    targets.sort_by(|(a_key, a), (b_key, b)| {
        b.rows
            .cmp(&a.rows)
            .then_with(|| a_key.cmp(b_key))
            .then_with(|| a.account.account_id.cmp(&b.account.account_id))
    });
    Ok(Some(
        targets.into_iter().map(|(_, target)| target).collect(),
    ))
}

/// What a restore of the file `file_fingerprint` (in the form a batch stores) would do, derived from
/// the rows Restore reads and writing nothing. An identity is placed when exactly one posting of its
/// voided transaction is on a ledger account that an account names: that account is where a copy
/// would go. Any identity that is not placed makes the preview unavailable, as a restore of that
/// vault is refused. `voided_rows` is the question's own count, which the targets must add up to.
/// Read inside the snapshot of the caller.
pub(crate) fn restore_preview_on(
    conn: &rusqlite::Connection,
    file_fingerprint: &str,
    voided_rows: u32,
) -> Result<RestorePreview, DbError> {
    let inconsistent = RestorePreview::Unavailable {
        reason: "inconsistent",
    };
    let Ok(parsed) = core_ids::FileFingerprint::parse(file_fingerprint) else {
        return Ok(inconsistent);
    };
    let mut stmt = conn.prepare(
        "SELECT COUNT(a.id), MIN(a.id)
           FROM import_identities i
           JOIN ledger_transactions lt ON lt.id = i.transaction_id AND lt.voided_at IS NOT NULL
           LEFT JOIN ledger_postings lp ON lp.transaction_id = i.transaction_id
           LEFT JOIN accounts a ON a.ledger_account_id = lp.ledger_account_id
          WHERE i.kind = 'file' AND i.file_fingerprint = ?1
          GROUP BY i.identity_id",
    )?;
    let placed = stmt
        .query_map([parsed.as_bytes().as_slice()], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Uuid>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut counts = std::collections::BTreeMap::<Uuid, u32>::new();
    let mut total = 0u32;
    for (accounts, account) in placed {
        let (1, Some(account)) = (accounts, account) else {
            return Ok(RestorePreview::Unavailable {
                reason: "unplaced_rows",
            });
        };
        *counts.entry(account).or_insert(0) += 1;
        total = total.saturating_add(1);
    }
    if total == 0 || total != voided_rows {
        return Ok(inconsistent);
    }
    Ok(match preview_targets_on(conn, &counts)? {
        Some(targets) => RestorePreview::Verified {
            rows: total,
            targets,
        },
        None => inconsistent,
    })
}
