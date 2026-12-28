//! Support for `sync_cycle_contract` only: a synthetic founder chain, a founder vault on disk, an
//! independent witness with faults and a service transcript that records every request. All values
//! are synthetic.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Cursor;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use db_worker::sync_bootstrap::SyncPosition;
use db_worker::sync_chain_refresh::{ChainRefreshError, FetchedChain};
use db_worker::sync_epoch_map::{EpochMapEntry, EpochMapError, VerifiedEpochMap};
use db_worker::sync_genesis::{self, GenesisState};
use db_worker::{ActorType, CommandMeta, DbWorker, WriteCommand};
use finance_kernel::{
    Account, AccountFlags, AccountId, CashflowRole, Currency, IssuedAt, LedgerAccountId,
};
use platform_mock::MockWitness;
use platform_traits::{CounterContext, RollbackWitness, VerifiedMark, WitnessError};
use serde_json::{json, Value};
use sync_client::{
    Chain, ClientError, Credential, Method, Request, Response, SyncClient, Transport,
    TransportError,
};
use sync_core::membership::{extend, EpochBody, SignedRecord, VerifiedState, MAX_EPOCH_BODY};
use uuid::Uuid;
use vault_crypto::sync::TagSecret;
use vault_crypto::sync_counter::{verified_mark_of, VerifiedStateError, VerifiedStateGuard};
use vault_crypto::sync_envelope::EpochKey;
use vault_crypto::sync_grant::{create_grant, GrantRequest};
use vault_crypto::sync_keys::DeviceKeys;
use vault_crypto::sync_records::{
    create_genesis_with, create_key_changing, fresh_epoch_key, fresh_tag_secret, RevokeTarget,
};

pub const PASSPHRASE: &str = "synthetic founder passphrase";
pub const TOKEN: &str = "synthetic-credential-sentinel";
pub const FOUNDER_DEVICE: [u8; 16] = [0xa1; 16];
pub const SECOND_DEVICE: [u8; 16] = [0xb2; 16];
pub const ROLLED_BACK: EpochMapError = EpochMapError::Verified(VerifiedStateError::StateRolledBack);
const NOW: &str = "2026-12-27T00:00:00+00:00";
const ISSUED_AT: i64 = 1_700_000_000;

// ---- the chain ---------------------------------------------------------------------------------

/// The founding device's secrets. The records it signs are kept by the caller as map rows.
pub struct Founder {
    pub vault_id: [u8; 16],
    pub keys: DeviceKeys,
    pub epoch_key: EpochKey,
    pub tag_secret: TagSecret,
}

impl Founder {
    /// The founder and the genesis row.
    pub fn new(vault_id: [u8; 16]) -> (Self, Vec<EpochMapEntry>) {
        let founder = Self {
            vault_id,
            keys: DeviceKeys::generate().unwrap(),
            epoch_key: fresh_epoch_key(vault_id, 1).unwrap(),
            tag_secret: fresh_tag_secret().unwrap(),
        };
        let genesis = create_genesis_with(
            vault_id,
            FOUNDER_DEVICE,
            &founder.keys,
            ISSUED_AT,
            &founder.epoch_key,
            &founder.tag_secret,
        )
        .unwrap();
        let rows = vec![EpochMapEntry {
            ordinal: 1,
            position: 0,
            epoch_record: genesis.epoch,
            membership_record: Some(genesis.membership),
        }];
        (founder, rows)
    }

    /// `rows` and a same-key grant of `joiner` at `position`. Only valid before a key change.
    pub fn grant(
        &self,
        rows: &[EpochMapEntry],
        joiner: &DeviceKeys,
        position: u64,
    ) -> Vec<EpochMapEntry> {
        let public = joiner.public();
        let records = create_grant(
            &state_of(self.vault_id, rows),
            &self.keys,
            &self.epoch_key,
            &self.tag_secret,
            &GrantRequest {
                device_id: SECOND_DEVICE,
                ed25519_pk: public.ed25519_pk,
                kem_public_key: public.kem_public_key,
            },
            ISSUED_AT + 1,
        )
        .unwrap();
        with_row(rows, position, records.epoch, Some(records.add))
    }

    /// `rows` and a cutover that removes the second device.
    pub fn revoke(&self, rows: &[EpochMapEntry], position: u64) -> Vec<EpochMapEntry> {
        self.key_change(
            rows,
            Some(&RevokeTarget {
                device_id: SECOND_DEVICE,
            }),
            position,
        )
    }

