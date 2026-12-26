//! The durable epoch map across reopen (personal-cfo-elciw; `vault-format.md` C.6 freshness rule
//! 5). The vault is real (SQLCipher); the witness is the mock, which outlives the worker.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use db_worker::sync_chain_refresh::{ChainRefreshError, FetchedChain};
use db_worker::sync_epoch_map::{EpochMapEntry, EpochMapError, VerifiedEpochMap};
use db_worker::sync_genesis::{self, GenesisState};
use db_worker::DbWorker;
use platform_mock::MockWitness;
use platform_traits::{CounterContext, RollbackWitness, VerifiedMark, WitnessError};
use sync_client::{Credential, Request, Response, SyncClient, Transport, TransportError};
use sync_core::membership::{
    extend, Action, ChainError, MembershipBody, Reason, SignedRecord, VerifiedState, KEM_ID,
    MAX_EPOCH_BODY, SUITE_ID,
};
use vault_crypto::sync::TagSecret;
use vault_crypto::sync_counter::{verified_mark_of, VerifiedStateError, VerifiedStateGuard};
use vault_crypto::sync_envelope::EpochKey;
use vault_crypto::sync_keys::DeviceKeys;
use vault_crypto::sync_records::{
    create_genesis_with, create_key_changing, fresh_epoch_key, fresh_tag_secret, seal_epoch_record,
    RecipientKeys, RevokeTarget, SealSpec,
};

const KEY: &str = "correct horse battery staple";
const NOW: &str = "2026-12-26T00:00:00+00:00";
const SECOND_DEVICE: [u8; 16] = [0xb2; 16];
const ROLLED_BACK: EpochMapError = EpochMapError::Verified(VerifiedStateError::StateRolledBack);

/// The founding device's secrets and the chain it has built so far, as the records a map row holds.
struct Chain {
    vault_id: [u8; 16],
    keys: DeviceKeys,
    epoch_key: EpochKey,
    tag_secret: TagSecret,
    state: VerifiedState,
    entries: Vec<EpochMapEntry>,
}

impl Chain {
    fn found(vault_id: [u8; 16]) -> Self {
        let keys = DeviceKeys::generate().unwrap();
        let epoch_key = fresh_epoch_key(vault_id, 1).unwrap();
        let tag_secret = fresh_tag_secret().unwrap();
        let genesis = create_genesis_with(
            vault_id,
            [0xa1; 16],
            &keys,
            1_700_000_000,
            &epoch_key,
            &tag_secret,
        )
        .unwrap();
        let mut chain = Self {
            vault_id,
            keys,
            epoch_key,
            tag_secret,
            state: VerifiedState::empty(vault_id),
            entries: Vec::new(),
        };
        chain.push(0, genesis.epoch, Some(genesis.membership));
        chain
    }

    fn push(&mut self, position: u64, epoch: Vec<u8>, membership: Option<Vec<u8>>) {
        let memberships: Vec<&[u8]> = membership.iter().map(Vec::as_slice).collect();
        self.state = extend(&self.state, &memberships, &[&epoch]).unwrap();
        self.entries.push(EpochMapEntry {
            ordinal: self.entries.len() as u64 + 1,
            position,
            epoch_record: epoch,
            membership_record: membership,
        });
    }

    /// Add a second device and grant it the current key. Only valid before any key change.
    fn grant(&mut self, position: u64) {
        let second = DeviceKeys::generate().unwrap();
        let public = second.public();
        let body = MembershipBody {
            suite_id: SUITE_ID,
            kem_id: KEM_ID,
            vault_id: self.vault_id,
            version: self.state.head_version() + 1,
            prev_id: self.state.head_id(),
            action: Action::Add,
            signer_fingerprint: self.keys.public().fingerprint,
            device_id: SECOND_DEVICE,
            ed25519_pk: public.ed25519_pk,
            kem_public_key: public.kem_public_key,
            issued_at: 1_700_000_001,
        }
        .encode()
        .unwrap();
        let signed = SignedRecord {
            signature: self.keys.sign(&body),
            body,
        };
        let epoch = seal_epoch_record(&SealSpec {
            reason: Reason::Grant,
            membership_head: signed.id(),
            prev_epoch_id: self.state.epoch_head_id(),
            sealer: &self.keys,
            epoch_key: &self.epoch_key,
            tag_secret: &self.tag_secret,
            recipients: &[RecipientKeys {
                device_id: SECOND_DEVICE,
                public,
            }],
        })
        .unwrap();
        self.push(position, epoch, Some(signed.encode().unwrap()));
    }

    fn rotation(&mut self, position: u64) {
        let records = create_key_changing(
            &self.state,
            &self.keys,
            None,
            &self.tag_secret,
            1_700_000_002,
        )
        .unwrap();
        self.push(position, records.epoch, records.membership);
    }

    fn cutover(&mut self, position: u64) {
        let records = create_key_changing(
            &self.state,
            &self.keys,
            Some(&RevokeTarget {
                device_id: SECOND_DEVICE,
            }),
            &self.tag_secret,
            1_700_000_003,
        )
        .unwrap();
        self.push(position, records.epoch, records.membership);
    }

    fn suffix(&self) -> &[EpochMapEntry] {
        &self.entries[1..]
    }

    fn mark(&self) -> VerifiedMark {
        verified_mark_of(&self.state, self.entries.len() as u64).unwrap()
    }
}

/// A published founder: a vault file, its chain and the witness that outlives the worker.
struct Vault {
    dir: tempfile::TempDir,
    witness: MockWitness,
    chain: Chain,
}

impl Vault {
    fn published() -> (Self, DbWorker) {
        let (vault, worker) = Self::persisted();
        worker
            .write_sync_state(|tx| {
                sync_genesis::advance(tx, GenesisState::Installed, NOW)?;
                sync_genesis::advance(tx, GenesisState::Published, NOW)
            })
            .unwrap();
        (vault, worker)
    }

