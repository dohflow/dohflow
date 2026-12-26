//! An import and an attachment through the same cycle step (`personal-cfo-elciw`), over the
//! in-memory log and the in-memory artifact service. Synthetic data only.

use std::cell::Cell;

use chrono::NaiveDate;
use core_ledger::{
    AccountId, AttachmentId, SourceBatchId, SourceRecordId, StagedTransactionId, TransactionId,
};
use core_money::{Currency, Money};
use db_worker::sync_loop::{step_with, CycleService, ServiceStop, Step, Stop};
use db_worker::sync_push::{Accepted, LogError, LogService as ClientLog, PulledEntry};
use db_worker::{DbWorker, StagedDecision, WriteCommand};
use importer_core::{ParsedAccount, ParsedBatch, ParsedRecord, ParsedTransaction};
use sync_core::artifact::{ArtifactId, ArtifactReceipt};
use sync_core::artifact_transport::{ArtifactStatus, ArtifactTransport, TransportError};
use sync_core::header::parse_container;
use sync_core::producer::UploadApproved;
use uuid::Uuid;

use super::artifacts::FakeService;
use super::common::meta;
use super::cycle_service::{Call, Cycle, Faults};
use super::{account_name, base_row, next_envelope_counter, next_to_apply, states, Founder, World};

const PDF: &[u8] = b"%PDF-1.4\nsynthetic receipt\n%%EOF\n";

/// The artifact service with a fault on one `put`, counted from 1.
struct Uploads<'a> {
    store: &'a FakeService,
    puts: Cell<usize>,
    fail_at: Cell<Option<usize>>,
    /// The object is stored and only its receipt is lost.
    stored: bool,
}

impl<'a> Uploads<'a> {
    fn honest(store: &'a FakeService) -> Self {
        Self {
            store,
            puts: Cell::new(0),
            fail_at: Cell::new(None),
            stored: false,
        }
    }

    fn failing(store: &'a FakeService, at: usize, stored: bool) -> Self {
        Self {
            fail_at: Cell::new(Some(at)),
            stored,
            ..Self::honest(store)
        }
    }
}

impl ArtifactTransport for Uploads<'_> {
    fn put(
        &self,
        vault_id: &[u8; 16],
        key_epoch: u64,
        artifact_id: &ArtifactId,
        container: &[u8],
    ) -> Result<ArtifactReceipt, TransportError> {
        self.puts.set(self.puts.get() + 1);
        if self.fail_at.get() == Some(self.puts.get()) {
            if self.stored {
                self.store
                    .put(vault_id, key_epoch, artifact_id, container)?;
            }
            return Err(TransportError::Unavailable);
        }
        self.store.put(vault_id, key_epoch, artifact_id, container)
    }

    fn get(
        &self,
        vault_id: &[u8; 16],
        key_epoch: u64,
        artifact_id: &ArtifactId,
    ) -> Result<Vec<u8>, TransportError> {
        self.store.get(vault_id, key_epoch, artifact_id)
    }

    fn status(
        &self,
        vault_id: &[u8; 16],
        key_epoch: u64,
        ids: &[ArtifactId],
    ) -> Result<Vec<ArtifactStatus>, TransportError> {
        self.store.status(vault_id, key_epoch, ids)
    }
}

/// The log, refusing to be pushed an envelope that names an object the service does not hold.
struct Referencing<'a> {
    cycle: &'a mut Cycle,
    store: &'a FakeService,
    named: Vec<ArtifactId>,
}

impl ClientLog for Referencing<'_> {
    fn push_batch_max(&self) -> usize {
        self.cycle.push_batch_max()
    }

    fn push(
        &mut self,
        base_seq: u64,
        approved: &[UploadApproved],
    ) -> Result<Vec<Accepted>, LogError> {
        for one in approved {
            let ids: Vec<ArtifactId> = one
                .artifact_manifest()
                .iter()
                .copied()
                .map(ArtifactId::from_derived)
                .collect();
            let header = parse_container(one.bytes()).unwrap().header;
            let held = self
                .store
                .status(&header.vault_id, header.key_epoch, &ids)
                .unwrap();
            assert!(
                held.iter().all(|status| status.present),
                "a reference before its object"
            );
            self.named.extend(ids);
        }
        self.cycle.push(base_seq, approved)
    }

    fn pull(&mut self, after_seq: u64) -> Result<Vec<PulledEntry>, LogError> {
        self.cycle.pull(after_seq)
    }
}

impl CycleService for Referencing<'_> {
    fn ack(&mut self, seq: u64) -> Result<(), LogError> {
        self.cycle.ack(seq)
    }

    fn take_stop(&mut self) -> Option<ServiceStop> {
        self.cycle.take_stop()
    }
}