    /// `rows` and a forced rotation, with membership unchanged.
    pub fn rotate(&self, rows: &[EpochMapEntry], position: u64) -> Vec<EpochMapEntry> {
        self.key_change(rows, None, position)
    }

    fn key_change(
        &self,
        rows: &[EpochMapEntry],
        revoke: Option<&RevokeTarget>,
        position: u64,
    ) -> Vec<EpochMapEntry> {
        let records = create_key_changing(
            &state_of(self.vault_id, rows),
            &self.keys,
            revoke,
            &self.tag_secret,
            ISSUED_AT + 2,
        )
        .unwrap();
        with_row(rows, position, records.epoch, records.membership)
    }
}

fn with_row(
    rows: &[EpochMapEntry],
    position: u64,
    epoch_record: Vec<u8>,
    membership_record: Option<Vec<u8>>,
) -> Vec<EpochMapEntry> {
    let mut longer = rows.to_vec();
    longer.push(EpochMapEntry {
        ordinal: rows.len() as u64 + 1,
        position,
        epoch_record,
        membership_record,
    });
    longer
}

pub fn state_of(vault_id: [u8; 16], rows: &[EpochMapEntry]) -> VerifiedState {
    rows.iter()
        .fold(VerifiedState::empty(vault_id), |state, row| {
            let membership = row.membership_record.as_deref();
            extend(
                &state,
                membership.as_slice(),
                &[row.epoch_record.as_slice()],
            )
            .unwrap()
        })
}

pub fn mark_of(vault_id: [u8; 16], rows: &[EpochMapEntry]) -> VerifiedMark {
    verified_mark_of(&state_of(vault_id, rows), rows.len() as u64).unwrap()
}