    /// The genesis persisted and marked, enabling not finished.
    fn persisted() -> (Self, DbWorker) {
        let dir = tempfile::tempdir().unwrap();
        let worker = DbWorker::open(dir.path().join("v.db"), KEY).unwrap();
        let chain = Chain::found(*worker.vault_id().unwrap().as_bytes());
        let witness = MockWitness::new();
        VerifiedStateGuard::new(&witness)
            .begin(&chain.vault_id)
            .unwrap();
        persist_genesis(&worker, &chain);
        worker.admit_sync(&witness).unwrap();
        (
            Self {
                dir,
                witness,
                chain,
            },
            worker,
        )
    }

    fn open(&self) -> DbWorker {
        DbWorker::open(self.dir.path().join("v.db"), KEY).unwrap()
    }

    fn admit(&self, worker: &DbWorker) -> Result<VerifiedEpochMap, EpochMapError> {
        worker.admit_sync(&self.witness)
    }

    fn append(
        &self,
        worker: &DbWorker,
        records: &[EpochMapEntry],
    ) -> Result<VerifiedEpochMap, EpochMapError> {
        let basis = self.admit(worker)?;
        worker.append_epoch_records(&self.witness, &basis, records)
    }

    fn witnessed(&self) -> Option<VerifiedMark> {
        self.witness.verified_mark(&self.chain.vault_id).unwrap()
    }
}

fn persist_genesis(worker: &DbWorker, chain: &Chain) {
    let genesis = &chain.entries[0];
    worker
        .write_sync_state(|tx| {
            sync_genesis::persist(
                tx,
                &chain.vault_id,
                genesis.membership_record.as_deref().unwrap(),
                &genesis.epoch_record,
                NOW,
            )
        })
        .unwrap();
}

fn sql(worker: &DbWorker, statement: &str) {
    worker
        .read_connection()
        .unwrap()
        .execute(statement, [])
        .unwrap();
}

fn rows(worker: &DbWorker) -> i64 {
    worker
        .read_connection()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sync_epoch_map", [], |r| r.get(0))
        .unwrap()
}

fn insert_row(worker: &DbWorker, entry: &EpochMapEntry) {
    worker
        .read_connection()
        .unwrap()
        .execute(
            "INSERT INTO sync_epoch_map (ordinal, position_be, epoch_record, membership_record)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                i64::try_from(entry.ordinal).unwrap(),
                entry.position.to_be_bytes(),
                entry.epoch_record,
                entry.membership_record
            ],
        )
        .unwrap();
}

// ---- reopen ------------------------------------------------------------------------------------

/// HD3. A second epoch record used to have no durable place, so this reopen read as rolled back.
#[test]
fn a_persisted_second_record_reopens_as_the_witnessed_state() {
    let (mut vault, worker) = Vault::published();
    vault.chain.rotation(7);
    vault.append(&worker, vault.chain.suffix()).unwrap();
    drop(worker);

    let worker = vault.open();
    let map = vault.admit(&worker).unwrap();
    assert_eq!(map.entries(), vault.chain.entries.as_slice());
    assert_eq!(map.mark(), Some(vault.chain.mark()));
    assert_eq!(vault.witnessed(), Some(vault.chain.mark()));
}

/// HD3, the other side: a map that lost the record the witness names is rolled back.
#[test]
fn a_genesis_only_map_behind_an_advanced_witness_is_state_rolled_back() {
    let (mut vault, worker) = Vault::published();
    vault.chain.rotation(7);
    VerifiedStateGuard::new(&vault.witness)
        .record(&vault.chain.vault_id, &vault.chain.mark())
        .unwrap();
    drop(worker);

    let worker = vault.open();
    assert_eq!(vault.admit(&worker), Err(ROLLED_BACK));
    assert_eq!(rows(&worker), 0, "nothing is repaired");
    assert_eq!(vault.witnessed(), Some(vault.chain.mark()));
}

#[test]
fn a_grant_alone_and_a_rotation_alone_each_reopen() {
    let steps: [fn(&mut Chain); 2] = [|c| c.grant(4), |c| c.rotation(4)];
    for step in steps {
        let (mut vault, worker) = Vault::published();
        step(&mut vault.chain);
        vault.append(&worker, vault.chain.suffix()).unwrap();
        drop(worker);
        let worker = vault.open();
        assert_eq!(
            vault.admit(&worker).unwrap().mark(),
            Some(vault.chain.mark())
        );
    }
}

#[test]
fn a_multi_record_catch_up_with_tied_positions_reopens_with_its_boundaries() {
    let (mut vault, worker) = Vault::published();
    vault.chain.grant(7);
    vault.chain.rotation(7);
    vault.chain.cutover(12);
    vault.append(&worker, vault.chain.suffix()).unwrap();
    drop(worker);

    let worker = vault.open();
    let map = vault.admit(&worker).unwrap();
    assert_eq!(map.entries(), vault.chain.entries.as_slice());
    assert_eq!(map.mark(), Some(vault.chain.mark()));
    assert_eq!(map.mark().unwrap().positioned_records, 4);
    for (seq, ordinal) in [(1, 1), (7, 1), (8, 3), (12, 3), (13, 4)] {
        assert_eq!(
            map.entry_for_seq(seq).unwrap().ordinal,
            ordinal,
            "seq {seq}"
        );
    }
    assert_eq!(map.entry_for_seq(0), None);
}

#[test]
fn a_restored_older_copy_is_rolled_back_and_an_equal_one_is_accepted() {
    let (mut vault, worker) = Vault::published();
    let path = vault.dir.path().join("v.db");
    let older = vault.dir.path().join("older.db");
    let equal = vault.dir.path().join("equal.db");
    worker.checkpoint_truncate().unwrap();
    std::fs::copy(&path, &older).unwrap();
    vault.chain.rotation(3);
    vault.append(&worker, vault.chain.suffix()).unwrap();
    worker.checkpoint_truncate().unwrap();
    std::fs::copy(&path, &equal).unwrap();
    drop(worker);

    std::fs::copy(&older, &path).unwrap();
    assert_eq!(vault.admit(&vault.open()), Err(ROLLED_BACK));
    std::fs::copy(&equal, &path).unwrap();
    assert!(vault.admit(&vault.open()).is_ok());
    assert_eq!(
        vault.open().admit_sync(&MockWitness::new()),
        Err(ROLLED_BACK),
        "a populated map without its witness"
    );
}