/// One step of the founder's cycle over `transport`, with the artifacts its envelopes name.
fn send(
    world: &mut World,
    transport: &dyn ArtifactTransport,
) -> (Result<Step, Stop>, Vec<ArtifactId>) {
    let dir = tempfile::tempdir().unwrap();
    let mut service = Referencing {
        cycle: &mut world.service,
        store: &world.founder.artifacts,
        named: Vec::new(),
    };
    let result = step_with(
        &world.founder.worker,
        &mut service,
        Some(transport),
        &world.a.device(),
        &world.founder.witness,
        &dir.path().join("a.scratch"),
        &|| true,
    );
    (result, service.named)
}

fn send_all(world: &mut World) -> Vec<ArtifactId> {
    let commands = states(&world.founder.worker).len();
    let head = world.service.log.head_seq();
    let dir = tempfile::tempdir().unwrap();
    let mut service = Referencing {
        cycle: &mut world.service,
        store: &world.founder.artifacts,
        named: Vec::new(),
    };
    let result = step_with(
        &world.founder.worker,
        &mut service,
        Some(&world.founder.artifacts),
        &world.a.device(),
        &world.founder.witness,
        &dir.path().join("a.scratch"),
        &|| true,
    );
    let named = service.named;
    assert!(
        matches!(&result, Ok(Step::Confirmed(c)) if c.len() == commands),
        "{result:?}"
    );
    assert_eq!(world.service.log.head_seq(), head + commands as u64);
    named
}

/// The second device takes in the log and goes on in a copy of what was prepared.
fn follow(world: &mut World) {
    match receive(world) {
        Ok(Step::Swap(prepared)) => world.continue_on_copy(&prepared.inputs),
        other => panic!("nothing was prepared: {other:?}"),
    }
}

fn receive(world: &mut World) -> Result<Step, Stop> {
    // A refused step leaves its scratch files behind: each gets a directory of its own.
    let dir = tempfile::tempdir().unwrap().keep();
    step_with(
        &world.worker,
        &mut world.service,
        Some(&world.founder.artifacts),
        &world.b.device(),
        &world.witness,
        &dir.join("b.scratch"),
        &|| true,
    )
}