pub fn record_id(record: &[u8]) -> [u8; 32] {
    SignedRecord::parse(record, MAX_EPOCH_BODY).unwrap().id()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ---- the vault ---------------------------------------------------------------------------------

pub fn new_vault() -> (tempfile::TempDir, DbWorker, [u8; 16]) {
    let dir = tempfile::tempdir().unwrap();
    let worker = open(&dir);
    let vault_id = *worker.vault_id().unwrap().as_bytes();
    (dir, worker, vault_id)
}

/// A fresh handle on the vault under `dir`.
pub fn open(dir: &tempfile::TempDir) -> DbWorker {
    DbWorker::open(dir.path().join("vault.db"), PASSPHRASE).unwrap()
}

/// A published founder on disk and the witness that outlives every handle on it.
pub struct Published {
    pub dir: tempfile::TempDir,
    pub witness: MockWitness,
    pub founder: Founder,
    /// The genesis row, which the vault keeps outside `sync_epoch_map`.
    pub genesis: Vec<EpochMapEntry>,
}

impl Published {
    pub fn new() -> (Self, DbWorker) {
        let (dir, worker, vault_id) = new_vault();
        let (founder, genesis) = Founder::new(vault_id);
        let witness = MockWitness::new();
        VerifiedStateGuard::new(&witness).begin(&vault_id).unwrap();
        worker
            .write_sync_state(|tx| {
                sync_genesis::persist(
                    tx,
                    &vault_id,
                    genesis[0].membership_record.as_deref().unwrap(),
                    &genesis[0].epoch_record,
                    NOW,
                )
            })
            .unwrap();
        worker.admit_sync(&witness).unwrap();
        worker
            .write_sync_state(|tx| {
                sync_genesis::advance(tx, GenesisState::Installed, NOW)?;
                sync_genesis::advance(tx, GenesisState::Published, NOW)
            })
            .unwrap();
        (
            Self {
                dir,
                witness,
                founder,
                genesis,
            },
            worker,
        )
    }

    pub fn vault_id(&self) -> [u8; 16] {
        self.founder.vault_id
    }

    pub fn open(&self) -> DbWorker {
        open(&self.dir)
    }

    pub fn mark(&self) -> Option<VerifiedMark> {
        self.witness.verified_mark(&self.vault_id()).unwrap()
    }
}

pub fn sql(worker: &DbWorker, statement: &str) {
    worker
        .read_connection()
        .unwrap()
        .execute(statement, [])
        .unwrap();
}

/// Put a row in `sync_epoch_map` without the worker's checks: a joined root, or damage.
pub fn insert_row(worker: &DbWorker, row: &EpochMapEntry) {
    let membership = row
        .membership_record
        .as_ref()
        .map_or_else(|| "NULL".to_owned(), |record| format!("X'{}'", hex(record)));
    sql(
        worker,
        &format!(
            "INSERT INTO sync_epoch_map (ordinal, position_be, epoch_record, membership_record)
             VALUES ({}, X'{}', X'{}', {membership})",
            row.ordinal,
            hex(&row.position.to_be_bytes()),
            hex(&row.epoch_record),
        ),
    );
}

fn count(worker: &DbWorker, table: &str) -> i64 {
    worker
        .read_connection()
        .unwrap()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// The rows of `sync_epoch_map`: every record after a founder's genesis.
pub fn map_rows(worker: &DbWorker) -> i64 {
    count(worker, "sync_epoch_map")
}

/// What a chain refresh must leave alone.
#[derive(Debug, PartialEq, Eq)]
pub struct LocalWork {
    position: Option<SyncPosition>,
    accounts: i64,
    operations: i64,
    outbox: i64,
}

pub fn local_work(worker: &DbWorker) -> LocalWork {
    LocalWork {
        position: worker.sync_position().unwrap(),
        accounts: count(worker, "accounts"),
        operations: count(worker, "operation_log"),
        outbox: count(worker, "sync_outbox"),
    }
}

/// Ordinary, non-import commands.
pub fn create_accounts(worker: &DbWorker, how_many: usize) {
    for n in 0..how_many {
        let account = Account::new(
            AccountId::new(),
            LedgerAccountId::new(),
            &format!("Synthetic {n}"),
            CashflowRole::LiquidCash,
            Currency::Usd,
            AccountFlags::default(),
        );
        let meta = CommandMeta {
            command_id: Uuid::now_v7(),
            correlation_id: Uuid::now_v7(),
            causation_id: None,
            actor_type: ActorType::User,
            actor_id: "tester".to_owned(),
            idempotency_key: Uuid::new_v4().to_string(),
            issued_at: IssuedAt::now(),
        };
        worker
            .dispatch(
                meta,
                WriteCommand::CreateAccount {
                    account: Box::new(account),
                    opening_balance: None,
                },
            )
            .unwrap();
    }
}

// ---- the witness -------------------------------------------------------------------------------

/// The witness with a mark advance that reports failure, before or after it takes effect.
pub struct FailingAdvance<'a> {
    pub inner: &'a MockWitness,
    pub takes_effect: bool,
}

impl RollbackWitness for FailingAdvance<'_> {
    fn counter(&self, context: &CounterContext) -> Result<Option<u64>, WitnessError> {
        self.inner.counter(context)
    }

    fn advance_counter(&self, context: &CounterContext, next: u64) -> Result<(), WitnessError> {
        self.inner.advance_counter(context, next)
    }

    fn verified_mark(&self, vault_id: &[u8; 16]) -> Result<Option<VerifiedMark>, WitnessError> {
        self.inner.verified_mark(vault_id)
    }

    fn advance_verified_mark(
        &self,
        vault_id: &[u8; 16],
        mark: &VerifiedMark,
    ) -> Result<(), WitnessError> {
        if self.takes_effect {
            self.inner.advance_verified_mark(vault_id, mark)?;
        }
        Err(WitnessError::Unavailable)
    }
}

// ---- the service -------------------------------------------------------------------------------

/// A deterministic transcript. It answers `getInfo`, the chain it was last given and the pull
/// pages queued on it; anything it has no answer for is a lost answer.
#[derive(Default)]
pub struct Service {
    chain: RefCell<Option<Vec<u8>>>,
    pages: RefCell<VecDeque<Value>>,
    requests: RefCell<Vec<(Method, String)>>,
}

impl Service {
    pub fn serving(rows: &[EpochMapEntry]) -> Self {
        let service = Self::default();
        service.serve(rows);
        service
    }

    pub fn serve(&self, rows: &[EpochMapEntry]) {
        self.serve_json(&chain_json(rows));
    }

    pub fn serve_json(&self, answer: &Value) {
        self.serve_bytes(serde_json::to_vec(answer).unwrap());
    }

    pub fn serve_bytes(&self, answer: Vec<u8>) {
        *self.chain.borrow_mut() = Some(answer);
    }

    pub fn queue_page(&self, page: Value) {
        self.pages.borrow_mut().push_back(page);
    }

