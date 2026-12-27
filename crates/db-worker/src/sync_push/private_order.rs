//! A dormant, test-only oracle for which unpushed command could be sent first while an import
//! preview stays on the device (`personal-cfo-elciw`). Nothing in the product calls it: the push
//! still takes the oldest run of the outbox. It reads a captured outbox and local provenance
//! facts and answers with advice, never with something that can be sent. Whatever it cannot show
//! from those inputs, including every import with any recorded decision, is a hold.

use std::collections::{BTreeMap, BTreeSet};
use std::mem::discriminant;

use sync_core::row_digest::{primary_key, Kind, Value};
use uuid::Uuid;

use crate::rebase::{LocalCommand, OutboxEntryState};
use crate::sync_references::closure_references;
use crate::WriteCommand;

/// What the oracle would do with a capture. Advice only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Advice {
    /// No import work is in the capture: the outbox keeps its physical order.
    Ordinary,
    /// This command does not depend on any withheld work and is the oldest such one.
    WouldSelect(Uuid),
    /// Only withheld import work is in the capture.
    PrivateIdle,
    /// A command has already been attempted, which comes before any new choice.
    RecoverExisting,
    /// The inputs do not show that anything may be chosen.
    Hold(Reason),
}

/// Why the oracle holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    /// Identities repeat or disagree, or the capture is out of order.
    Capture,
    /// A provenance fact is missing or does not match the captured commands.
    Provenance,
    /// An import has, or may have, a decision or an end state.
    UnknownOutcome,
    /// A command of a kind the oracle knows nothing about.
    Unsupported,
    /// Withheld work, or work tied to it, was already attempted.
    PrivateAttempt,
    /// The attempted commands cannot be shown to be one send.
    AmbiguousAttempt,
    /// A command may depend on another one.
    Dependency,
    /// The command names an account the accepted state does not hold.
    UnknownAccount,
    /// A command wrote or referenced something beyond what its kind should.
    SharedEffect,
}

/// Whether an import is known to have no decision at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Review {
    /// Nothing was matched, flagged, skipped, claimed, committed, voided or discarded.
    NothingDecided,
    /// Anything else, or not known.
    Unknown,
}

/// Explicit local provenance of one import: the unpushed commands its importer recorded.
#[derive(Debug, Clone)]
struct BatchFact {
    batch: Uuid,
    commands: BTreeSet<Uuid>,
    review: Review,
}

/// Advise on `capture`, the whole outbox in local order. `accounts` are the ids of the accounts
/// the accepted state holds.
fn advise_private_order(
    capture: &[LocalCommand],
    facts: &[BatchFact],
    accounts: &BTreeSet<Uuid>,
) -> Advice {
    decide(capture, facts, accounts).unwrap_or_else(Advice::Hold)
}

