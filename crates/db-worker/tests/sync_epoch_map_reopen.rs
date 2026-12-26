//! What the vault can rebuild of its per-position epoch record map after a reopen
//! (personal-cfo-elciw; `vault-format.md` C.6 freshness rule 5).
//!
//! **This pins a gap, not a wanted behaviour.** The only epoch record the schema can hold is the
//! genesis one, in the `sync_genesis` singleton, and no table holds a later record or the log
//! position of any record. A device whose witness mark names a second epoch record therefore reads
//! as rolled back on the next open, although nothing was restored. The fetch of the chain cannot
//! close this: a fetched record or count is not the persisted map. A change that adds durable
//! storage for the map has to replace this test with the reopen cases it enables.

use db_worker::sync_genesis::{self, GenesisStoreError};
use db_worker::DbWorker;
use platform_mock::MockWitness;
use platform_traits::{RollbackWitness, VerifiedMark};
use sync_core::membership::verify_chain;
use vault_crypto::sync_counter::{verified_mark_of, VerifiedStateError, VerifiedStateGuard};
use vault_crypto::sync_keys::DeviceKeys;
use vault_crypto::sync_records::{
    create_genesis_with, create_key_changing, fresh_epoch_key, fresh_tag_secret,
};

const KEY: &str = "correct horse battery staple";
const VAULT: [u8; 16] = [0x11; 16];
const NOW: &str = "2026-12-26T00:00:00+00:00";

fn loaded(worker: &DbWorker) -> Option<VerifiedMark> {
    worker
        .write_sync_state(|tx| sync_genesis::loaded_verified_mark(tx))
        .unwrap()
}

#[test]
fn a_second_epoch_record_has_no_durable_place_and_reads_as_rolled_back_after_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.db");
    let witness = MockWitness::new();
    let guard = VerifiedStateGuard::new(&witness);

    let keys = DeviceKeys::generate().unwrap();
    let epoch_key = fresh_epoch_key(VAULT, 1).unwrap();
    let tag_secret = fresh_tag_secret().unwrap();
    let genesis = create_genesis_with(
        VAULT,
        [0xa1; 16],
        &keys,
        1_700_000_000,
        &epoch_key,
        &tag_secret,
    )
    .unwrap();
    let first = verify_chain(
        &VAULT,
        &[genesis.membership.as_slice()],
        &[genesis.epoch.as_slice()],
    )
    .unwrap();
    // A rotation: a second epoch record, under the same membership head.
    let rotation = create_key_changing(&first, &keys, None, &tag_secret, 1_700_000_001).unwrap();
    let second = verify_chain(
        &VAULT,
        &[genesis.membership.as_slice()],
        &[genesis.epoch.as_slice(), rotation.epoch.as_slice()],
    )
    .unwrap();
    let second_mark = verified_mark_of(&second, 2).unwrap();

    {
        let worker = DbWorker::open(&path, KEY).unwrap();
        guard.begin(&VAULT).unwrap();
        worker
            .write_sync_state(|tx| {
                sync_genesis::persist(tx, &VAULT, &genesis.membership, &genesis.epoch, NOW)
            })
            .unwrap();
        guard.record(&VAULT, &loaded(&worker).unwrap()).unwrap();

        // The one writer of epoch records refuses a second one.
        assert_eq!(
            worker.write_sync_state(|tx| {
                sync_genesis::persist(tx, &VAULT, &genesis.membership, &rotation.epoch, NOW)
            }),
            Err(GenesisStoreError::Conflict)
        );
        // A device that accepted the rotation marks both records before it uses them. No
        // production code does this yet.
        guard.record(&VAULT, &second_mark).unwrap();
    }

    let worker = DbWorker::open(&path, KEY).unwrap();
    let reopened = loaded(&worker).expect("the genesis is still persisted");
    assert_eq!(reopened.positioned_records, 1, "only the genesis record");
    assert_eq!(reopened.epoch_head_id, first.epoch_head_id());
    assert_eq!(witness.verified_mark(&VAULT), Ok(Some(second_mark)));
    assert_eq!(
        guard.check(&VAULT, Some(&reopened)),
        Err(VerifiedStateError::StateRolledBack)
    );
}