// ---- commit before mark ------------------------------------------------------------------------

/// The mock witness with an advance that fails, either before or after it takes effect.
struct FailingWitness<'a> {
    inner: &'a MockWitness,
    lands: bool,
}

impl RollbackWitness for FailingWitness<'_> {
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
        if self.lands {
            self.inner.advance_verified_mark(vault_id, mark)?;
        }
        Err(WitnessError::Unavailable)
    }
}

#[test]
fn a_failed_mark_after_the_commit_keeps_the_suffix_and_the_reopen_settles_it() {
    for lands in [false, true] {
        let (mut vault, worker) = Vault::published();
        let genesis_mark = vault.chain.mark();
        vault.chain.rotation(5);
        let basis = vault.admit(&worker).unwrap();
        let failing = FailingWitness {
            inner: &vault.witness,
            lands,
        };
        assert_eq!(
            worker.append_epoch_records(&failing, &basis, vault.chain.suffix()),
            Err(EpochMapError::Verified(VerifiedStateError::Witness(
                WitnessError::Unavailable
            ))),
        );
        assert_eq!(rows(&worker), 1, "the committed suffix stays");
        assert_eq!(
            vault.witnessed(),
            Some(if lands {
                vault.chain.mark()
            } else {
                genesis_mark
            })
        );
        drop(worker);
        let worker = vault.open();
        assert_eq!(
            vault.admit(&worker).unwrap().mark(),
            Some(vault.chain.mark())
        );
        assert_eq!(vault.witnessed(), Some(vault.chain.mark()));
    }
}

#[test]
fn an_unavailable_witness_admits_nothing_and_an_unbegun_vault_is_left_unbegun() {
    let dir = tempfile::tempdir().unwrap();
    let worker = DbWorker::open(dir.path().join("v.db"), KEY).unwrap();
    let vault_id = *worker.vault_id().unwrap().as_bytes();
    let witness = MockWitness::new();
    let empty = worker.admit_sync(&witness).unwrap();
    assert!(empty.entries().is_empty());
    assert_eq!(empty.mark(), None);
    assert_eq!(witness.verified_mark(&vault_id), Ok(None), "no birth");

    VerifiedStateGuard::new(&witness).begin(&vault_id).unwrap();
    assert!(worker.admit_sync(&witness).unwrap().entries().is_empty());

    witness.set_unavailable(true);
    assert_eq!(
        worker.admit_sync(&witness),
        Err(EpochMapError::Verified(VerifiedStateError::Witness(
            WitnessError::Unavailable
        )))
    );
}

// ---- loss and divergence -----------------------------------------------------------------------

#[test]
fn a_missing_middle_or_tip_is_rolled_back() {
    for ordinal in [2, 3] {
        let (mut vault, worker) = Vault::published();
        vault.chain.rotation(3);
        vault.chain.rotation(9);
        vault.append(&worker, vault.chain.suffix()).unwrap();
        sql(
            &worker,
            &format!("DELETE FROM sync_epoch_map WHERE ordinal = {ordinal}"),
        );
        assert_eq!(vault.admit(&worker), Err(ROLLED_BACK), "ordinal {ordinal}");
    }
}

#[test]
fn a_longer_valid_chain_without_the_witnessed_record_is_rolled_back() {
    let (mut vault, worker) = Vault::published();
    let (root, root_entries) = (vault.chain.state.clone(), vault.chain.entries.clone());
    vault.chain.rotation(3);
    vault.append(&worker, vault.chain.suffix()).unwrap();
    let witnessed = vault.chain.mark();
    // A second branch from the genesis, each record of it valid (a rotation draws a fresh key).
    vault.chain.state = root;
    vault.chain.entries = root_entries;
    vault.chain.rotation(3);
    vault.chain.rotation(4);
    sql(&worker, "DELETE FROM sync_epoch_map");
    for entry in vault.chain.suffix() {
        insert_row(&worker, entry);
    }
    assert_eq!(vault.admit(&worker), Err(ROLLED_BACK));
    assert_eq!(vault.witnessed(), Some(witnessed));
}

#[test]
fn a_witnessed_divergence_outranks_a_damaged_row_above_it() {
    let (mut vault, worker) = Vault::published();
    let (root, root_entries) = (vault.chain.state.clone(), vault.chain.entries.clone());
    vault.chain.rotation(3);
    vault.append(&worker, vault.chain.suffix()).unwrap();
    let witnessed = vault.chain.mark();
    vault.chain.state = root;
    vault.chain.entries = root_entries;
    vault.chain.rotation(3);
    vault.chain.rotation(4);
    sql(&worker, "DELETE FROM sync_epoch_map");
    let mut torn = vault.chain.entries[2].clone();
    *torn.epoch_record.last_mut().unwrap() ^= 0x01;
    insert_row(&worker, &vault.chain.entries[1]);
    insert_row(&worker, &torn);
    assert_eq!(vault.admit(&worker), Err(ROLLED_BACK));
    assert_eq!(rows(&worker), 2, "nothing is salvaged");
    assert_eq!(vault.witnessed(), Some(witnessed));
}

#[test]
fn a_witnessed_grant_that_lost_its_membership_record_is_rolled_back() {
    let (mut vault, worker) = Vault::published();
    vault.chain.grant(3);
    vault.append(&worker, vault.chain.suffix()).unwrap();
    sql(
        &worker,
        "UPDATE sync_epoch_map SET membership_record = NULL",
    );
    assert_eq!(vault.admit(&worker), Err(ROLLED_BACK));
    assert_eq!(vault.witnessed(), Some(vault.chain.mark()));
}