fn count(worker: &DbWorker, table: &str) -> i64 {
    worker
        .read_connection()
        .unwrap()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn ids(worker: &DbWorker, sql: &str) -> Vec<Uuid> {
    let conn = worker.read_connection().unwrap();
    let mut statement = conn.prepare(sql).unwrap();
    statement
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn fingerprint() -> String {
    format!("sha256:{}", "ab".repeat(32))
}

/// A batch of the file with one record per row, as the importer leaves it before review.
fn upload(worker: &DbWorker, rows: &[(u32, i64)]) -> (SourceBatchId, Vec<SourceRecordId>) {
    let batch = SourceBatchId::new();
    worker
        .dispatch(
            meta(),
            WriteCommand::CreateSourceBatch {
                id: batch,
                source_type: "csv".to_owned(),
                source_name: Some("june.csv".to_owned()),
                file_fingerprint: Some(fingerprint()),
                parser_version: Some("1.0.0".to_owned()),
                connector_connection_id: None,
            },
        )
        .unwrap();
    let records = rows
        .iter()
        .map(|(n, _)| {
            let id = SourceRecordId::new();
            worker
                .dispatch(
                    meta(),
                    WriteCommand::AttachSourceRecord {
                        id,
                        batch_id: batch,
                        external_id: None,
                        source_hash: format!("sha256:row-{n}"),
                        normalized_json: "{}".to_owned(),
                        parse_confidence_bps: Some(10_000),
                    },
                )
                .unwrap();
            id
        })
        .collect();
    (batch, records)
}

/// [`upload`] with every row committed.
fn import(worker: &DbWorker, account: AccountId) {
    let rows = [(1_u32, -450_i64), (2, -900)];
    let (batch, _) = upload(worker, &rows);
    let parsed = ParsedBatch {
        source_format: "csv".to_owned(),
        accounts: vec![ParsedAccount {
            external_id: None,
            external_name: None,
            external_number_hash: None,
            proposed_subtype: None,
            currency: None,
        }],
        records: rows
            .iter()
            .map(|(n, minor)| ParsedRecord {
                external_id: None,
                source_hash: format!("sha256:row-{n}"),
                normalized_json: "{}".to_owned(),
                parse_confidence_bps: Some(10_000),
                transaction: Some(ParsedTransaction {
                    posted_date: NaiveDate::from_ymd_opt(2026, 6, *n).unwrap(),
                    transaction_date: None,
                    raw_date: "2026-06-01".to_owned(),
                    date_confidence_bps: 10_000,
                    amount: Money::new(*minor, Currency::Usd),
                    description: Some(format!("Shop {n}")),
                    category: None,
                    normalized_merchant: Some(format!("shop {n}")),
                    external_account: None,
                    txn_fingerprint: format!("fp-{n}"),
                }),
                balance: None,
            })
            .collect(),
        warnings: Vec::new(),
        skipped: Vec::new(),
    };
    let staged = worker
        .stage_parsed_batch(batch.as_uuid(), &parsed, account.as_uuid())
        .unwrap();
    for id in staged {
        let committed = worker
            .commit_staged(meta(), StagedTransactionId::from_uuid(id), false)
            .unwrap();
        assert!(matches!(committed, StagedDecision::Committed(_)));
    }
}

/// An import, a document linked to one of its rows, then a rename.
fn import_attach_rename(world: &World) -> AttachmentId {
    let founder = &world.founder;
    import(&founder.worker, founder.account);
    let transaction = ids(
        &founder.worker,
        "SELECT id FROM ledger_transactions ORDER BY id",
    )[0];
    let attachment = founder
        .worker
        .attach_document(
            PDF,
            Some("application/pdf"),
            Some("receipt.pdf"),
            "transaction",
            transaction,
        )
        .unwrap();
    super::rename(&founder.worker, founder.account, "Renamed");
    attachment
}

fn assert_received(world: &World, attachment: AttachmentId) {
    assert_eq!(count(&world.worker, "ledger_transactions"), 2);
    assert_eq!(count(&world.worker, "source_provenance_links"), 2);
    assert_eq!(count(&world.worker, "source_records"), 2);
    assert_eq!(count(&world.worker, "source_batches"), 1);
    assert_eq!(count(&world.worker, "attachments"), 1);
    assert_eq!(count(&world.worker, "attachment_links"), 1);
    assert_eq!(world.worker.read_attachment_bytes(attachment).unwrap(), PDF);
    assert_eq!(
        account_name(&world.worker, world.founder.account),
        "Renamed"
    );
}

fn assert_nothing_taken_in(world: &World) {
    assert_eq!(count(&world.worker, "ledger_transactions"), 0);
    assert_eq!(count(&world.worker, "attachments"), 0);
    assert_eq!(base_row(&world.worker).0, 0);
    assert_eq!(next_to_apply(&world.worker), 1);
}

#[test]
fn an_import_an_attachment_its_link_and_a_rename_arrive_and_stay_after_a_reopen() {
    let mut world = World::new();
    let attachment = import_attach_rename(&world);

    let named = send_all(&mut world);
    assert!(!named.is_empty(), "the envelopes named no artifact");

    // Without an artifact service the second device keeps refusing.
    assert_eq!(world.stop(), Stop::CannotSendYet);
    follow(&mut world);
    assert_received(&world, attachment);

    let mut world = world.reopen();
    assert!(matches!(receive(&mut world), Ok(Step::Idle { .. })));
    assert_received(&world, attachment);
}

#[test]
fn a_dropped_receipt_or_an_interrupted_upload_sends_nothing_and_the_retry_sends_all_in_order() {
    for (at, stored) in [(1, true), (1, false), (3, true), (3, false)] {
        let mut world = World::new();
        let attachment = import_attach_rename(&world);
        let before = states(&world.founder.worker);
        let counter = next_envelope_counter(&world.founder.worker);

        let store = std::mem::take(&mut world.founder.artifacts);
        let (result, _) = send(&mut world, &Uploads::failing(&store, at, stored));
        assert_eq!(
            result.unwrap_err(),
            Stop::Waiting { retry_after: None },
            "put {at}, stored {stored}"
        );
        world.founder.artifacts = store;
        assert!(!world.service.calls.contains(&Call::Push));
        assert_eq!(states(&world.founder.worker), before);
        assert_eq!(next_envelope_counter(&world.founder.worker), counter);

        send_all(&mut world);
        follow(&mut world);
        assert_received(&world, attachment);
    }
}

#[test]
fn an_omitted_or_corrupt_object_stops_the_receiver_until_it_is_served_again() {
    for corrupt in [false, true] {
        let mut world = World::new();
        let attachment = import_attach_rename(&world);
        let named = send_all(&mut world);
        let vault_id = world.founder.vault_id();
        // The last object named is the attachment's: the batch is named before it.
        let id = *named.last().unwrap();
        let bytes = world.founder.artifacts.get(&vault_id, 1, &id).unwrap();
        if corrupt {
            world.founder.artifacts.corrupt(1, &id);
        } else {
            world.founder.artifacts.lose(1, &id);
        }

        assert_eq!(
            receive(&mut world).unwrap_err(),
            Stop::Waiting { retry_after: None }
        );
        assert_nothing_taken_in(&world);

        world.founder.artifacts.serve(1, &id, bytes);
        follow(&mut world);
        assert_received(&world, attachment);
    }
}

#[test]
fn a_lost_push_reply_resends_the_same_bytes_and_restores_a_missing_object_first() {
    let mut world = World::new();
    let attachment = import_attach_rename(&world);
    let commands = states(&world.founder.worker).len();

    world.service.faults.lose_answer = true;
    let store = std::mem::take(&mut world.founder.artifacts);
    let (result, named) = send(&mut world, &Uploads::honest(&store));
    world.founder.artifacts = store;
    assert_eq!(result.unwrap_err(), Stop::Waiting { retry_after: None });
    world.founder.artifacts.lose(1, named.last().unwrap());

    world.service.faults = Faults::default();
    let store = std::mem::take(&mut world.founder.artifacts);
    let (result, _) = send(&mut world, &Uploads::honest(&store));
    world.founder.artifacts = store;
    assert!(
        matches!(&result, Ok(Step::Confirmed(c)) if c.len() == commands),
        "{result:?}"
    );
    assert_eq!(world.service.log.head_seq(), commands as u64);
    let [first, second] = world.service.pushed.as_slice() else {
        panic!("two pushes, got {}", world.service.pushed.len());
    };
    assert!(first == second, "the retry sealed again");

    follow(&mut world);
    assert_received(&world, attachment);
}

#[test]
fn a_stale_attachment_is_replayed_on_the_import_that_arrived_first_and_then_sent() {
    let mut world = World::new();
    import(&world.founder.worker, world.founder.account);
    send_all(&mut world);
    let attachment = world
        .worker
        .import_attachment(PDF, Some("application/pdf"), Some("receipt.pdf"))
        .unwrap();

    follow(&mut world);
    assert_eq!(count(&world.worker, "ledger_transactions"), 2);
    assert_eq!(world.worker.read_attachment_bytes(attachment).unwrap(), PDF);
    assert_eq!(states(&world.worker).len(), 1);

    let Ok(Step::Confirmed(confirmed)) = receive(&mut world) else {
        panic!("the replayed attachment was not sent");
    };
    assert_eq!(confirmed.len(), 1);
    assert_eq!(world.worker.read_attachment_bytes(attachment).unwrap(), PDF);
}

#[test]
fn a_claimed_upload_carries_its_batch_to_the_second_device() {
    let mut world = World::new();
    let founder = &world.founder;
    import(&founder.worker, founder.account);
    for transaction in ids(&founder.worker, "SELECT id FROM ledger_transactions") {
        founder
            .worker
            .dispatch(
                meta(),
                WriteCommand::VoidTransaction {
                    transaction_id: TransactionId::from_uuid(transaction),
                },
            )
            .unwrap();
    }
    founder
        .worker
        .dispatch(
            meta(),
            WriteCommand::RaiseRestoreQuestion {
                file_fingerprint: fingerprint(),
            },
        )
        .unwrap();
    let question = founder.worker.restore_questions().unwrap().remove(0);
    let (_, records) = upload(&founder.worker, &[(1, -450)]);
    founder
        .worker
        .dispatch(
            meta(),
            WriteCommand::ClaimImportAnyway {
                question_id: question.question_id,
                generation: question.generation,
                source_record_id: records[0],
            },
        )
        .unwrap();

    let named = send_all(&mut world);
    assert_eq!(named.len(), 3, "two commits and the claim");
    follow(&mut world);
    assert_eq!(count(&world.worker, "source_records"), 3);
    let claimed = "SELECT claimed_source_batch_id FROM import_dispositions
                    WHERE kind = 'restore_question'";
    assert_eq!(
        ids(&world.worker, claimed),
        ids(&world.founder.worker, claimed)
    );
}

#[test]
fn an_import_taken_in_the_genesis_gap_is_sent_and_arrives() {
    let mut world = World::with_founder(Founder::armed_around(Vec::new(), |worker, account| {
        import(worker, account);
    }));
    let named = send_all(&mut world);
    assert!(!named.is_empty());
    follow(&mut world);
    assert_eq!(count(&world.worker, "ledger_transactions"), 2);
    assert_eq!(count(&world.worker, "source_provenance_links"), 2);
}
