//! An import and an attachment through the same cycle step (`personal-cfo-elciw`), over the
//! in-memory log and the in-memory artifact service. Synthetic data only.

use std::cell::Cell;

use chrono::NaiveDate;
use core_ledger::{
    AccountId, AttachmentId, SourceBatchId, SourceRecordId, StagedTransactionId, TransactionId,
};
use core_money::{Currency, Money};
use db_worker::sync_loop::{historical_step as step_with, CycleService, ServiceStop, Step, Stop};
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

fn historical_world() -> World {
    let mut world = World::new();
    world.public_sender = false;
    world
}

/// The artifact service with a fault on one `put`, counted from 1.
struct Uploads<'a> {
    store: &'a FakeService,
    puts: Cell<usize>,
    reads: Cell<usize>,
    foreign_receipt: bool,
    fail_at: Cell<Option<usize>>,
    /// The object is stored and only its receipt is lost.
    stored: bool,
}

impl<'a> Uploads<'a> {
    fn honest(store: &'a FakeService) -> Self {
        Self {
            store,
            puts: Cell::new(0),
            reads: Cell::new(0),
            foreign_receipt: false,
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
        self.reads.set(self.reads.get() + 1);
        self.store.get(vault_id, key_epoch, artifact_id)
    }

    fn status(
        &self,
        vault_id: &[u8; 16],
        key_epoch: u64,
        ids: &[ArtifactId],
    ) -> Result<Vec<ArtifactStatus>, TransportError> {
        self.reads.set(self.reads.get() + 1);
        let mut answers = self.store.status(vault_id, key_epoch, ids)?;
        if self.foreign_receipt {
            answers[0].receipt.as_mut().unwrap().vault_id[0] ^= 1;
        }
        Ok(answers)
    }
}

/// The log, refusing to be pushed an envelope that names an object the service does not hold.
struct Referencing<'a> {
    cycle: &'a mut Cycle,
    worker: &'a DbWorker,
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
        let head = self.cycle.log.head_seq();
        let conn = self.worker.read_connection().unwrap();
        let mut references = Vec::new();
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
            for status in held {
                let hash: Vec<u8> = conn
                    .query_row(
                        "SELECT ciphertext_sha256 FROM sync_artifacts
                     WHERE key_epoch = ?1 AND sync_artifact_id = ?2 AND receipt_at IS NOT NULL",
                        rusqlite::params![
                            i64::try_from(header.key_epoch).unwrap(),
                            status.artifact_id.as_bytes().as_slice()
                        ],
                        |r| r.get(0),
                    )
                    .expect("a reference before its durable receipt");
                assert_eq!(
                    hash.as_slice(),
                    status.receipt.unwrap().ciphertext_sha256.as_slice()
                );
                if head == 0 {
                    assert!(!status.pinned, "pin before acceptance");
                }
            }
            self.named.extend_from_slice(&ids);
            references.push((header.vault_id, header.key_epoch, ids));
        }
        let result = self.cycle.push(base_seq, approved);
        // Acceptance pins the objects even if the reply never arrives. An exact retry
        // must find those pins already in place, without advancing the head again.
        let advanced = self.cycle.log.head_seq() > head;
        for (vault, epoch, ids) in references {
            if advanced {
                for id in &ids {
                    self.store.pin(vault, epoch, id);
                }
            }
            if advanced || result.is_ok() {
                assert!(self
                    .store
                    .status(&vault, epoch, &ids)
                    .unwrap()
                    .iter()
                    .all(|s| s.pinned));
            }
        }
        result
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