fn decide(
    capture: &[LocalCommand],
    facts: &[BatchFact],
    accounts: &BTreeSet<Uuid>,
) -> Result<Advice, Reason> {
    let ids = check_capture(capture)?;
    let owner = check_provenance(capture, facts, &ids)?;

    let tied = tied_to(capture, owner.keys().copied().collect());

    let attempted: Vec<(usize, &LocalCommand)> = capture
        .iter()
        .enumerate()
        .filter(|(_, c)| c.entry != OutboxEntryState::Pending)
        .collect();
    if let Some(&(start, first)) = attempted.first() {
        if attempted
            .iter()
            .any(|(_, c)| tied.contains(&c.meta.command_id))
        {
            return Err(Reason::PrivateAttempt);
        }
        if attempted
            .iter()
            .any(|(_, c)| !matches!(c.cmd, WriteCommand::UpdateAccount { .. }))
        {
            return Err(Reason::Unsupported);
        }
        let one_run = attempted.iter().zip(start..).all(|(&(at, c), expected)| {
            at == expected && discriminant(&c.entry) == discriminant(&first.entry)
        });
        return if one_run {
            Ok(Advice::RecoverExisting)
        } else {
            Err(Reason::AmbiguousAttempt)
        };
    }

    if capture
        .iter()
        .any(|c| batch_of(&c.cmd).is_none() && !matches!(c.cmd, WriteCommand::UpdateAccount { .. }))
    {
        return Err(Reason::Unsupported);
    }
    if facts.iter().any(|f| f.review != Review::NothingDecided) {
        return Err(Reason::UnknownOutcome);
    }
    for command in capture {
        let Some(batch) = owner.get(&command.meta.command_id) else {
            continue;
        };
        if let WriteCommand::UpdateBatchState {
            status,
            committed_count,
            skipped_count,
            ..
        } = &command.cmd
        {
            if !matches!(status.as_str(), "parsing" | "staged")
                || *committed_count != 0
                || *skipped_count != 0
            {
                return Err(Reason::UnknownOutcome);
            }
        }
        if !command.command.write_set_keys.is_empty()
            || !closure_references(&command.cmd).is_empty()
        {
            return Err(Reason::SharedEffect);
        }
        if command
            .meta
            .causation_id
            .is_some_and(|cause| owner.get(&cause) != Some(batch))
        {
            return Err(Reason::Dependency);
        }
    }
    if facts.is_empty() {
        return Ok(Advice::Ordinary);
    }

    // The oldest command that is not import work, which must stand entirely alone.
    let Some(next) = capture
        .iter()
        .find(|c| !owner.contains_key(&c.meta.command_id))
    else {
        return Ok(Advice::PrivateIdle);
    };
    let group = capture
        .iter()
        .filter(|c| c.meta.correlation_id == next.meta.correlation_id)
        .count();
    if group != 1 || next.meta.causation_id.is_some() {
        return Err(Reason::Dependency);
    }
    let WriteCommand::UpdateAccount { id, .. } = &next.cmd else {
        return Err(Reason::Unsupported);
    };
    let account = id.as_uuid();
    if !accounts.contains(&account) {
        return Err(Reason::UnknownAccount);
    }
    let row = primary_key(&[(Kind::Uuid, Value::Blob(account.as_bytes()))])
        .map_err(|_| Reason::SharedEffect)?;
    match next.command.write_set_keys.as_slice() {
        [(table, key)] if table == "accounts" && *key == row => {
            Ok(Advice::WouldSelect(next.meta.command_id))
        }
        _ => Err(Reason::SharedEffect),
    }
}

/// `withheld` and everything tied to it: whole correlation groups and causal descendants, closed
/// to a fixed point.
fn tied_to(capture: &[LocalCommand], withheld: BTreeSet<Uuid>) -> BTreeSet<Uuid> {
    let mut tied = withheld;
    loop {
        let groups: BTreeSet<Uuid> = capture
            .iter()
            .filter(|c| tied.contains(&c.meta.command_id))
            .map(|c| c.meta.correlation_id)
            .collect();
        let before = tied.len();
        for c in capture {
            if groups.contains(&c.meta.correlation_id)
                || c.meta
                    .causation_id
                    .is_some_and(|cause| tied.contains(&cause))
            {
                tied.insert(c.meta.command_id);
            }
        }
        if tied.len() == before {
            return tied;
        }
    }
}

/// The command ids, once every identity is unique and consistent and the order is the log's.
fn check_capture(capture: &[LocalCommand]) -> Result<BTreeSet<Uuid>, Reason> {
    let mut ids = BTreeSet::new();
    let mut keys = BTreeSet::new();
    let mut last = None;
    for c in capture {
        let consistent = c.command.command_id == c.meta.command_id
            && c.command.correlation_id == c.meta.correlation_id
            && c.command.causation_id == c.meta.causation_id;
        if !consistent
            || !ids.insert(c.meta.command_id)
            || !keys.insert(c.meta.idempotency_key.as_str())
            || last.is_some_and(|previous| previous >= c.old_op_seq)
        {
            return Err(Reason::Capture);
        }
        last = Some(c.old_op_seq);
    }
    Ok(ids)
}