    /// Every request sent, in order.
    pub fn requests(&self) -> Vec<(Method, String)> {
        self.requests.borrow().clone()
    }

    /// `getChain` from the start, through the real client.
    pub fn get_chain(&self, vault_id: &[u8; 16]) -> Result<Chain, ClientError> {
        SyncClient::new(self).get_chain(&credential(), vault_id, 0, 0)
    }
}

impl Transport for Service {
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
        self.requests
            .borrow_mut()
            .push((request.method, request.path.to_owned()));
        let body = if request.path == "/info" {
            Some(serde_json::to_vec(&info()).unwrap())
        } else if request.path.contains("/chain?") {
            self.chain.borrow().clone()
        } else if request.path.contains("/envelopes?") {
            self.pages
                .borrow_mut()
                .pop_front()
                .map(|page| serde_json::to_vec(&page).unwrap())
        } else {
            None
        };
        body.map(|bytes| Response {
            status: 200,
            retry_after: None,
            body: Box::new(Cursor::new(bytes)),
        })
        .ok_or(TransportError::NoAnswer)
    }
}

pub fn credential() -> Credential {
    Credential::new(TOKEN.to_owned())
}

fn info() -> Value {
    json!({
        "protocol_versions": [1],
        "suites": [1],
        "limits": {
            "max_artifact_bytes": "1048576",
            "push_batch_max_envelopes": 16,
            "pull_page_max_entries": 16,
            "pull_page_max_bytes": "1048576",
            "orphan_grace_seconds": 0,
            "superseded_root_window_seconds": 0,
        },
    })
}

/// The `getChain` answer for these rows, each labelled with the key epoch its body names.
pub fn chain_json(rows: &[EpochMapEntry]) -> Value {
    let memberships: Vec<&Vec<u8>> = rows
        .iter()
        .filter_map(|row| row.membership_record.as_ref())
        .collect();
    json!({
        "membership_head": hex(&record_id(memberships.last().unwrap())),
        "membership": memberships.iter().zip(1_u64..).map(|(record, version)| json!({
            "version": version.to_string(),
            "record": URL_SAFE_NO_PAD.encode(record),
        })).collect::<Vec<_>>(),
        "epochs": rows.iter().map(|row| {
            let signed = SignedRecord::parse(&row.epoch_record, MAX_EPOCH_BODY).unwrap();
            json!({
                "ordinal": row.ordinal.to_string(),
                "position": row.position.to_string(),
                "key_epoch": EpochBody::decode(&signed.body).unwrap().key_epoch.to_string(),
                "record": URL_SAFE_NO_PAD.encode(&row.epoch_record),
            })
        }).collect::<Vec<_>>(),
    })
}

/// A pull page at `head` that holds only epoch markers, each `(position, ordinal, record id)`.
pub fn marker_page(head: u64, has_more: bool, markers: &[(u64, u64, [u8; 32])]) -> Value {
    json!({
        "head_seq": head.to_string(),
        "floor_seq": "0",
        "has_more": has_more,
        "entries": markers.iter().map(|(position, ordinal, id)| json!({
            "type": "epoch",
            "position": position.to_string(),
            "ordinal": ordinal.to_string(),
            "epoch_record_id": hex(id),
        })).collect::<Vec<_>>(),
    })
}

/// Offer a fetched chain to the vault, records and positions only: no label goes with them.
pub fn offer<W: RollbackWitness>(
    worker: &DbWorker,
    witness: &W,
    chain: &Chain,
) -> Result<VerifiedEpochMap, ChainRefreshError> {
    let memberships: Vec<&[u8]> = chain
        .membership
        .iter()
        .map(|entry| entry.record.as_slice())
        .collect();
    let epochs: Vec<(u64, &[u8])> = chain
        .epochs
        .iter()
        .map(|entry| (entry.position, entry.record.as_slice()))
        .collect();
    worker.refresh_chain(
        witness,
        FetchedChain {
            memberships: &memberships,
            epochs: &epochs,
        },
    )
}

/// `getChain`, then the refresh.
pub fn refresh<W: RollbackWitness>(
    worker: &DbWorker,
    witness: &W,
    service: &Service,
) -> Result<VerifiedEpochMap, ChainRefreshError> {
    let vault_id = *worker.vault_id().unwrap().as_bytes();
    offer(worker, witness, &service.get_chain(&vault_id).unwrap())
}