/// One step on a single store, optionally interrupting a put or dropping its receipt.
fn send(world: &mut World, fault: Option<(usize, bool)>) -> (Result<Step, Stop>, Vec<ArtifactId>) {
    let dir = tempfile::tempdir().unwrap();
    let store = &world.founder.artifacts;
    let transport = match fault {
        Some((at, stored)) => Uploads::failing(store, at, stored),
        None => Uploads::honest(store),
    };
    let mut service = Referencing {
        cycle: &mut world.service,
        worker: &world.founder.worker,
        store,
        named: Vec::new(),
    };
    let run = if world.public_sender {
        db_worker::sync_loop::step_with
    } else {
        step_with
    };
    let result = run(
        &world.founder.worker,
        &mut service,
        Some(&transport),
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
    let (result, named) = send(world, None);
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
    let run = if world.public_sender {
        db_worker::sync_loop::step_with
    } else {
        step_with
    };
    run(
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

#[path = "import_admission.rs"]
mod import_admission;

fn create_batch(batch: SourceBatchId) -> WriteCommand {
    WriteCommand::CreateSourceBatch {
        id: batch,
        source_type: "csv".to_owned(),
        source_name: Some("june.csv".to_owned()),
        file_fingerprint: Some(fingerprint()),
        parser_version: Some("1.0.0".to_owned()),
        connector_connection_id: None,
    }
}

// Decision 79: exercise historical transport, not publication authority. Return
// these import fixtures to the normal sender when publication lands.
fn upload(worker: &DbWorker, rows: &[(u32, i64)]) -> (SourceBatchId, Vec<SourceRecordId>) {
    use rusqlite::OptionalExtension;
    let batch = SourceBatchId::new();
    let base = worker
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT base_seq FROM sync_base WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    let original = meta();
    let command = original.command_id;
    worker
        .dispatch_rebase_step(
            original,
            &create_batch(batch),
            crate::rebase::StepContext {
                applied_base_seq: base,
                rebased_from: None,
                record_outbox: base.is_some(),
            },
        )
        .unwrap();
    assert_eq!(
        states(worker).contains(&(command, "Pending".to_owned())),
        base.is_some()
    );
    assert_eq!(count(worker, "private_imports"), 0);
    assert_eq!(count(worker, "private_import_members"), 0);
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

fn finish_batch(worker: &DbWorker, batch_id: SourceBatchId) {
    let (total, committed, flagged) = worker.staged_commit_tally(batch_id.as_uuid()).unwrap();
    worker
        .dispatch(
            meta(),
            WriteCommand::UpdateBatchState {
                batch_id,
                status: "committed".to_owned(),
                staged_count: i64::from(total),
                committed_count: i64::from(committed),
                skipped_count: i64::from(flagged),
            },
        )
        .unwrap();
}

/// [`upload`] with every row committed.
fn import(worker: &DbWorker, account: AccountId) {
    let rows = [(1_u32, -450_i64), (2, -900)];
    let (batch, _) = upload(worker, &rows);
    let parsed = parsed_rows(&rows);
    let staged = worker
        .stage_parsed_batch(batch.as_uuid(), &parsed, account.as_uuid())
        .unwrap();
    for id in staged {
        let committed = worker
            .commit_staged(meta(), StagedTransactionId::from_uuid(id), false)
            .unwrap();
        assert!(matches!(committed, StagedDecision::Committed(_)));
    }
    finish_batch(worker, batch);
}

fn parsed_rows(rows: &[(u32, i64)]) -> ParsedBatch {
    ParsedBatch {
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

fn snapshot(worker: &DbWorker, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
    super::all_rows(&worker.read_connection().unwrap(), sql)
}

fn assert_received(world: &World, attachment: AttachmentId) {
    assert_eq!(count(&world.worker, "ledger_transactions"), 2);
    assert_eq!(count(&world.worker, "source_provenance_links"), 2);
    assert_eq!(count(&world.worker, "source_records"), 2);
    assert_eq!(count(&world.worker, "source_batches"), 1);
    assert_eq!(count(&world.worker, "attachments"), 1);
    assert_eq!(count(&world.worker, "attachment_links"), 1);
    for sql in [
        "SELECT entity_type, entity_id, source_record_id, relationship FROM source_provenance_links ORDER BY 1,2,3,4",
        "SELECT attachment_id, entity_kind, entity_id FROM attachment_links ORDER BY 1,2,3",
    ] {
        assert_eq!(snapshot(&world.worker, sql), snapshot(&world.founder.worker, sql));
    }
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
    let mut world = historical_world();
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
fn another_vaults_device_key_or_chain_cannot_publish_even_the_first_object() {
    let mut world = historical_world();
    let other = World::new();
    assert_ne!(world.founder.vault_id(), other.founder.vault_id());
    let attachment = import_attach_rename(&world);
    let worker = &world.founder.worker;
    let before = super::outbox(worker);
    let counter = next_envelope_counter(worker);
    let mappings = "SELECT * FROM sync_artifacts ORDER BY key_epoch, sync_artifact_id";
    let saved = snapshot(worker, mappings);
    let transport = Uploads::honest(&world.founder.artifacts);
    let dir = tempfile::tempdir().unwrap();
    for device in [
        other.a.device(),
        db_worker::sync_push::PushDevice {
            chain: &other.a.chain,
            ..world.a.device()
        },
        db_worker::sync_push::PushDevice {
            epoch_key: &other.a.key,
            ..world.a.device()
        },
        db_worker::sync_push::PushDevice {
            keys: &other.a.keys,
            ..world.a.device()
        },
        db_worker::sync_push::PushDevice {
            tag_secret: &other.a.secret,
            ..world.a.device()
        },
    ] {
        let result = step_with(
            worker,
            &mut world.service,
            Some(&transport),
            &device,
            &world.founder.witness,
            &dir.path().join("wrong.scratch"),
            &|| true,
        );
        assert_eq!(result.unwrap_err(), Stop::LocalFault);
        assert_eq!(transport.puts.get(), 0);
        assert_eq!(transport.reads.get(), 0);
        assert!(world.service.calls.is_empty());
        assert_eq!(snapshot(worker, mappings), saved);
        assert_eq!(next_envelope_counter(worker), counter);
        assert_eq!(super::outbox(worker), before);
    }
    send_all(&mut world);
    let calls = world.service.calls.len();
    let wrong_tag = db_worker::sync_push::PushDevice {
        tag_secret: &other.b.secret,
        ..world.b.device()
    };
    let result = step_with(
        &world.worker,
        &mut world.service,
        Some(&world.founder.artifacts),
        &wrong_tag,
        &world.witness,
        &dir.path().join("wrong-follow.scratch"),
        &|| true,
    );
    assert_eq!(result.unwrap_err(), Stop::LocalFault);
    assert_eq!(world.service.calls.len(), calls);
    assert_nothing_taken_in(&world);
    follow(&mut world);
    assert_received(&world, attachment);
}

fn commit_row(founder: &Founder, batch: SourceBatchId, row: (u32, i64)) {
    let staged = founder
        .worker
        .stage_parsed_batch(
            batch.as_uuid(),
            &parsed_rows(&[row]),
            founder.account.as_uuid(),
        )
        .unwrap();
    assert_eq!(staged.len(), 1);
    let decision = founder
        .worker
        .commit_staged(meta(), StagedTransactionId::from_uuid(staged[0]), false)
        .unwrap();
    assert!(matches!(decision, StagedDecision::Committed(_)));
}

#[test]
fn parsing_blocks_the_whole_run_before_publication_until_the_import_finishes() {
    let mut world = historical_world();
    let worker = &world.founder.worker;
    worker.import_attachment(PDF, None, None).unwrap();
    let (batch, _) = upload(worker, &[]);
    commit_row(&world.founder, batch, (1, -450));
    let before = super::outbox(worker);
    let counter = next_envelope_counter(worker);
    let mappings = "SELECT * FROM sync_artifacts ORDER BY key_epoch, sync_artifact_id";
    let saved = snapshot(worker, mappings);
    let puts = world.founder.artifacts.put_epochs.borrow().len();
    assert_eq!(send(&mut world, None).0.unwrap_err(), Stop::LocalFault);
    assert_eq!(world.founder.artifacts.put_epochs.borrow().len(), puts);
    assert!(world.service.calls.is_empty());
    let worker = &world.founder.worker;
    assert_eq!(snapshot(worker, mappings), saved);
    assert_eq!(next_envelope_counter(worker), counter);
    assert_eq!(super::outbox(worker), before);
    finish_batch(worker, batch);
    assert_eq!(send_all(&mut world).len(), 2);
    follow(&mut world);
    assert_eq!(count(&world.worker, "source_provenance_links"), 1);
}

#[test]
fn appending_a_record_to_a_live_batch_cannot_send_it_or_the_command_behind_it() {
    let mut world = historical_world();
    let (batch, _) = upload(&world.founder.worker, &[(1, -450)]);
    commit_row(&world.founder, batch, (1, -450));
    finish_batch(&world.founder.worker, batch);
    let named = send_all(&mut world);
    assert!(!named.is_empty());
    commit_row(&world.founder, batch, (2, -900));
    super::rename(&world.founder.worker, world.founder.account, "Later");
    let worker = &world.founder.worker;
    assert_eq!(count(worker, "source_records"), 2);
    let before = super::outbox(worker);
    assert!(before.len() >= 2);
    let counter = next_envelope_counter(worker);
    let pushes = world.service.pushed.len();
    let puts = world.founder.artifacts.put_epochs.borrow().len();
    for _ in 0..2 {
        let gets = world.founder.artifacts.gets.get();
        assert_eq!(send(&mut world, None).0.unwrap_err(), Stop::LocalFault);
        assert!(world.founder.artifacts.gets.get() > gets);
        assert_eq!(world.service.pushed.len(), pushes);
        assert_eq!(world.founder.artifacts.put_epochs.borrow().len(), puts);
        assert_eq!(next_envelope_counter(&world.founder.worker), counter);
        assert_eq!(super::outbox(&world.founder.worker), before);
        assert_eq!(count(&world.founder.worker, "source_provenance_links"), 2);
    }
    // Losing the object is not permission to replace it with the enlarged batch.
    world
        .founder
        .artifacts
        .lose_in(world.founder.vault_id(), 1, &named[0]);
    assert_eq!(send(&mut world, None).0.unwrap_err(), Stop::LocalFault);
    assert_eq!(world.service.pushed.len(), pushes);
    assert_eq!(world.founder.artifacts.put_epochs.borrow().len(), puts);
    assert_eq!(next_envelope_counter(&world.founder.worker), counter);
    assert_eq!(super::outbox(&world.founder.worker), before);
}

#[test]
fn a_later_commit_can_reference_a_record_in_the_original_parts_only_after_verification() {
    let mut world = historical_world();
    let (batch, _) = upload(&world.founder.worker, &[(1, -450), (2, -900)]);
    commit_row(&world.founder, batch, (1, -450));
    finish_batch(&world.founder.worker, batch);
    let named = send_all(&mut world);
    assert!(!named.is_empty());
    commit_row(&world.founder, batch, (2, -900));
    let before = super::outbox(&world.founder.worker);
    let counter = next_envelope_counter(&world.founder.worker);
    let pushes = world.service.pushed.len();
    let vault = world.founder.vault_id();
    let bytes = world.founder.artifacts.get(&vault, 1, &named[0]).unwrap();
    world.founder.artifacts.corrupt_in(vault, 1, &named[0]);
    assert_eq!(
        send(&mut world, None).0.unwrap_err(),
        Stop::Waiting { retry_after: None }
    );
    assert_eq!(world.service.pushed.len(), pushes);
    assert_eq!(super::outbox(&world.founder.worker), before);
    assert_eq!(next_envelope_counter(&world.founder.worker), counter);
    world.founder.artifacts.serve_in(vault, 1, &named[0], bytes);
    assert_eq!(send_all(&mut world), named);
    follow(&mut world);
    let links = "SELECT entity_id, source_record_id FROM source_provenance_links ORDER BY 1,2";
    assert_eq!(count(&world.worker, "source_provenance_links"), 2);
    assert_eq!(
        snapshot(&world.worker, links),
        snapshot(&world.founder.worker, links)
    );
}

#[test]
fn a_peer_cannot_replace_a_missing_part_with_a_new_local_address() {
    let mut world = historical_world();
    let (batch, _) = upload(&world.founder.worker, &[(1, -450), (2, -900)]);
    commit_row(&world.founder, batch, (1, -450));
    finish_batch(&world.founder.worker, batch);
    let named = send_all(&mut world);
    follow(&mut world);
    // Row ordinals count what this device has staged, not the file's rows. Row 1 stays
    // uncommitted here so that row 2 takes its own ordinal, and so its own identity.
    let prefix = world
        .worker
        .stage_parsed_batch(
            batch.as_uuid(),
            &parsed_rows(&[(1, -450)]),
            world.founder.account.as_uuid(),
        )
        .unwrap();
    assert_eq!(prefix.len(), 1);
    let staged = world
        .worker
        .stage_parsed_batch(
            batch.as_uuid(),
            &parsed_rows(&[(2, -900)]),
            world.founder.account.as_uuid(),
        )
        .unwrap();
    assert_eq!(staged.len(), 1);
    let decision = world
        .worker
        .commit_staged(meta(), StagedTransactionId::from_uuid(staged[0]), false)
        .unwrap();
    assert!(matches!(decision, StagedDecision::Committed(_)));
    let vault = world.founder.vault_id();
    let store = &world.founder.artifacts;
    let bytes = store.get(&vault, 1, &named[0]).unwrap();
    store.lose_in(vault, 1, &named[0]);
    let puts = store.put_epochs.borrow().len();
    let before = super::outbox(&world.worker);
    let counter = next_envelope_counter(&world.worker);
    let pushes = world.service.pushed.len();
    assert_eq!(
        receive(&mut world).unwrap_err(),
        Stop::Waiting { retry_after: None }
    );
    assert_eq!(world.service.pushed.len(), pushes);
    assert_eq!(world.founder.artifacts.put_epochs.borrow().len(), puts);
    assert_eq!(next_envelope_counter(&world.worker), counter);
    assert_eq!(super::outbox(&world.worker), before);
    world.founder.artifacts.serve_in(vault, 1, &named[0], bytes);
    assert!(matches!(receive(&mut world), Ok(Step::Confirmed(_))));
    assert_eq!(world.founder.artifacts.put_epochs.borrow().len(), puts);
}

#[test]
fn a_pending_reference_restores_the_original_part_then_fetches_it_again() {
    let mut world = historical_world();
    let (batch, _) = upload(&world.founder.worker, &[(1, -450), (2, -900)]);
    commit_row(&world.founder, batch, (1, -450));
    finish_batch(&world.founder.worker, batch);
    let named = send_all(&mut world);
    commit_row(&world.founder, batch, (2, -900));
    let vault = world.founder.vault_id();
    let store = &world.founder.artifacts;
    let original = store.get(&vault, 1, &named[0]).unwrap();
    store.lose_in(vault, 1, &named[0]);
    assert!(matches!(
        store.get(&vault, 1, &named[0]),
        Err(TransportError::NotFound)
    ));
    let puts = store.put_epochs.borrow().len();
    let gets = store.gets.get();
    assert_eq!(send_all(&mut world), named);
    let store = &world.founder.artifacts;
    assert!(store.gets.get() >= gets + 2);
    assert_eq!(store.put_epochs.borrow().len(), puts + 1);
    assert_eq!(store.get(&vault, 1, &named[0]).unwrap(), original);
    follow(&mut world);
    assert_eq!(count(&world.worker, "source_provenance_links"), 2);
}

#[test]
fn a_dropped_receipt_or_an_interrupted_upload_sends_nothing_and_the_retry_sends_all_in_order() {
    for (at, stored) in [(1, true), (1, false), (3, true), (3, false)] {
        let mut world = historical_world();
        let attachment = import_attach_rename(&world);
        let before = states(&world.founder.worker);
        let counter = next_envelope_counter(&world.founder.worker);

        let (result, _) = send(&mut world, Some((at, stored)));
        assert_eq!(
            result.unwrap_err(),
            Stop::Waiting { retry_after: None },
            "put {at}, stored {stored}"
        );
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
        let mut world = historical_world();
        let attachment = import_attach_rename(&world);
        let named = send_all(&mut world);
        let vault_id = world.founder.vault_id();
        // The last object named is the attachment's: the batch is named before it.
        let id = *named.last().unwrap();
        let bytes = world.founder.artifacts.get(&vault_id, 1, &id).unwrap();
        if corrupt {
            world.founder.artifacts.corrupt_in(vault_id, 1, &id);
            assert_ne!(
                world.founder.artifacts.get(&vault_id, 1, &id).unwrap(),
                bytes
            );
        } else {
            world.founder.artifacts.lose_in(vault_id, 1, &id);
            assert!(matches!(
                world.founder.artifacts.get(&vault_id, 1, &id),
                Err(TransportError::NotFound)
            ));
        }

        assert_eq!(
            receive(&mut world).unwrap_err(),
            Stop::Waiting { retry_after: None }
        );
        assert_nothing_taken_in(&world);

        world.founder.artifacts.serve_in(vault_id, 1, &id, bytes);
        follow(&mut world);
        assert_received(&world, attachment);
    }
}

#[test]
fn a_failed_tail_and_retry_leave_a_differing_local_import_intact() {
    use sync_core::artifact::LogicalBinding;
    use sync_core::artifact_closure::LiveClosure;

    let mut world = historical_world();
    import_attach_rename(&world);
    let named = send_all(&mut world);
    let vault = world.founder.vault_id();
    let store = &world.founder.artifacts;
    // Start with the very same batch and record ids, but different local data.
    let receipt = store
        .status(&vault, 1, &named[..1])
        .unwrap()
        .remove(0)
        .receipt
        .unwrap();
    let opened = vault_crypto::sync_artifact_flow::fetch(
        store,
        &world.b.key,
        &named[0],
        &receipt.ciphertext_sha256,
    )
    .unwrap();
    let plain = opened.plaintext();
    let LogicalBinding::BatchPart {
        batch_id,
        part_index,
        part_count,
    } = plain.binding().unwrap()
    else {
        panic!("expected the import before the attachment");
    };
    let mut batch =
        sync_core::source_batch::join(&batch_id, &[(part_index, part_count, plain.blob)]).unwrap();
    batch.records[0].normalized_json = r#"{"local":true}"#.to_owned();
    world
        .worker
        .materialize_batch(1, &[], &batch, &LiveClosure::new())
        .unwrap();
    let staged = world
        .worker
        .stage_parsed_batch(
            Uuid::from_bytes(batch_id),
            &parsed_rows(&[(1, -450), (2, -900)]),
            world.founder.account.as_uuid(),
        )
        .unwrap();
    assert_eq!(staged.len(), 2);
    let local = |worker: &DbWorker| {
        [
            snapshot(worker, "SELECT * FROM source_batches ORDER BY id"),
            snapshot(worker, "SELECT * FROM source_records ORDER BY id"),
            snapshot(worker, "SELECT * FROM staged_accounts ORDER BY id"),
            snapshot(worker, "SELECT * FROM staged_transactions ORDER BY id"),
        ]
    };
    let before = local(&world.worker);
    let attachment = named.last().unwrap();
    store.lose_in(vault, 1, attachment);
    assert!(matches!(
        store.get(&vault, 1, attachment),
        Err(TransportError::NotFound)
    ));
    for _ in 0..2 {
        let gets = world.founder.artifacts.gets.get();
        assert_eq!(receive(&mut world).unwrap_err(), Stop::LocalFault);
        assert!(
            world.founder.artifacts.gets.get() > gets,
            "must reach the conflicting batch"
        );
        assert_nothing_taken_in(&world);
        assert_eq!(local(&world.worker), before);
        assert!(world.worker.sync_notices().unwrap().is_empty());
    }
}

#[test]
fn a_lost_push_reply_resends_the_same_bytes_and_restores_a_missing_object_first() {
    let mut world = historical_world();
    let attachment = import_attach_rename(&world);
    let commands = states(&world.founder.worker).len();

    world.service.faults.lose_answer = true;
    let (result, named) = send(&mut world, None);
    assert_eq!(result.unwrap_err(), Stop::Waiting { retry_after: None });
    let vault = world.founder.vault_id();
    let id = named.last().unwrap();
    let store = &world.founder.artifacts;
    let original = store.get(&vault, 1, id).unwrap();
    let puts = store.put_epochs.borrow().len();
    assert!(store
        .status(&vault, 1, &named)
        .unwrap()
        .iter()
        .all(|s| s.pinned));
    store.lose_in(vault, 1, id);
    assert!(matches!(
        store.get(&vault, 1, id),
        Err(TransportError::NotFound)
    ));

    world.service.faults = Faults::default();
    let saved = super::outbox(&world.founder.worker);
    let dir = tempfile::tempdir().unwrap();
    let refused = step_with(
        &world.founder.worker,
        &mut world.service,
        None,
        &world.a.device(),
        &world.founder.witness,
        &dir.path().join("a.scratch"),
        &|| true,
    );
    assert_eq!(refused.unwrap_err(), Stop::CannotSendYet);
    assert_eq!(world.service.pushed.len(), 1);
    assert_eq!(super::outbox(&world.founder.worker), saved);
    assert_eq!(store.put_epochs.borrow().len(), puts);
    // A matching hash in a receipt for a different vault isn't proof of presence.
    let foreign = Uploads {
        foreign_receipt: true,
        ..Uploads::honest(store)
    };
    let refused = step_with(
        &world.founder.worker,
        &mut world.service,
        Some(&foreign),
        &world.a.device(),
        &world.founder.witness,
        &dir.path().join("a.scratch"),
        &|| true,
    );
    assert_eq!(refused.unwrap_err(), Stop::Waiting { retry_after: None });
    assert!(foreign.reads.get() > 0);
    assert_eq!(foreign.puts.get(), 0);
    assert_eq!(world.service.pushed.len(), 1);
    assert_eq!(super::outbox(&world.founder.worker), saved);
    let (result, resent) = send(&mut world, None);
    assert_eq!(resent, named);
    assert_eq!(world.founder.artifacts.put_epochs.borrow().len(), puts + 1);
    assert_eq!(
        world.founder.artifacts.get(&vault, 1, id).unwrap(),
        original
    );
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
fn a_gap_precedes_probes_and_artifact_reads_on_follow_and_rebase() {
    for stale in [false, true] {
        let mut world = World::new();
        super::rename(&world.founder.worker, world.founder.account, "A");
        let id = world
            .founder
            .worker
            .import_attachment(PDF, Some("application/pdf"), None)
            .unwrap();
        let named = send_all(&mut world);
        assert_eq!(world.service.log.head_seq(), 2);
        if stale {
            world.rename("B");
        }
        let vault = world.founder.vault_id();
        let bytes = world.founder.artifacts.get(&vault, 1, &named[0]).unwrap();
        world.service.faults.omit = Some(1);
        let mappings = "SELECT * FROM sync_artifacts ORDER BY key_epoch, sync_artifact_id";
        let saved = snapshot(&world.worker, mappings);
        let initial = std::fs::read_dir(world.worker.blobs_dir()).map_or(0, Iterator::count);
        for missing in [false, true] {
            if missing {
                world.founder.artifacts.lose_in(vault, 1, &named[0]);
            }
            let gets = world.founder.artifacts.gets.get();
            world.service.calls.clear();
            assert_eq!(
                receive(&mut world).unwrap_err(),
                Stop::Halted(super::Evidence::BadAnswer)
            );
            assert_eq!(world.service.calls.last(), Some(&Call::Pull(0)));
            assert_eq!(world.founder.artifacts.gets.get(), gets);
            assert_eq!(snapshot(&world.worker, mappings), saved);
            assert_eq!(
                std::fs::read_dir(world.worker.blobs_dir()).map_or(0, Iterator::count),
                initial
            );
            assert_nothing_taken_in(&world);
        }
        world.service.faults = Faults::default();
        world.founder.artifacts.serve_in(vault, 1, &named[0], bytes);
        follow(&mut world);
        assert_eq!(world.worker.read_attachment_bytes(id).unwrap(), PDF);
    }
}

#[test]
fn a_stale_staging_only_record_replays_in_the_trial_and_survives_resend_and_reopen() {
    for behind_approved in [false, true] {
        stale_staged_import(behind_approved);
    }
}

fn stale_staged_import(behind_approved: bool) {
    let mut world = historical_world();
    if behind_approved {
        // A refusal before acceptance leaves an Approved prefix. The new
        // import behind it will still be Pending at replay time.
        world
            .worker
            .import_attachment(PDF, Some("application/pdf"), None)
            .unwrap();
        world.service.faults.push = Some(ServiceStop::Waiting { retry_after: None });
        assert_eq!(
            receive(&mut world).unwrap_err(),
            Stop::Waiting { retry_after: None }
        );
        world.service.faults = Faults::default();
        assert_eq!(states(&world.worker)[0].1, "Approved");
    }
    let (batch, _) = upload(&world.worker, &[]);
    let staged = world
        .worker
        .stage_parsed_batch(
            batch.as_uuid(),
            &parsed_rows(&[(1, -450)]),
            world.founder.account.as_uuid(),
        )
        .unwrap();
    assert_eq!(staged.len(), 1);
    let decision = world
        .worker
        .commit_staged(meta(), StagedTransactionId::from_uuid(staged[0]), false)
        .unwrap();
    assert!(matches!(decision, StagedDecision::Committed(_)));
    finish_batch(&world.worker, batch);
    let commands = states(&world.worker).len();
    let links = "SELECT entity_type, entity_id, source_record_id, relationship FROM source_provenance_links";
    let expected = snapshot(&world.worker, links);
    assert_eq!(expected.len(), 1);
    let records = "SELECT * FROM source_records";
    let source = snapshot(&world.worker, records);
    world.founder_pushes(&["Remote"]);
    let Ok(Step::Swap(prepared)) = receive(&mut world) else {
        panic!("stale import did not rebase")
    };
    let inspect = tempfile::tempdir().unwrap();
    let copy = inspect.path().join("accepted.db");
    std::fs::copy(&prepared.inputs.new_base_path, &copy).unwrap();
    let base = DbWorker::open_with_raw_key(&copy, super::copy_dek(&world.dek)).unwrap();
    assert_eq!(count(&base, "source_records"), 0);
    drop(base);
    world.worker.begin_swap(&prepared.captured).unwrap();
    world.continue_on_copy(&prepared.inputs);
    assert_eq!(account_name(&world.worker, world.founder.account), "Remote");
    assert_eq!(snapshot(&world.worker, links), expected);
    assert_eq!(snapshot(&world.worker, records), source);
    assert_eq!(states(&world.worker).len(), commands);
    let Ok(Step::Confirmed(sent)) = receive(&mut world) else {
        panic!("import was not resent")
    };
    assert_eq!(sent.len(), commands);
    let world = world.reopen();
    assert!(states(&world.worker).is_empty());
    assert_eq!(snapshot(&world.worker, links), expected);
    assert_eq!(snapshot(&world.worker, records), source);
}

// Empty-parent sends here are internal compatibility fixtures only. They
// do not decide when a host may first disclose an import to a peer.
fn parent(world: &mut World, inherited: bool) -> SourceBatchId {
    if inherited {
        let (batch, _) = upload(&world.founder.worker, &[]);
        assert!(send_all(world).is_empty());
        follow(world);
        batch
    } else {
        upload(&world.worker, &[]).0
    }
}

fn direct_run(worker: &DbWorker, batch: SourceBatchId, failed: bool) {
    use importer_core::{ParserRunReport, RunStatus};
    worker
        .record_parser_run(
            batch.as_uuid(),
            &ParserRunReport {
                plugin_id: "generic-csv",
                plugin_version: "1.0.0".into(),
                status: if failed {
                    RunStatus::LimitExceeded
                } else {
                    RunStatus::Ok
                },
                bytes_in: 128,
                records_out: if failed { 0 } else { 2 },
                limit_hit: failed.then(|| "max_records".into()),
                duration_ms: 1,
            },
        )
        .unwrap();
    if failed {
        worker
            .dispatch(
                meta(),
                WriteCommand::UpdateBatchState {
                    batch_id: batch,
                    status: "failed".into(),
                    staged_count: 0,
                    committed_count: 0,
                    skipped_count: 0,
                },
            )
            .unwrap();
    }
}

const RUNS: &str = "SELECT * FROM parser_runs ORDER BY id";
const RECORDS: &str = "SELECT * FROM source_records ORDER BY id";
const STAGING: &str = "SELECT * FROM staged_transactions ORDER BY id";
const LINKS: &str = "SELECT entity_type, entity_id, source_record_id, relationship FROM source_provenance_links ORDER BY 1,2,3";
const PARTS: &str = "SELECT sync_artifact_id, ciphertext_sha256 FROM sync_artifacts WHERE kind=2 ORDER BY part_index";

fn race(world: &mut World, name: &str, inherited: bool) {
    let before: Vec<_> = states(&world.worker).into_iter().map(|s| s.0).collect();
    world.founder_pushes(&[name]);
    let Ok(Step::Swap(p)) = receive(world) else {
        panic!("no import rebase")
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("accepted.db");
    std::fs::copy(&p.inputs.new_base_path, &file).unwrap();
    let base = DbWorker::open_with_raw_key(file, super::copy_dek(&world.dek)).unwrap();
    assert_eq!(account_name(&base, world.founder.account), name);
    assert_eq!(count(&base, "source_batches"), i64::from(inherited));
    for table in [
        "source_records",
        "parser_runs",
        "source_provenance_links",
        "sync_outbox",
    ] {
        assert_eq!(count(&base, table), 0);
    }
    world.worker.begin_swap(&p.captured).unwrap();
    world.continue_on_copy(&p.inputs);
    assert!(states(&world.worker).iter().map(|s| s.0).eq(before));
}

fn confirm_import(world: &mut World) {
    let dir = tempfile::tempdir().unwrap();
    let mut service = Referencing {
        cycle: &mut world.service,
        worker: &world.worker,
        store: &world.founder.artifacts,
        named: Vec::new(),
    };
    let result = step_with(
        &world.worker,
        &mut service,
        Some(&world.founder.artifacts),
        &world.b.device(),
        &world.witness,
        &dir.path().join("confirm.scratch"),
        &|| true,
    );
    assert!(matches!(&result, Ok(Step::Confirmed(_))), "{result:?}");
    assert!(!service.named.is_empty());
    assert!(states(&world.worker).is_empty());
}

fn founder_follows(world: &mut World) {
    let dir = tempfile::tempdir().unwrap();
    let a = &mut world.founder;
    let Ok(Step::Swap(p)) = step_with(
        &a.worker,
        &mut world.service,
        Some(&a.artifacts),
        &world.a.device(),
        &a.witness,
        &dir.path().join("a.scratch"),
        &|| true,
    ) else {
        panic!("founder did not take the import")
    };
    a.worker.begin_swap(&p.captured).unwrap();
    let file = dir.path().join("a.vault");
    let base = super::base_image_path(&file);
    std::fs::create_dir_all(base.parent().unwrap()).unwrap();
    std::fs::copy(&p.inputs.scratch_path, &file).unwrap();
    std::fs::copy(&p.inputs.new_base_path, base).unwrap();
    if let Ok(blobs) = std::fs::read_dir(a.worker.blobs_dir()) {
        let kept = dir.path().join("blobs");
        std::fs::create_dir_all(&kept).unwrap();
        for blob in blobs {
            let blob = blob.unwrap();
            std::fs::copy(blob.path(), kept.join(blob.file_name())).unwrap();
        }
    }
    a.worker = DbWorker::open_with_raw_key(&file, super::copy_dek(&a.dek)).unwrap();
    a._dir = dir;
    assert_eq!(count(&a.worker, "staged_transactions"), 0);
    for sql in [RUNS, RECORDS, LINKS, PARTS] {
        assert_eq!(snapshot(&a.worker, sql), snapshot(&world.worker, sql));
    }
}

fn stage_pair(world: &World, batch: SourceBatchId) -> Vec<Uuid> {
    world
        .worker
        .stage_parsed_batch(
            batch.as_uuid(),
            &parsed_rows(&[(1, -450), (2, -900)]),
            world.founder.account.as_uuid(),
        )
        .unwrap()
}

fn decide(world: &World, staged: Uuid) {
    assert!(matches!(
        world
            .worker
            .commit_staged(meta(), StagedTransactionId::from_uuid(staged), true)
            .unwrap(),
        StagedDecision::Committed(_)
    ));
}

#[test]
fn direct_parser_runs_survive_two_swaps_without_a_review_or_consumer() {
    for inherited in [false, true] {
        for failed in [false, true] {
            let mut world = historical_world();
            let batch = parent(&mut world, inherited);
            direct_run(&world.worker, batch, failed);
            let runs = snapshot(&world.worker, RUNS);
            assert_eq!(runs.len(), 1);
            let parents = "SELECT * FROM source_batches ORDER BY id";
            let expected = snapshot(&world.worker, parents);
            for name in ["First", "Second"] {
                race(&mut world, name, inherited);
                world = world.reopen();
                assert_eq!(snapshot(&world.worker, RUNS), runs);
                assert_eq!(snapshot(&world.worker, parents), expected);
                assert!(snapshot(&world.worker, STAGING).is_empty());
                assert!(snapshot(&world.worker, PARTS).is_empty());
            }
            if !failed {
                let staged = stage_pair(&world, batch);
                decide(&world, staged[0]);
                finish_batch(&world.worker, batch);
                confirm_import(&mut world);
                founder_follows(&mut world);
                assert_eq!(snapshot(&world.founder.worker, RUNS), runs);
                assert_eq!(snapshot(&world.worker, PARTS).len(), 1);
            }
        }
    }
}

// The peer's empty-delta update of an inherited parent is an internal fixture, as above.
#[test]
fn following_a_peer_workflow_update_keeps_it_and_the_direct_run() {
    let mut world = historical_world();
    let batch = parent(&mut world, true);
    direct_run(&world.worker, batch, false);
    let runs = snapshot(&world.worker, RUNS);
    world
        .founder
        .worker
        .dispatch(
            meta(),
            WriteCommand::UpdateBatchState {
                batch_id: batch,
                status: "failed".into(),
                staged_count: 0,
                committed_count: 0,
                skipped_count: 0,
            },
        )
        .unwrap();
    assert!(send_all(&mut world).is_empty());
    follow(&mut world);
    world = world.reopen();
    assert_eq!(snapshot(&world.worker, RUNS), runs);
    let parents = "SELECT * FROM source_batches ORDER BY id";
    assert_eq!(
        snapshot(&world.worker, parents),
        snapshot(&world.founder.worker, parents)
    );
}

#[test]
fn split_review_replays_only_in_the_working_copy_and_reuses_the_whole_part() {
    for inherited in [false, true] {
        for pending in [false, true] {
            split_review(inherited, pending);
        }
    }
}

fn split_review(inherited: bool, pending: bool) {
    let mut world = historical_world();
    let batch = parent(&mut world, inherited);
    if pending {
        world
            .worker
            .import_attachment(PDF, Some("application/pdf"), None)
            .unwrap();
        world.service.faults.push = Some(ServiceStop::Waiting { retry_after: None });
        assert_eq!(
            receive(&mut world).unwrap_err(),
            Stop::Waiting { retry_after: None }
        );
        world.service.faults = Faults::default();
        assert_eq!(states(&world.worker)[0].1, "Approved");
    }
    direct_run(&world.worker, batch, false);
    let staged = stage_pair(&world, batch);
    decide(&world, staged[0]);
    if pending {
        world.tamper(
            "UPDATE staged_transactions SET commit_status='flagged' WHERE commit_status='staged'",
        );
    }
    finish_batch(&world.worker, batch);
    let expected = [RUNS, RECORDS, STAGING, LINKS].map(|sql| snapshot(&world.worker, sql));
    assert_eq!(expected.each_ref().map(Vec::len), [1, 2, 2, 1]);
    race(&mut world, "First", inherited);
    assert_eq!(
        [RUNS, RECORDS, STAGING, LINKS].map(|sql| snapshot(&world.worker, sql)),
        expected
    );
    confirm_import(&mut world);
    let parts = snapshot(&world.worker, PARTS);
    assert_eq!(parts.len(), 1);
    founder_follows(&mut world);
    world = world.reopen();
    world.founder_pushes(&["Second"]);
    follow(&mut world);
    world = world.reopen();
    assert_eq!(
        [RUNS, RECORDS, STAGING, LINKS].map(|sql| snapshot(&world.worker, sql)),
        expected
    );
    decide(&world, staged[1]);
    confirm_import(&mut world);
    founder_follows(&mut world);
    assert_eq!(snapshot(&world.worker, PARTS), parts);
    assert_eq!(snapshot(&world.worker, LINKS).len(), 2);
    for worker in [&world.worker, &world.founder.worker] {
        assert_eq!(count(worker, "ledger_transactions"), 2);
    }
}

#[test]
fn changing_only_a_run_or_staging_before_freeze_invalidates_the_copy() {
    for (sql, runs) in [
        ("UPDATE staged_transactions SET description='new'",1),
        ("UPDATE parser_runs SET limit_hit='timeout'",1),
        ("DELETE FROM parser_runs",0),
        ("INSERT INTO parser_runs SELECT randomblob(16),source_batch_id,parser_name,
            parser_version,bytes_in,records_out,status,limit_hit,started_at,finished_at FROM parser_runs",2),
    ] {
        let mut world = historical_world();
        let batch = parent(&mut world, false);
        direct_run(&world.worker, batch, false);
        if sql.contains("staged_transactions") {
            stage_pair(&world, batch);
        }
        world.founder_pushes(&["Remote"]);
        let Ok(Step::Swap(p)) = receive(&mut world) else {
            panic!("no swap")
        };
        let outbox = super::outbox(&world.worker);
        world.tamper(sql);
        assert!(world.worker.begin_swap(&p.captured).is_err());
        assert_eq!(super::outbox(&world.worker), outbox);
        assert_eq!(count(&world.worker, "parser_runs"), runs);
    }
}

#[test]
fn abandoning_a_prepared_import_before_the_journal_keeps_the_old_pair() {
    for freeze in [false, true] {
        let mut world = historical_world();
        let batch = parent(&mut world, false);
        direct_run(&world.worker, batch, false);
        let rows = stage_pair(&world, batch);
        decide(&world, rows[0]);
        finish_batch(&world.worker, batch);
        let old = super::base_row(&world.worker);
        let expected = [RUNS, RECORDS, STAGING, LINKS].map(|sql| snapshot(&world.worker, sql));
        world.founder_pushes(&["Remote"]);
        let Ok(Step::Swap(p)) = receive(&mut world) else {
            panic!("no prepared import")
        };
        let pending = super::outbox(&world.worker);
        if freeze {
            world.worker.begin_swap(&p.captured).unwrap();
        }
        drop(p);
        world = world.reopen();
        assert_eq!(super::base_row(&world.worker), old);
        assert_eq!(super::outbox(&world.worker), pending);
        assert_eq!(
            [RUNS, RECORDS, STAGING, LINKS].map(|sql| snapshot(&world.worker, sql)),
            expected
        );
    }
}

#[test]
fn a_stale_attachment_is_replayed_on_the_import_that_arrived_first_and_then_sent() {
    let mut world = historical_world();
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
    let mut world = historical_world();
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
    let (batch, records) = upload(&founder.worker, &[(1, -450)]);
    finish_batch(&founder.worker, batch);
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
    world.public_sender = false;
    let named = send_all(&mut world);
    assert!(!named.is_empty());
    follow(&mut world);
    assert_eq!(count(&world.worker, "ledger_transactions"), 2);
    assert_eq!(count(&world.worker, "source_provenance_links"), 2);
}