#[test]
fn a_bad_row_above_the_witnessed_prefix_is_corrupt_and_raises_nothing() {
    let (mut vault, worker) = Vault::published();
    let genesis_mark = vault.chain.mark();
    vault.chain.rotation(3);
    let mut torn = vault.chain.entries[1].clone();
    *torn.epoch_record.last_mut().unwrap() ^= 0x01;
    insert_row(&worker, &torn);
    assert_eq!(vault.admit(&worker), Err(EpochMapError::Corrupt));
    assert_eq!(rows(&worker), 1);
    assert_eq!(vault.witnessed(), Some(genesis_mark));
}

#[test]
fn oversized_records_are_not_loaded_preserved_or_appended() {
    use sync_core::membership::{MAX_EPOCH_RECORD_LEN, MAX_MEMBERSHIP_RECORD_LEN};
    for membership in [true, false] {
        let (mut vault, worker) = Vault::published();
        let root = vault.chain.mark();
        vault.chain.rotation(3);
        let mut offered = vault.chain.entries[1].clone();
        let statement = if membership {
            offered.membership_record = Some(vec![0; MAX_MEMBERSHIP_RECORD_LEN + 1]);
            "UPDATE sync_genesis SET membership_record = zeroblob(?1)"
        } else {
            offered.epoch_record = vec![0; MAX_EPOCH_RECORD_LEN + 1];
            "UPDATE sync_genesis SET epoch_record = zeroblob(?1)"
        };
        assert_eq!(
            vault.append(&worker, std::slice::from_ref(&offered)),
            Err(EpochMapError::Invalid)
        );
        assert_eq!(rows(&worker), 0);
        insert_row(&worker, &offered);
        assert_eq!(vault.admit(&worker), Err(EpochMapError::Corrupt));
        assert!(worker.capture_preservation().is_err());
        assert_eq!(rows(&worker), 1);
        assert_eq!(vault.witnessed(), Some(root));

        let (vault, worker) = Vault::published();
        let len = offered
            .membership_record
            .as_ref()
            .unwrap_or(&offered.epoch_record)
            .len();
        let conn = worker.read_connection().unwrap();
        conn.execute(statement, [i64::try_from(len).unwrap()])
            .unwrap();
        assert_eq!(
            sync_genesis::load(&conn),
            Err(sync_genesis::GenesisStoreError::Corrupt)
        );
        assert_eq!(vault.admit(&worker), Err(ROLLED_BACK));
        assert!(worker.capture_preservation().is_err());
        assert_eq!(vault.witnessed(), Some(vault.chain.mark()));
    }
}

#[test]
fn a_map_of_the_wrong_shape_is_corrupt_and_no_prefix_of_it_is_used() {
    // A second root beside the genesis.
    let (vault, worker) = Vault::published();
    insert_row(&worker, &vault.chain.entries[0]);
    assert_eq!(vault.admit(&worker), Err(EpochMapError::Corrupt));

    // A gap above the witnessed record.
    let (mut vault, worker) = Vault::published();
    vault.chain.rotation(3);
    vault.chain.rotation(4);
    insert_row(&worker, &vault.chain.entries[2]);
    assert_eq!(vault.admit(&worker), Err(EpochMapError::Corrupt));

    // A repeat of the genesis record filed as a new ordinal.
    let (vault, worker) = Vault::published();
    let mut repeat = vault.chain.entries[0].clone();
    repeat.ordinal = 2;
    repeat.membership_record = None;
    insert_row(&worker, &repeat);
    assert_eq!(vault.admit(&worker), Err(EpochMapError::Corrupt));

    // A genesis filed under this vault that names another.
    let dir = tempfile::tempdir().unwrap();
    let worker = DbWorker::open(dir.path().join("v.db"), KEY).unwrap();
    persist_genesis(&worker, &Chain::found([0x11; 16]));
    assert_eq!(
        worker.admit_sync(&MockWitness::new()),
        Err(EpochMapError::Corrupt)
    );
}

/// The founder was replaced by another vault's and row 2 is gone: the marked record is lost.
#[test]
fn a_foreign_founder_behind_an_advanced_witness_is_state_rolled_back() {
    let (mut vault, worker) = Vault::published();
    vault.chain.rotation(7);
    VerifiedStateGuard::new(&vault.witness)
        .record(&vault.chain.vault_id, &vault.chain.mark())
        .unwrap();
    let foreign = Chain::found([0x11; 16]);
    worker
        .read_connection()
        .unwrap()
        .execute(
            "UPDATE sync_genesis SET vault_id = ?1, membership_record = ?2, epoch_record = ?3",
            rusqlite::params![
                foreign.vault_id,
                foreign.entries[0].membership_record,
                foreign.entries[0].epoch_record
            ],
        )
        .unwrap();

    assert_eq!(vault.admit(&worker), Err(ROLLED_BACK));
    assert_eq!(
        worker.admit_sync(&MockWitness::new()),
        Err(EpochMapError::Corrupt),
        "no mark, so nothing is shown to be lost"
    );
    assert_eq!(rows(&worker), 0);
    assert_eq!(vault.witnessed(), Some(vault.chain.mark()));
}

#[test]
fn a_stored_suffix_on_an_unpublished_founder_is_corrupt_and_raises_nothing() {
    let (mut vault, worker) = Vault::persisted();
    let genesis_mark = vault.chain.mark();
    vault.chain.rotation(3);
    insert_row(&worker, &vault.chain.entries[1]);
    assert_eq!(vault.admit(&worker), Err(EpochMapError::Corrupt));
    assert_eq!(rows(&worker), 1);
    assert_eq!(vault.witnessed(), Some(genesis_mark));
}