/// Each import command's batch. The facts and the captured commands must say the same, and every
/// batch's creation must be captured, once, ahead of the rest of it.
fn check_provenance(
    capture: &[LocalCommand],
    facts: &[BatchFact],
    ids: &BTreeSet<Uuid>,
) -> Result<BTreeMap<Uuid, Uuid>, Reason> {
    let mut owner = BTreeMap::new();
    let mut batches = BTreeSet::new();
    for fact in facts {
        if !batches.insert(fact.batch) || fact.commands.is_empty() {
            return Err(Reason::Provenance);
        }
        for id in &fact.commands {
            if !ids.contains(id) || owner.insert(*id, fact.batch).is_some() {
                return Err(Reason::Provenance);
            }
        }
    }
    let mut created = BTreeSet::new();
    for c in capture {
        let batch = batch_of(&c.cmd);
        if batch != owner.get(&c.meta.command_id).copied() {
            return Err(Reason::Provenance);
        }
        if let Some(batch) = batch {
            let creates = matches!(c.cmd, WriteCommand::CreateSourceBatch { .. });
            if created.insert(batch) != creates {
                return Err(Reason::Provenance);
            }
        }
    }
    Ok(owner)
}

/// The batch of the three import kinds the oracle knows.
fn batch_of(cmd: &WriteCommand) -> Option<Uuid> {
    match cmd {
        WriteCommand::CreateSourceBatch { id, .. } => Some(id.as_uuid()),
        WriteCommand::AttachSourceRecord { batch_id, .. }
        | WriteCommand::UpdateBatchState { batch_id, .. } => Some(batch_id.as_uuid()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use core_ledger::{
        Account, AccountFlags, AccountId, CashflowRole, LedgerAccountId, SourceBatchId,
        SourceRecordId,
    };
    use core_money::Currency;
    use rusqlite::types::Value as Sql;
    use tempfile::TempDir;

    use super::*;
    use crate::{ActorType, CommandMeta, DbWorker, IssuedAt};

    /// A Sync-enabled vault with one account that is already in the accepted state.
    struct Fixture {
        _dir: TempDir,
        worker: DbWorker,
        account: AccountId,
    }

    impl Fixture {
        // Not `new`: the apply clock ratchet matches helper names, and this one opens a vault.
        fn open() -> Self {
            let dir = TempDir::new().unwrap();
            let worker =
                DbWorker::open(dir.path().join("a.vault"), "correct horse battery staple").unwrap();
            let account = Account::new(
                AccountId::new(),
                LedgerAccountId::new(),
                "Checking",
                CashflowRole::LiquidCash,
                Currency::Usd,
                AccountFlags::default(),
            );
            let id = account.id();
            worker
                .dispatch(
                    meta(),
                    WriteCommand::CreateAccount {
                        account: Box::new(account),
                        opening_balance: None,
                    },
                )
                .unwrap();
            worker
                .lock()
                .conn
                .execute(
                    "INSERT INTO sync_base (singleton, base_seq, base_digest, state, updated_at)
                     VALUES (1, 20, zeroblob(32), 'Ready', '2026-12-01T00:00:00Z')",
                    [],
                )
                .unwrap();
            Self {
                _dir: dir,
                worker,
                account: id,
            }
        }

        fn run(&self, meta: CommandMeta, cmd: WriteCommand) -> Uuid {
            let id = meta.command_id;
            self.worker.dispatch(meta, cmd).unwrap();
            id
        }

        fn rename(&self, name: &str) -> Uuid {
            self.run(meta(), self.rename_cmd(name))
        }

        fn rename_cmd(&self, name: &str) -> WriteCommand {
            WriteCommand::UpdateAccount {
                id: self.account,
                name: name.to_owned(),
            }
        }

        /// The importer's commands for one staged preview, under one correlation.
        fn preview(&self) -> BatchFact {
            let batch = Uuid::now_v7();
            let correlation = Uuid::now_v7();
            let grouped = || CommandMeta {
                correlation_id: correlation,
                ..meta()
            };
            let commands = [
                self.run(grouped(), create_batch(batch)),
                self.run(grouped(), attach(batch)),
                self.run(grouped(), batch_state(batch, "staged")),
            ];
            fact(batch, &commands)
        }

        fn capture(&self) -> Vec<LocalCommand> {
            self.worker.read_local_commands().unwrap()
        }

        fn accounts(&self) -> BTreeSet<Uuid> {
            BTreeSet::from([self.account.as_uuid()])
        }

        /// The oracle's answer. It also checks that asking changed no row, the counter register
        /// included. The oracle takes no log, witness or artifact service, so it can call none.
        fn advise(&self, capture: &[LocalCommand], facts: &[BatchFact]) -> Advice {
            let before = self.rows();
            let advice = advise_private_order(capture, facts, &self.accounts());
            assert_eq!(self.rows(), before);
            advice
        }

        fn rows(&self) -> Vec<Vec<Sql>> {
            let conn = self.worker.read_connection().unwrap();
            let mut out = Vec::new();
            for table in [
                "accounts",
                "operation_log",
                "source_batches",
                "source_records",
                "sync_base",
                "sync_counter_register",
                "sync_outbox",
            ] {
                let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
                let columns = stmt.column_count();
                let rows = stmt
                    .query_map([], |r| {
                        (0..columns)
                            .map(|c| r.get::<_, Sql>(c))
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })
                    .unwrap();
                for row in rows {
                    out.push(row.unwrap());
                }
            }
            out
        }
    }

    fn meta() -> CommandMeta {
        CommandMeta {
            command_id: Uuid::now_v7(),
            correlation_id: Uuid::now_v7(),
            causation_id: None,
            actor_type: ActorType::User,
            actor_id: "tester".to_owned(),
            idempotency_key: Uuid::new_v4().to_string(),
            issued_at: IssuedAt::now(),
        }
    }

    fn create_batch(batch: Uuid) -> WriteCommand {
        WriteCommand::CreateSourceBatch {
            id: SourceBatchId::from_uuid(batch),
            source_type: "csv".to_owned(),
            source_name: Some("sentinel.csv".to_owned()),
            file_fingerprint: Some(format!("sentinel-{batch}")),
            parser_version: Some("1.0.0".to_owned()),
            connector_connection_id: None,
        }
    }

    fn attach(batch: Uuid) -> WriteCommand {
        WriteCommand::AttachSourceRecord {
            id: SourceRecordId::from_uuid(Uuid::now_v7()),
            batch_id: SourceBatchId::from_uuid(batch),
            external_id: None,
            source_hash: format!("sentinel-row-{batch}"),
            normalized_json: "{}".to_owned(),
            parse_confidence_bps: Some(10_000),
        }
    }

    fn batch_state(batch: Uuid, status: &str) -> WriteCommand {
        WriteCommand::UpdateBatchState {
            batch_id: SourceBatchId::from_uuid(batch),
            status: status.to_owned(),
            staged_count: 1,
            committed_count: 0,
            skipped_count: 0,
        }
    }

    fn fact(batch: Uuid, commands: &[Uuid]) -> BatchFact {
        BatchFact {
            batch,
            commands: commands.iter().copied().collect(),
            review: Review::NothingDecided,
        }
    }

    /// Rewrites both copies of a captured command's cause.
    fn cause(command: &mut LocalCommand, cause: Uuid) {
        command.meta.causation_id = Some(cause);
        command.command.causation_id = Some(cause);
    }

    /// Rewrites both copies of a captured command's group.
    fn join(command: &mut LocalCommand, group: Uuid) {
        command.meta.correlation_id = group;
        command.command.correlation_id = group;
    }

    fn approved() -> OutboxEntryState {
        OutboxEntryState::Approved { sealed: vec![0] }
    }

    fn bound() -> OutboxEntryState {
        OutboxEntryState::Bound {
            sealed: vec![0],
            seq: 21,
            result_ref: None,
        }
    }

    #[test]
    fn an_ordinary_pair_keeps_its_physical_order() {
        let f = Fixture::open();
        f.rename("Travel");
        f.rename("Trips");

        assert_eq!(f.advise(&f.capture(), &[]), Advice::Ordinary);
    }

    #[test]
    fn no_prefix_of_a_preview_is_selectable() {
        let f = Fixture::open();
        let preview = f.preview();
        let capture = f.capture();
        assert_eq!(capture.len(), 3);
        for length in 1..=capture.len() {
            let prefix = &capture[..length];
            // Each has an empty manifest, which still tells a peer that there is an import.
            assert!(closure_references(&prefix[length - 1].cmd).is_empty());
            let ids: Vec<Uuid> = prefix.iter().map(|c| c.meta.command_id).collect();

            assert_eq!(
                f.advise(prefix, &[fact(preview.batch, &ids)]),
                Advice::PrivateIdle
            );
        }
    }

    #[test]
    fn independent_renames_pass_interleaved_previews_in_their_own_order() {
        let f = Fixture::open();
        let first = f.preview();
        let travel = f.rename("Travel");
        let second = f.preview();
        let trips = f.rename("Trips");
        let facts = [first, second];
        let mut capture = f.capture();

        assert_eq!(f.advise(&capture, &facts), Advice::WouldSelect(travel));
        capture.retain(|c| c.meta.command_id != travel);
        assert_eq!(f.advise(&capture, &facts), Advice::WouldSelect(trips));
        capture.retain(|c| c.meta.command_id != trips);
        assert_eq!(f.advise(&capture, &facts), Advice::PrivateIdle);
    }

    #[test]
    fn a_rename_tied_to_another_command_is_held() {
        let f = Fixture::open();
        let preview = f.preview();
        f.rename("Travel");
        let facts = [preview];
        let capture = f.capture();
        let preview_meta = capture[0].meta.clone();

        let mut shared_group = capture.clone();
        shared_group[3].meta.correlation_id = preview_meta.correlation_id;
        shared_group[3].command.correlation_id = preview_meta.correlation_id;
        assert_eq!(
            f.advise(&shared_group, &facts),
            Advice::Hold(Reason::Dependency)
        );

        let mut caused = capture.clone();
        caused[3].meta.causation_id = Some(preview_meta.command_id);
        caused[3].command.causation_id = Some(preview_meta.command_id);
        assert_eq!(f.advise(&caused, &facts), Advice::Hold(Reason::Dependency));

        // The preview itself was caused by something outside it.
        let mut outside = capture.clone();
        let cause = Some(capture[3].meta.command_id);
        outside[0].meta.causation_id = cause;
        outside[0].command.causation_id = cause;
        assert_eq!(f.advise(&outside, &facts), Advice::Hold(Reason::Dependency));
    }

    #[test]
    fn an_attempt_indirectly_tied_to_a_preview_is_held() {
        let f = Fixture::open();
        let preview = f.preview();
        f.rename("Travel");
        f.rename("Trips");
        let facts = [preview];
        let mut capture = f.capture();
        let create = capture[0].meta.command_id;
        let travel = capture[3].meta.command_id;
        cause(&mut capture[3], create);
        cause(&mut capture[4], travel);

        for state in [approved(), bound()] {
            let mut attempted = capture.clone();
            attempted[4].entry = state;
            assert_eq!(
                f.advise(&attempted, &facts),
                Advice::Hold(Reason::PrivateAttempt)
            );
        }
    }

    #[test]
    fn an_attempt_tied_to_a_preview_through_a_second_group_is_held() {
        let f = Fixture::open();
        let preview = f.preview();
        for name in ["Travel", "Trips", "Holidays"] {
            f.rename(name);
        }
        let facts = [preview];
        let mut capture = f.capture();
        // Holidays is caused by Trips, which shares Travel's group, which the preview caused.
        let create = capture[0].meta.command_id;
        let trips = capture[4].meta.command_id;
        let group = capture[3].meta.correlation_id;
        cause(&mut capture[3], create);
        join(&mut capture[4], group);
        cause(&mut capture[5], trips);

        for state in [approved(), bound()] {
            let mut attempted = capture.clone();
            attempted[5].entry = state;
            assert_eq!(
                f.advise(&attempted, &facts),
                Advice::Hold(Reason::PrivateAttempt)
            );
        }
    }

    #[test]
    fn a_rename_whose_write_key_is_not_its_account_is_held() {
        let f = Fixture::open();
        let preview = f.preview();
        let travel = f.rename("Travel");
        let facts = [preview];
        let capture = f.capture();
        assert_eq!(f.advise(&capture, &facts), Advice::WouldSelect(travel));

        let real = capture[3].command.write_set_keys[0].1.clone();
        let other = Uuid::now_v7();
        let other = primary_key(&[(Kind::Uuid, Value::Blob(other.as_bytes()))]).unwrap();
        let truncated = real[..real.len() - 1].to_vec();
        let mut extended = real.clone();
        extended.push(0);
        for key in [Vec::new(), other, truncated, extended] {
            let mut wrong = capture.clone();
            wrong[3].command.write_set_keys[0].1 = key;
            assert_eq!(f.advise(&wrong, &facts), Advice::Hold(Reason::SharedEffect));
        }
    }

    #[test]
    fn a_second_member_of_the_rename_group_holds_it() {
        let f = Fixture::open();
        let preview = f.preview();
        let correlation = Uuid::now_v7();
        for name in ["Travel", "Trips"] {
            f.run(
                CommandMeta {
                    correlation_id: correlation,
                    ..meta()
                },
                f.rename_cmd(name),
            );
        }

        assert_eq!(
            f.advise(&f.capture(), &[preview]),
            Advice::Hold(Reason::Dependency)
        );
    }

    #[test]
    fn an_unexpected_account_or_write_is_held() {
        let f = Fixture::open();
        let preview = f.preview();
        f.rename("Travel");
        let facts = [preview];
        let capture = f.capture();

        assert_eq!(
            advise_private_order(&capture, &facts, &BTreeSet::new()),
            Advice::Hold(Reason::UnknownAccount)
        );

        let written = capture[3].command.write_set_keys[0].clone();
        let mut preview_wrote = capture.clone();
        preview_wrote[1].command.write_set_keys.push(written);
        assert_eq!(
            f.advise(&preview_wrote, &facts),
            Advice::Hold(Reason::SharedEffect)
        );

        let mut rename_wrote = capture.clone();
        rename_wrote[3]
            .command
            .write_set_keys
            .push(("categories".to_owned(), vec![1; 16]));
        assert_eq!(
            f.advise(&rename_wrote, &facts),
            Advice::Hold(Reason::SharedEffect)
        );
    }

    #[test]
    fn missing_or_inconsistent_provenance_is_held() {
        let f = Fixture::open();
        let preview = f.preview();
        let travel = f.rename("Travel");
        let capture = f.capture();
        let held = Advice::Hold(Reason::Provenance);

        assert_eq!(f.advise(&capture, &[]), held);

        let mut claims_rename = preview.clone();
        claims_rename.commands.insert(travel);
        assert_eq!(f.advise(&capture, &[claims_rename]), held);

        let mut claims_absent = preview.clone();
        claims_absent.commands.insert(Uuid::now_v7());
        assert_eq!(f.advise(&capture, &[claims_absent]), held);

        let mut wrong_batch = preview.clone();
        wrong_batch.batch = Uuid::now_v7();
        assert_eq!(f.advise(&capture, &[wrong_batch]), held);

        assert_eq!(
            f.advise(&capture, &[preview.clone(), preview.clone()]),
            held
        );

        // The batch's parent is not in the capture.
        let mut orphaned = preview.clone();
        orphaned.commands.remove(&capture[0].meta.command_id);
        assert_eq!(f.advise(&capture[1..], &[orphaned]), held);
    }

    #[test]
    fn a_capture_that_repeats_or_reorders_commands_is_held() {
        let f = Fixture::open();
        f.rename("Travel");
        f.rename("Trips");
        let capture = f.capture();
        let held = Advice::Hold(Reason::Capture);

        let mut repeated = capture.clone();
        repeated.push(capture[1].clone());
        assert_eq!(f.advise(&repeated, &[]), held);

        let mut reordered = capture.clone();
        reordered.swap(0, 1);
        assert_eq!(f.advise(&reordered, &[]), held);
    }

    #[test]
    fn an_import_with_any_decision_or_end_state_is_held() {
        let f = Fixture::open();
        let preview = f.preview();
        f.rename("Travel");
        let capture = f.capture();
        let held = Advice::Hold(Reason::UnknownOutcome);

        let mut undecided = preview.clone();
        undecided.review = Review::Unknown;
        assert_eq!(f.advise(&capture, &[undecided]), held);

        for (status, committed, skipped) in [
            ("failed", 0, 0),
            ("discarded", 0, 0),
            ("committed", 1, 0),
            ("staged", 0, 1),
        ] {
            let mut ended = capture.clone();
            ended[2].cmd = WriteCommand::UpdateBatchState {
                batch_id: SourceBatchId::from_uuid(preview.batch),
                status: status.to_owned(),
                staged_count: 1,
                committed_count: committed,
                skipped_count: skipped,
            };
            assert_eq!(
                f.advise(&ended, std::slice::from_ref(&preview)),
                held,
                "{status}"
            );
        }
    }

    #[test]
    fn an_existing_attempt_comes_before_any_new_choice() {
        let f = Fixture::open();
        let preview = f.preview();
        f.rename("Travel");
        f.rename("Trips");
        let facts = [preview];
        let capture = f.capture();

        for state in [approved(), bound()] {
            let mut attempted = capture.clone();
            attempted[4].entry = state.clone();
            assert_eq!(f.advise(&attempted, &facts), Advice::RecoverExisting);

            let mut private = capture.clone();
            private[0].entry = state;
            assert_eq!(
                f.advise(&private, &facts),
                Advice::Hold(Reason::PrivateAttempt)
            );
        }

        let mut tied = capture.clone();
        tied[3].entry = approved();
        tied[3].meta.correlation_id = capture[0].meta.correlation_id;
        tied[3].command.correlation_id = capture[0].meta.correlation_id;
        assert_eq!(
            f.advise(&tied, &facts),
            Advice::Hold(Reason::PrivateAttempt)
        );

        let mut mixed = capture.clone();
        mixed[3].entry = approved();
        mixed[4].entry = bound();
        assert_eq!(
            f.advise(&mixed, &facts),
            Advice::Hold(Reason::AmbiguousAttempt)
        );
    }

    #[test]
    fn attempts_that_are_not_adjacent_are_held() {
        let f = Fixture::open();
        for name in ["Travel", "Trips", "Holidays"] {
            f.rename(name);
        }
        let mut capture = f.capture();
        capture[0].entry = approved();
        capture[2].entry = approved();

        assert_eq!(
            f.advise(&capture, &[]),
            Advice::Hold(Reason::AmbiguousAttempt)
        );
    }

    #[test]
    fn a_command_of_an_unknown_kind_is_a_barrier() {
        let f = Fixture::open();
        let preview = f.preview();
        f.rename("Travel");
        f.run(meta(), WriteCommand::ArchiveAccount(f.account));
        let facts = [preview];
        let mut capture = f.capture();
        let held = Advice::Hold(Reason::Unsupported);

        assert_eq!(f.advise(&capture, &facts), held);
        assert_eq!(f.advise(&capture[4..], &[]), held);

        // Nor is an attempt of an unknown kind handed to recovery.
        capture[4].entry = approved();
        assert_eq!(f.advise(&capture, &facts), held);
    }
}
