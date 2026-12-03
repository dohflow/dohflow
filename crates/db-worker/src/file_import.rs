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

use rusqlite::params;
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

/// A restore question a re-upload on this device is waiting on.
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
    /// skipped. Oldest first.
    pub held_batches: Vec<Uuid>,
}

impl DbWorker {
    /// The restore questions this device is holding an upload for, with each one's derived state.
    /// Read-only. A question appears while a batch of its file is held here; once every held row has
    /// been committed or skipped it is gone.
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
    for (fingerprint, held_batches) in held_batches_by_fingerprint(conn)? {
        let Ok(parsed) = core_ids::FileFingerprint::parse(&fingerprint) else {
            continue;
        };
        let Some(row) = restore_question::question_row(conn, &ids, &parsed)? else {
            continue;
        };
        let state = derive_state(conn, &row, &held_batches)?;
        out.push(RestoreQuestionInfo {
            question_id: row.question_id,
            file_fingerprint: fingerprint,
            generation: row.generation,
            raised_at: row.raised_at.clone(),
            state,
            held_batches,
        });
    }
    Ok(out)
}

/// This device's held batches, grouped by file fingerprint: a batch with at least one staged row that
/// is neither committed, flagged nor skipped.
fn held_batches_by_fingerprint(
    conn: &rusqlite::Connection,
) -> Result<Vec<(String, Vec<Uuid>)>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT sb.file_fingerprint, sb.id
           FROM source_batches sb
          WHERE sb.file_fingerprint IS NOT NULL
            AND EXISTS (SELECT 1 FROM staged_transactions st
                          JOIN source_records sr ON sr.id = st.source_record_id
                         WHERE sr.source_batch_id = sb.id AND st.commit_status = 'staged')
          ORDER BY sb.file_fingerprint, sb.created_at, sb.id",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Uuid>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut grouped: Vec<(String, Vec<Uuid>)> = Vec::new();
    for (fingerprint, batch) in rows {
        match grouped.last_mut() {
            Some((last, batches)) if *last == fingerprint => batches.push(batch),
            _ => grouped.push((fingerprint, vec![batch])),
        }
    }
    Ok(grouped)
}

fn derive_state(
    conn: &rusqlite::Connection,
    row: &QuestionRow,
    held_batches: &[Uuid],
) -> Result<RestoreQuestionState, DbError> {
    if row.pending {
        return Ok(RestoreQuestionState::Pending);
    }
    let outcome = row.outcome.as_deref().and_then(RestoreOutcome::parse);
    if let (Some(RestoreOutcome::ImportAnyway), Some(batch)) = (outcome, row.claimed_batch) {
        if held_batches.contains(&batch) {
            return Ok(RestoreQuestionState::ImportingHere { batch });
        }
        if !restore_question::claimed_rows_landed(conn, batch)? {
            return Ok(RestoreQuestionState::BeingImportedElsewhere { batch });
        }
    }
    Ok(RestoreQuestionState::Answered {
        outcome: outcome.unwrap_or(RestoreOutcome::Dismissed),
        claimed_batch: row.claimed_batch,
        own_answer_lost: own_answer_lost(conn, row)?,
    })
}

/// Whether this device logged an answer to the question at the generation it resolved at (or an
/// earlier one) that applied as a no-op: the loser of the race. An answer that changed something
/// leaves an audit line keyed by its command, so an own answer with none lost.
fn own_answer_lost(conn: &rusqlite::Connection, row: &QuestionRow) -> Result<bool, DbError> {
    let mut stmt = conn.prepare(
        "SELECT ol.payload FROM operation_log ol
          WHERE ol.operation_type IN ('confirm_restore', 'dismiss_restore', 'claim_import_anyway')
            AND NOT EXISTS (SELECT 1 FROM audit_events ae WHERE ae.command_id = ol.command_id)
          ORDER BY ol.op_seq",
    )?;
    let payloads = stmt
        .query_map(params![], |r| r.get::<_, Vec<u8>>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for bytes in payloads {
        let Ok(command) =
            crate::payload::decode_payload(crate::payload::PAYLOAD_SCHEMA_VERSION, &bytes)
        else {
            continue;
        };
        let (question, generation) = match command {
            WriteCommand::ConfirmRestore {
                question_id,
                generation,
                ..
            }
            | WriteCommand::DismissRestore {
                question_id,
                generation,
            }
            | WriteCommand::ClaimImportAnyway {
                question_id,
                generation,
                ..
            } => (question_id, generation),
            _ => continue,
        };
        if question == row.question_id && generation <= row.generation {
            return Ok(true);
        }
    }
    Ok(false)
}