#[test]
fn a_joined_root_loads_and_an_orphan_suffix_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let worker = DbWorker::open(dir.path().join("v.db"), KEY).unwrap();
    let mut chain = Chain::found(*worker.vault_id().unwrap().as_bytes());
    chain.rotation(2);
    let witness = MockWitness::new();
    VerifiedStateGuard::new(&witness)
        .record(&chain.vault_id, &chain.mark())
        .unwrap();

    insert_row(&worker, &chain.entries[1]);
    assert_eq!(worker.admit_sync(&witness), Err(ROLLED_BACK));
    assert_eq!(
        worker.admit_sync(&MockWitness::new()),
        Err(ROLLED_BACK),
        "a state the witness never saw"
    );

    insert_row(&worker, &chain.entries[0]);
    assert_eq!(
        worker.admit_sync(&witness).unwrap().mark(),
        Some(chain.mark())
    );
}

// ---- the append path ---------------------------------------------------------------------------

#[test]
fn an_exact_repeat_changes_nothing() {
    let (mut vault, worker) = Vault::published();
    vault.chain.rotation(3);
    vault.append(&worker, vault.chain.suffix()).unwrap();
    let map = vault.append(&worker, &vault.chain.entries).unwrap();
    assert_eq!(map.entries(), vault.chain.entries.as_slice());
    assert_eq!(rows(&worker), 1);
}

#[test]
fn a_batch_with_one_bad_record_writes_nothing() {
    let (mut vault, worker) = Vault::published();
    vault.chain.rotation(3);
    vault.chain.rotation(6);
    let good = vault.chain.entries[1].clone();
    let next = vault.chain.entries[2].clone();

    let gap = EpochMapEntry {
        ordinal: 4,
        ..next.clone()
    };
    let decreasing = EpochMapEntry {
        position: 2,
        ..next.clone()
    };
    let repeated = EpochMapEntry {
        ordinal: 3,
        ..good.clone()
    };
    let mut torn = next.clone();
    *torn.epoch_record.last_mut().unwrap() ^= 0x01;
    let coupled = EpochMapEntry {
        membership_record: vault.chain.entries[0].membership_record.clone(),
        ..next.clone()
    };
    let changed = EpochMapEntry {
        ordinal: 1,
        position: 0,
        ..next.clone()
    };
    for (label, bad) in [
        ("gap", gap),
        ("decreasing position", decreasing),
        ("a record repeated at a new ordinal", repeated),
        ("torn", torn),
        ("a membership record on a rotation", coupled),
        ("another record at a held ordinal", changed),
    ] {
        assert_eq!(
            vault.append(&worker, &[good.clone(), bad]),
            Err(EpochMapError::Invalid),
            "{label}"
        );
        assert_eq!(rows(&worker), 0, "{label}");
    }
}

#[test]
fn a_grant_without_its_membership_record_is_refused() {
    let (mut vault, worker) = Vault::published();
    vault.chain.grant(3);
    let mut bare = vault.chain.entries[1].clone();
    bare.membership_record = None;
    assert_eq!(vault.append(&worker, &[bare]), Err(EpochMapError::Invalid));
    assert_eq!(rows(&worker), 0);
}

#[test]
fn an_append_judged_on_an_older_map_is_stale() {
    let (mut vault, worker) = Vault::published();
    let old = vault.admit(&worker).unwrap();
    vault.chain.rotation(3);
    vault.append(&worker, vault.chain.suffix()).unwrap();
    assert_eq!(
        worker.append_epoch_records(&vault.witness, &old, vault.chain.suffix()),
        Err(EpochMapError::Stale)
    );
}

#[test]
fn an_append_judged_before_a_reopen_is_stale() {
    let (mut vault, worker) = Vault::published();
    let genesis_mark = vault.chain.mark();
    let old = vault.admit(&worker).unwrap();
    vault.chain.rotation(3);
    drop(worker);

    let worker = vault.open();
    assert_eq!(
        worker.append_epoch_records(&vault.witness, &old, vault.chain.suffix()),
        Err(EpochMapError::Stale)
    );
    assert_eq!(rows(&worker), 0);
    assert_eq!(vault.witnessed(), Some(genesis_mark));
    vault.append(&worker, vault.chain.suffix()).unwrap();
    assert_eq!(rows(&worker), 1);
}

#[test]
fn a_write_that_fails_mid_batch_keeps_no_row_and_no_mark() {
    let (mut vault, worker) = Vault::published();
    let genesis_mark = vault.chain.mark();
    vault.chain.rotation(3);
    vault.chain.rotation(6);
    // The second insert of the batch fails, after the first has run.
    sql(
        &worker,
        "CREATE TRIGGER fail_second BEFORE INSERT ON sync_epoch_map WHEN NEW.ordinal = 3
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    );
    assert_eq!(
        vault.append(&worker, vault.chain.suffix()),
        Err(EpochMapError::Unavailable)
    );
    assert_eq!(rows(&worker), 0);
    assert_eq!(vault.witnessed(), Some(genesis_mark));

    sql(&worker, "DROP TRIGGER fail_second");
    vault.append(&worker, vault.chain.suffix()).unwrap();
    assert_eq!(rows(&worker), 2);
    assert_eq!(vault.witnessed(), Some(vault.chain.mark()));
}

#[test]
fn only_a_published_founder_or_a_joined_root_is_extended() {
    let (mut vault, worker) = Vault::persisted();
    vault.chain.rotation(3);
    assert_eq!(
        vault.append(&worker, vault.chain.suffix()),
        Err(EpochMapError::NotExtendable)
    );

    let dir = tempfile::tempdir().unwrap();
    let empty = DbWorker::open(dir.path().join("v.db"), KEY).unwrap();
    let witness = MockWitness::new();
    let basis = empty.admit_sync(&witness).unwrap();
    assert_eq!(
        empty.append_epoch_records(&witness, &basis, &vault.chain.entries),
        Err(EpochMapError::NotExtendable)
    );
}

// ---- chain refresh through `getChain` ----------------------------------------------------------

/// A service that gives one answer.
struct Service(Vec<u8>);

impl Transport for Service {
    fn send(&self, _: &Request<'_>) -> Result<Response<'_>, TransportError> {
        Ok(Response {
            status: 200,
            retry_after: None,
            body: Box::new(self.0.as_slice()),
        })
    }
}

fn record_id(record: &[u8]) -> [u8; 32] {
    SignedRecord::parse(record, MAX_EPOCH_BODY).unwrap().id()
}

fn memberships_of(entries: &[EpochMapEntry]) -> Vec<Vec<u8>> {
    entries
        .iter()
        .filter_map(|e| e.membership_record.clone())
        .collect()
}

fn epochs_of(entries: &[EpochMapEntry]) -> Vec<(u64, Vec<u8>)> {
    entries
        .iter()
        .map(|e| (e.position, e.epoch_record.clone()))
        .collect()
}

/// Fetch these records with the wire client and offer them to the vault.
fn refresh_with<W: RollbackWitness>(
    vault: &Vault,
    worker: &DbWorker,
    witness: &W,
    memberships: &[Vec<u8>],
    epochs: &[(u64, Vec<u8>)],
) -> Result<VerifiedEpochMap, ChainRefreshError> {
    let head: String = record_id(memberships.last().unwrap())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let answer = serde_json::json!({
        "membership_head": head,
        "membership": memberships.iter().zip(1_u64..).map(|(record, version)| serde_json::json!({
            "version": version.to_string(),
            "record": URL_SAFE_NO_PAD.encode(record),
        })).collect::<Vec<_>>(),
        "epochs": epochs.iter().zip(1_u64..).map(|((position, record), ordinal)| serde_json::json!({
            "ordinal": ordinal.to_string(),
            "position": position.to_string(),
            "key_epoch": "1",
            "record": URL_SAFE_NO_PAD.encode(record),
        })).collect::<Vec<_>>(),
    });
    let service = Service(serde_json::to_vec(&answer).unwrap());
    let fetched = SyncClient::new(service)
        .get_chain(
            &Credential::new("synthetic".into()),
            &vault.chain.vault_id,
            0,
            0,
        )
        .unwrap();
    let memberships: Vec<&[u8]> = fetched
        .membership
        .iter()
        .map(|m| m.record.as_slice())
        .collect();
    let epochs: Vec<(u64, &[u8])> = fetched
        .epochs
        .iter()
        .map(|e| (e.position, e.record.as_slice()))
        .collect();
    worker.refresh_chain(
        witness,
        FetchedChain {
            memberships: &memberships,
            epochs: &epochs,
        },
    )
}

fn refresh(
    vault: &Vault,
    worker: &DbWorker,
    served: &[EpochMapEntry],
) -> Result<VerifiedEpochMap, ChainRefreshError> {
    refresh_with(
        vault,
        worker,
        &vault.witness,
        &memberships_of(served),
        &epochs_of(served),
    )
}

/// The records `change` would have produced had it followed the genesis instead.
fn rival(chain: &mut Chain, change: fn(&mut Chain)) -> Vec<EpochMapEntry> {
    let (state, entries) = (chain.state.clone(), chain.entries.clone());
    let genesis = entries[0].clone();
    chain.state = extend(
        &VerifiedState::empty(chain.vault_id),
        &[genesis.membership_record.as_deref().unwrap()],
        &[&genesis.epoch_record],
    )
    .unwrap();
    chain.entries = vec![genesis];
    change(chain);
    let other = std::mem::replace(&mut chain.entries, entries);
    chain.state = state;
    other
}

/// A published vault that holds `change`, closed.
fn holding(change: fn(&mut Chain)) -> Vault {
    let (mut vault, worker) = Vault::published();
    change(&mut vault.chain);
    vault.append(&worker, vault.chain.suffix()).unwrap();
    vault
}

/// The failed gate released no state (the error carries none), wrote no row and moved no mark.
fn assert_untouched(vault: &Vault, worker: &DbWorker, held: (i64, Option<VerifiedMark>)) {
    assert_eq!((rows(worker), vault.witnessed()), held);
}

#[test]
fn a_reopened_vault_takes_a_longer_verified_chain_and_marks_it() {
    let mut vault = holding(|c| c.grant(3));
    vault.chain.rotation(7);
    vault.chain.cutover(12);

    let worker = vault.open();
    let map = refresh(&vault, &worker, &vault.chain.entries).unwrap();
    assert_eq!(map.entries(), vault.chain.entries.as_slice());
    assert_eq!(vault.witnessed(), Some(vault.chain.mark()));
    drop(worker);

    // The same answer again, after another reopen, adds nothing.
    let worker = vault.open();
    let again = refresh(&vault, &worker, &vault.chain.entries).unwrap();
    assert_eq!(again.mark(), Some(vault.chain.mark()));
    assert_eq!(rows(&worker), 3);
}

#[test]
fn a_refresh_releases_nothing_until_the_mark_is_raised_and_recovers_after_a_crash() {
    for lands in [false, true] {
        let mut vault = holding(|c| c.grant(3));
        vault.chain.rotation(7);
        let worker = vault.open();
        let failing = FailingWitness {
            inner: &vault.witness,
            lands,
        };
        assert_eq!(
            refresh_with(
                &vault,
                &worker,
                &failing,
                &memberships_of(&vault.chain.entries),
                &epochs_of(&vault.chain.entries),
            ),
            Err(ChainRefreshError::Map(EpochMapError::Verified(
                VerifiedStateError::Witness(WitnessError::Unavailable)
            ))),
        );
        assert_eq!(rows(&worker), 2, "persisted before the mark");
        drop(worker);

        let worker = vault.open();
        let map = refresh(&vault, &worker, &vault.chain.entries).unwrap();
        assert_eq!(map.mark(), Some(vault.chain.mark()));
        assert_eq!(vault.witnessed(), Some(vault.chain.mark()));
    }
}

#[test]
fn an_older_view_is_not_used_and_a_later_full_one_is() {
    let vault = holding(|c| {
        c.grant(3);
        c.rotation(7);
    });
    let held = (2, Some(vault.chain.mark()));
    let worker = vault.open();
    let all = &vault.chain.entries;
    for end in [1, 2] {
        assert_eq!(
            refresh(&vault, &worker, &all[..end]),
            Err(ChainRefreshError::Older),
            "{end} epoch records"
        );
        assert_untouched(&vault, &worker, held);
    }
    // The membership chain has arrived and its epoch record has not.
    assert_eq!(
        refresh_with(
            &vault,
            &worker,
            &vault.witness,
            &memberships_of(all),
            &epochs_of(&all[..1]),
        ),
        Err(ChainRefreshError::Older)
    );
    assert_untouched(&vault, &worker, held);
    assert!(refresh(&vault, &worker, all).is_ok());
}

#[test]
fn a_verified_rival_record_is_a_fork() {
    type Change = fn(&mut Chain);
    let cases: [(&str, Change, Change); 5] = [
        ("another rotation", |c| c.rotation(3), |c| c.rotation(3)),
        (
            "a longer rival",
            |c| c.rotation(3),
            |c| {
                c.rotation(3);
                c.rotation(9);
            },
        ),
        (
            "a shorter rival",
            |c| {
                c.rotation(3);
                c.rotation(9);
            },
            |c| c.rotation(3),
        ),
        (
            "a grant where a rotation is held",
            |c| c.rotation(3),
            |c| c.grant(3),
        ),
        (
            "a rotation where a grant is held",
            |c| c.grant(3),
            |c| c.rotation(3),
        ),
    ];
    for (label, mine, theirs) in cases {
        let mut vault = holding(mine);
        let other = rival(&mut vault.chain, theirs);
        let worker = vault.open();
        let held = (rows(&worker), vault.witnessed());
        let result = refresh(&vault, &worker, &other);
        assert!(
            matches!(&result, Err(ChainRefreshError::Fork(e)) if e.halts_sync()),
            "{label}: {result:?}"
        );
        assert_untouched(&vault, &worker, held);
    }
}

#[test]
fn a_fork_is_found_past_an_invalid_record_and_in_a_lone_membership_or_genesis() {
    let mut vault = holding(|c| c.grant(3));
    let grant = rival(&mut vault.chain, |c| c.grant(3));
    let rotation = rival(&mut vault.chain, |c| c.rotation(3));
    let mut torn = rival(&mut vault.chain, |c| c.rotation(3))[1].clone();
    *torn.epoch_record.last_mut().unwrap() ^= 0x01;
    let genesis = create_genesis_with(
        vault.chain.vault_id,
        [0xa1; 16],
        &vault.chain.keys,
        1_700_000_009,
        &vault.chain.epoch_key,
        &vault.chain.tag_secret,
    )
    .unwrap();

    let worker = vault.open();
    let held = (1, vault.witnessed());
    let root = &vault.chain.entries[..1];
    for (label, memberships, epochs) in [
        (
            "after an invalid record",
            memberships_of(root),
            epochs_of(&[root[0].clone(), torn, rotation[1].clone()]),
        ),
        (
            "a membership record without its epoch record",
            memberships_of(&grant),
            epochs_of(root),
        ),
        (
            "a second genesis by the founder",
            vec![genesis.membership],
            vec![(0, genesis.epoch)],
        ),
    ] {
        let result = refresh_with(&vault, &worker, &vault.witness, &memberships, &epochs);
        assert!(
            matches!(result, Err(ChainRefreshError::Fork(_))),
            "{label}: {result:?}"
        );
        assert_untouched(&vault, &worker, held);
    }
}

#[test]
fn an_answer_that_is_merely_wrong_is_refused_without_a_halt() {
    let mut vault = holding(|c| c.rotation(3));
    let worker = vault.open();
    let held = (1, vault.witnessed());

    let mut torn = vault.chain.entries.clone();
    *torn[1].epoch_record.last_mut().unwrap() ^= 0x01;
    let mut moved = vault.chain.entries.clone();
    moved[1].position = 4;
    let foreign = Chain::found(vault.chain.vault_id).entries;
    vault.chain.rotation(9);
    let mut moved_under_a_suffix = vault.chain.entries.clone();
    moved_under_a_suffix[1].position = 4;

    for (label, served) in [
        ("a bad signature", torn),
        ("a held record at another position", moved),
        ("a self-signed chain of someone else", foreign),
        ("a moved record under a new one", moved_under_a_suffix),
    ] {
        assert_eq!(
            refresh(&vault, &worker, &served),
            Err(ChainRefreshError::Invalid),
            "{label}"
        );
        assert_untouched(&vault, &worker, held);
    }
}

#[test]
fn a_lost_record_stays_rolled_back_whatever_the_service_holds() {
    for ordinal in [2_i64, 3] {
        let vault = holding(|c| {
            c.rotation(3);
            c.rotation(9);
        });
        let worker = vault.open();
        sql(
            &worker,
            &format!("DELETE FROM sync_epoch_map WHERE ordinal >= {ordinal}"),
        );
        drop(worker);

        let worker = vault.open();
        let held = (ordinal - 2, Some(vault.chain.mark()));
        assert_eq!(
            refresh(&vault, &worker, &vault.chain.entries),
            Err(ChainRefreshError::Map(ROLLED_BACK))
        );
        assert_untouched(&vault, &worker, held);
    }
}

#[test]
fn a_refresh_enables_nothing_and_founds_nothing() {
    let (mut vault, worker) = Vault::persisted();
    let genesis_mark = vault.chain.mark();
    vault.chain.rotation(3);
    drop(worker);

    let worker = vault.open();
    let not_extendable = Err(ChainRefreshError::Map(EpochMapError::NotExtendable));
    assert_eq!(
        refresh(&vault, &worker, &vault.chain.entries),
        not_extendable
    );
    assert_untouched(&vault, &worker, (0, Some(genesis_mark)));

    let dir = tempfile::tempdir().unwrap();
    let empty = DbWorker::open(dir.path().join("v.db"), KEY).unwrap();
    vault.chain = Chain::found(*empty.vault_id().unwrap().as_bytes());
    vault.witness = MockWitness::new();
    assert_eq!(
        refresh(&vault, &empty, &vault.chain.entries),
        not_extendable
    );
    assert_untouched(&vault, &empty, (0, None));
}

/// A rival pair inside the answer itself: neither record is held, and a record that does not
/// verify beside them hides neither.
#[test]
fn two_new_records_that_follow_one_record_are_a_fork() {
    let (mut vault, worker) = Vault::published();
    let ahead = rival(&mut vault.chain, |c| {
        c.rotation(3);
        c.rotation(4);
    });
    let rotation = rival(&mut vault.chain, |c| c.rotation(5))[1].clone();
    let grant = rival(&mut vault.chain, |c| c.grant(5))[1].clone();
    let (genesis, first) = (ahead[0].clone(), ahead[1].clone());
    let mut torn = ahead[2].clone();
    *torn.epoch_record.last_mut().unwrap() ^= 0x01;
    drop(worker);

    let worker = vault.open();
    let held = (0, vault.witnessed());
    for (label, other) in [("a rotation", rotation), ("a grant", grant)] {
        for between in [None, Some(torn.clone())] {
            let torn_between = between.is_some();
            let mut served = vec![genesis.clone(), first.clone()];
            served.extend(between);
            served.push(other.clone());
            let result = refresh(&vault, &worker, &served);
            assert!(
                matches!(&result, Err(ChainRefreshError::Fork(e)) if e.halts_sync()),
                "{label}, torn record between: {torn_between}: {result:?}"
            );
            assert_untouched(&vault, &worker, held);
        }
        // The same pair with the second record unauthenticated is only a bad answer.
        let mut unsigned = other;
        *unsigned.epoch_record.last_mut().unwrap() ^= 0x01;
        let served = [genesis.clone(), first.clone(), unsigned];
        assert_eq!(
            refresh(&vault, &worker, &served),
            Err(ChainRefreshError::Invalid),
            "{label}, torn second record"
        );
        assert_untouched(&vault, &worker, held);
    }
}

#[test]
fn two_new_membership_records_at_one_version_are_a_fork_past_an_invalid_one() {
    let (mut vault, worker) = Vault::published();
    let first = rival(&mut vault.chain, |c| c.grant(3));
    let second = rival(&mut vault.chain, |c| c.grant(3));
    let third = rival(&mut vault.chain, |c| c.grant(3));
    let mut torn = third[1].membership_record.clone().unwrap();
    *torn.last_mut().unwrap() ^= 0x01;
    let mut memberships = memberships_of(&first);
    memberships.push(torn);
    memberships.push(second[1].membership_record.clone().unwrap());
    let ids: std::collections::BTreeSet<_> = memberships.iter().map(|m| record_id(m)).collect();
    assert_eq!(ids.len(), memberships.len());
    drop(worker);

    let worker = vault.open();
    let held = (0, vault.witnessed());
    let epochs = epochs_of(&first[..1]);
    let result = refresh_with(&vault, &worker, &vault.witness, &memberships, &epochs);
    assert!(
        matches!(&result, Err(ChainRefreshError::Fork(e)) if e.halts_sync()),
        "{result:?}"
    );
    assert_untouched(&vault, &worker, held);
}

/// The service omits A in G -> A -> {B,C}. Authentication at the named membership
/// head does not depend on having A, even when that head also arrived in this fetch.
#[test]
fn siblings_after_an_omitted_epoch_still_prove_a_fork() {
    for new_head in [false, true] {
        let (mut vault, worker) = Vault::published();
        drop(worker);
        let chain = &mut vault.chain;
        if new_head {
            chain.grant(2);
        } else {
            chain.rotation(2);
        }
        let memberships = memberships_of(&chain.entries);
        let state = chain.state.clone();
        chain.rotation(3);
        let b = chain.entries.pop().unwrap().epoch_record;
        chain.state = state;
        chain.rotation(4);
        let c = chain.entries[2].epoch_record.clone();
        let mut epochs = epochs_of(&chain.entries[..1]);
        epochs.extend([(3, b), (4, c)]);
        let worker = vault.open();
        let held = (0, vault.witnessed());
        let fetch = |records: &[(u64, Vec<u8>)]| {
            refresh_with(&vault, &worker, &vault.witness, &memberships, records)
        };
        assert_eq!(
            fetch(&epochs),
            Err(ChainRefreshError::Fork(ChainError::EpochEquivocation {
                accepted: record_id(&epochs[1].1),
                conflicting: record_id(&epochs[2].1),
            }))
        );
        assert_untouched(&vault, &worker, held);
        for at in [1, 2] {
            let mut torn = epochs.clone();
            *torn[at].1.last_mut().unwrap() ^= 1;
            assert_eq!(fetch(&torn), Err(ChainRefreshError::Invalid));
            assert_untouched(&vault, &worker, held);
        }
    }
}

/// Another founder signing two records of its own chain has no authority over this one.
#[test]
fn a_foreign_founders_own_fork_is_refused_without_a_halt() {
    let (vault, worker) = Vault::published();
    let mut foreign = Chain::found(vault.chain.vault_id);
    let mut served = rival(&mut foreign, |c| c.rotation(3));
    served.push(rival(&mut foreign, |c| c.rotation(3))[1].clone());
    drop(worker);

    let worker = vault.open();
    let held = (0, vault.witnessed());
    assert_eq!(
        refresh(&vault, &worker, &served),
        Err(ChainRefreshError::Invalid)
    );
    assert_untouched(&vault, &worker, held);
}
