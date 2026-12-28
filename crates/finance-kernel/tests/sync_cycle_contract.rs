//! Restart and reopen contract for the Sync cycle (personal-cfo-elciw), rows R1 to R4, over what
//! is on main: `getChain` through the real client, `DbWorker::refresh_chain` and `admit_sync`, a
//! founder vault reopened from disk, an independent witness and a recording service. Test only.
//!
//! WHAT A PASS DOES NOT SHOW. The fetch-then-refresh order is this test's own: no production code
//! drives it, so nothing here shows that a cycle is restart-safe. A "restart" drops every handle
//! and opens the vault again in the same process; no process is killed and no power is cut.
//!
//! GAPS ON MAIN. A test named `gap_...` pins today's behaviour and must be revised by the change
//! that closes it.
//! - R1: `sync_cycle` calls neither `admit_sync` nor `refresh_chain`, so "no request on a bad
//!   mark" cannot be observed through it. Only the unarmed and denied-permit cases go through it.
//!   "Fresh enrollment" after `NonceStateLost` is a caller's decision that does not exist yet.
//! - R2: `RemoteLog` knows a marker by record id alone (`gap_` below). The service's `key_epoch`
//!   label is not compared with the record's (`gap_` below).
//! - R3: a key change records no lost-attachment set (`vault-format.md` C.7), so "no partial lost
//!   set" has nothing to inspect.
//! - R4: settlement, custody, the recorder and promotion are not on main, so none of the cuts
//!   between them, a `HeadMoved` retry or the discard of a losing attempt is exercised. The wire
//!   client cannot publish a cutover or a rotation (`gap_` below).
//! - R4: the second device is a joined root written directly into the map over a fresh vault, not
//!   a bootstrapped replica: it has no distinct custody, applied history or base image.
//! - A fork is returned and not saved (rows S and R7), so the fork cases here show only that
//!   nothing is adopted in the process that saw it.

mod cycle_fixture;

use cycle_fixture::*;
use db_worker::sync_chain_refresh::ChainRefreshError;
use db_worker::sync_epoch_map::{EpochMapEntry, EpochMapError, VerifiedEpochMap};
use db_worker::sync_loop::{CycleService, ServiceStop, Stop};
use db_worker::sync_push::{LogError, LogService, PushDevice};
use db_worker::sync_register::SqliteRegisterStore;
use db_worker::DbWorker;
use finance_kernel::sync_remote::RemoteLog;
use finance_kernel::VaultController;
use platform_mock::MockWitness;
use platform_traits::{CounterContext, RollbackWitness, VerifiedMark, WitnessError};
use serde_json::json;
use sync_client::{Caller, ClientError, InvalidRequest, Method};
use sync_core::membership::VerifiedState;
use vault_crypto::sync_counter::{
    CounterRegister, LostReason, NonceError, VerifiedStateError, VerifiedStateGuard,
};
use vault_crypto::sync_keys::DeviceKeys;
use vault_crypto::sync_records::accept_records;

/// A refusal names neither the credential nor the passphrase, and no record bytes.
fn assert_refused(
    result: Result<VerifiedEpochMap, ChainRefreshError>,
    expected: ChainRefreshError,
) {
    let error = result.unwrap_err();
    assert_eq!(error, expected);
    let shown = format!("{error} {error:?}");
    assert!(!shown.contains(TOKEN) && !shown.contains(PASSPHRASE));
    assert!(shown.len() < 200, "{shown}");
}

fn chain_requests(service: &Service) -> usize {
    let requests = service.requests();
    assert!(requests.iter().all(|(method, path)| {
        *method == Method::Get && path.ends_with("/chain?after_version=0&after_ordinal=0")
    }));
    requests.len()
}

// ---- R1: nothing dependent without a map and its witness ---------------------------------------

#[test]
fn r1_an_unarmed_vault_and_a_denied_permit_send_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut vault = VaultController::open(dir.path().join("vault.db"));
    vault.create(PASSPHRASE.as_bytes()).unwrap();
    let (founder, genesis) = Founder::new([0x11; 16]);
    let chain = state_of(founder.vault_id, &genesis);
    let device = PushDevice {
        device_id: FOUNDER_DEVICE,
        keys: &founder.keys,
        epoch_key: &founder.epoch_key,
        tag_secret: &founder.tag_secret,
        chain: &chain,
    };
    let service = Service::serving(&genesis);
    let witness = MockWitness::new();

    for (permit, stop) in [(false, Stop::Off), (true, Stop::NotSetUp)] {
        let ended = vault.sync_cycle(&service, credential(), &device, &witness, &|| permit);
        assert_eq!(ended, Err(stop));
    }
    assert!(service.requests().is_empty());
    assert!(witness.mark_log().is_empty());
}

#[test]
fn r1_a_vault_without_a_map_takes_nothing_from_the_service() {
    let (dir, worker, vault_id) = new_vault();
    let (_, genesis) = Founder::new(vault_id);
    let service = Service::serving(&genesis);
    let witness = MockWitness::new();

    assert!(worker.admit_sync(&witness).unwrap().entries().is_empty());
    assert_refused(
        refresh(&worker, &witness, &service),
        ChainRefreshError::Map(EpochMapError::NotExtendable),
    );
    drop(worker);

    let worker = open(&dir);
    assert_eq!(map_rows(&worker), 0);
    assert_eq!(witness.verified_mark(&vault_id).unwrap(), None);
}

#[test]
fn r1_another_vaults_chain_is_refused_and_writes_nothing() {
    let (vault, worker) = Published::new();
    let (other, _other_worker) = Published::new();
    let chain = Service::serving(&other.genesis)
        .get_chain(&other.vault_id())
        .unwrap();
    let mark = vault.mark();

    assert_refused(
        offer(&worker, &vault.witness, &chain),
        ChainRefreshError::Invalid,
    );
    assert_eq!((map_rows(&worker), vault.mark()), (0, mark));
}

#[test]
fn r1_a_missing_ahead_or_divergent_mark_is_rolled_back_and_a_fetch_heals_nothing() {
    let (vault, worker) = Published::new();
    drop(worker);
    let held = vault.mark().unwrap();
    let longer = vault
        .founder
        .grant(&vault.genesis, &DeviceKeys::generate().unwrap(), 5);
    let service = Service::serving(&longer);
    let ahead = mark_of(vault.vault_id(), &longer);
    let divergent = VerifiedMark {
        epoch_head_id: Some([9; 32]),
        ..held
    };

    for (label, mark) in [
        ("missing", None),
        ("ahead", Some(ahead)),
        ("divergent", Some(divergent)),
    ] {
        match mark {
            Some(mark) => vault.witness.force_mark(&vault.vault_id(), mark),
            None => vault.witness.forget_mark(&vault.vault_id()),
        }
        let worker = vault.open();
        assert_eq!(
            worker.admit_sync(&vault.witness),
            Err(ROLLED_BACK),
            "{label}"
        );
        assert_refused(
            refresh(&worker, &vault.witness, &service),
            ChainRefreshError::Map(ROLLED_BACK),
        );
        assert_eq!(map_rows(&worker), 0, "{label}");
        assert_eq!(
            vault.witness.verified_mark(&vault.vault_id()).unwrap(),
            mark,
            "{label}: the witness is not reset"
        );
    }
}

#[test]
fn r1_a_longer_replaced_prefix_is_rolled_back() {
    let (vault, worker) = Published::new();
    let replaced = vault
        .founder
        .rotate(&vault.founder.rotate(&vault.genesis, 3), 6);
    refresh(&worker, &vault.witness, &Service::serving(&replaced)).unwrap();
    drop(worker);

    // A witness that saw a shorter history which the longer map does not contain.
    let seen = vault
        .founder
        .grant(&vault.genesis, &DeviceKeys::generate().unwrap(), 5);
    let witness = MockWitness::new();
    let mark = mark_of(vault.vault_id(), &seen);
    VerifiedStateGuard::new(&witness)
        .record(&vault.vault_id(), &mark)
        .unwrap();

    let worker = vault.open();
    assert_eq!(worker.admit_sync(&witness), Err(ROLLED_BACK));
    assert_refused(
        refresh(&worker, &witness, &Service::serving(&seen)),
        ChainRefreshError::Map(ROLLED_BACK),
    );
    assert_eq!(map_rows(&worker), 2);
    assert_eq!(
        witness.verified_mark(&vault.vault_id()).unwrap(),
        Some(mark)
    );
}

#[test]
fn r1_an_unavailable_witness_admits_nothing() {
    let (vault, worker) = Published::new();
    drop(worker);
    let mark = vault.mark();
    let longer = vault.founder.rotate(&vault.genesis, 3);
    let unavailable =
        EpochMapError::Verified(VerifiedStateError::Witness(WitnessError::Unavailable));

    vault.witness.set_unavailable(true);
    let worker = vault.open();
    assert_eq!(worker.admit_sync(&vault.witness), Err(unavailable));
    assert_refused(
        refresh(&worker, &vault.witness, &Service::serving(&longer)),
        ChainRefreshError::Map(unavailable),
    );
    assert_eq!(map_rows(&worker), 0);
    vault.witness.set_unavailable(false);
    assert_eq!(vault.mark(), mark);
}

#[test]
fn r1_lost_counter_continuity_stays_nonce_state_lost_across_reopen() {
    let (vault, worker) = Published::new();
    let context = CounterContext {
        vault_id: vault.vault_id(),
        key_epoch: 1,
        fingerprint: *vault.founder.keys.public().fingerprint.as_bytes(),
        object_type: 1,
    };
    let store = SqliteRegisterStore::new(&worker);
    let _reserved = CounterRegister::new(&store, &vault.witness)
        .reserve(&context)
        .unwrap();
    drop(worker);

    for (reason, lose) in [
        (LostReason::RegisterBehindWitness, true),
        (LostReason::WitnessMissing, false),
    ] {
        if lose {
            vault.witness.force_counter(&context, 9);
        } else {
            vault.witness.forget_counter(&context);
        }
        for _ in 0..2 {
            let worker = vault.open();
            let store = SqliteRegisterStore::new(&worker);
            assert_eq!(
                CounterRegister::new(&store, &vault.witness).check(&context),
                Err(NonceError::NonceStateLost(reason))
            );
        }
    }
}

#[test]
fn r1_a_prefix_ahead_of_the_mark_is_recorded_only_when_all_of_it_verifies() {
    let (vault, worker) = Published::new();
    let genesis_mark = vault.mark().unwrap();
    let longer = vault
        .founder
        .grant(&vault.genesis, &DeviceKeys::generate().unwrap(), 5);
    refresh(&worker, &vault.witness, &Service::serving(&longer)).unwrap();
    vault.witness.force_mark(&vault.vault_id(), genesis_mark);
    // A row above the good ones that is not a record.
    sql(
        &worker,
        "INSERT INTO sync_epoch_map (ordinal, position_be, epoch_record, membership_record)
         VALUES (3, zeroblob(8), X'00', NULL)",
    );
    drop(worker);

    let worker = vault.open();
    assert_eq!(
        worker.admit_sync(&vault.witness),
        Err(EpochMapError::Corrupt)
    );
    assert_eq!(vault.mark(), Some(genesis_mark));
    sql(&worker, "DELETE FROM sync_epoch_map WHERE ordinal = 3");
    drop(worker);

    let worker = vault.open();
    worker.admit_sync(&vault.witness).unwrap();
    assert_eq!(vault.mark(), Some(mark_of(vault.vault_id(), &longer)));
}

// ---- R2: a grant at seq 5 -----------------------------------------------------------------------

#[test]
fn r2_a_grant_at_five_is_one_durable_row_and_mark_with_no_seq_movement() {
    let (vault, worker) = Published::new();
    create_accounts(&worker, 5);
    // Five positions applied.
    sql(
        &worker,
        "INSERT INTO sync_position (singleton, snapshot_root, next_to_apply) VALUES (1, NULL, 6)",
    );
    let work = local_work(&worker);
    let joiner = DeviceKeys::generate().unwrap();
    let granted = vault.founder.grant(&vault.genesis, &joiner, 5);
    let service = Service::serving(&granted);
    let marks = vault.witness.mark_log().len();

    let map = refresh(&worker, &vault.witness, &service).unwrap();
    assert_eq!(map.entries(), granted.as_slice());
    assert_eq!(map.state().key_epoch(), 1);
    assert!(map
        .state()
        .authorized_member_at_version(&SECOND_DEVICE, 1)
        .is_none());
    assert!(map
        .state()
        .authorized_member_at_version(&SECOND_DEVICE, 2)
        .is_some());
    assert_eq!(map.entry_for_seq(5).map(|row| row.ordinal), Some(1));
    assert_eq!(map.entry_for_seq(6).map(|row| row.ordinal), Some(2));
    assert_eq!(map_rows(&worker), 1);
    assert_eq!(local_work(&worker), work);
    assert_eq!(vault.mark(), Some(mark_of(vault.vault_id(), &granted)));
    assert_eq!(vault.witness.mark_log().len(), marks + 1);
    drop(map);
    drop(worker);

    // The same answer after each of two reopens.
    for _ in 0..2 {
        let worker = vault.open();
        assert_eq!(local_work(&worker), work);
        let again = refresh(&worker, &vault.witness, &service).unwrap();
        assert_eq!(again.entries(), granted.as_slice());
        assert_eq!(map_rows(&worker), 1);
        assert_eq!(local_work(&worker), work);
        assert_eq!(vault.witness.mark_log().len(), marks + 1);
    }
    assert_eq!(chain_requests(&service), 3);
}

/// A published vault reopened with a grant at position 5 in its map.
fn granted() -> (Published, DbWorker, VerifiedState, [u8; 32]) {
    let (vault, worker) = Published::new();
    let rows = vault
        .founder
        .grant(&vault.genesis, &DeviceKeys::generate().unwrap(), 5);
    refresh(&worker, &vault.witness, &Service::serving(&rows)).unwrap();
    drop(worker);
    let worker = vault.open();
    let state = worker.admit_sync(&vault.witness).unwrap().state().clone();
    let marker = record_id(&rows[1].epoch_record);
    (vault, worker, state, marker)
}

#[test]
fn r2_the_epoch_only_page_ends_without_a_position_and_may_be_read_again() {
    let (_vault, worker, state, marker) = granted();
    let work = local_work(&worker);
    let service = Service::default();
    service.queue_page(marker_page(5, false, &[(5, 2, marker)]));
    service.queue_page(marker_page(5, false, &[(5, 2, marker)]));
    let mut log = RemoteLog::connect(&service, credential(), &state).unwrap();

    for _ in 0..2 {
        assert_eq!(log.pull(5), Ok(Vec::new()));
    }
    let pulls: Vec<_> = service.requests().into_iter().skip(1).collect();
    assert_eq!(pulls.len(), 2);
    assert!(pulls.iter().all(|(_, path)| path.ends_with("?after_seq=5")));
    assert_eq!(local_work(&worker), work);
}

#[test]
fn r2_an_epoch_only_page_that_claims_more_is_refused_after_one_request() {
    let (_vault, _worker, state, marker) = granted();
    let service = Service::default();
    service.queue_page(marker_page(5, true, &[(5, 2, marker)]));
    service.queue_page(marker_page(5, false, &[(5, 2, marker)]));
    let mut log = RemoteLog::connect(&service, credential(), &state).unwrap();

    assert_eq!(log.pull(5), Err(LogError::ResponseLost));
    assert_eq!(log.take_stop(), Some(ServiceStop::BadAnswer));
    assert_eq!(service.requests().len(), 2, "getInfo and one pull");
}

#[test]
fn r2_a_marker_the_verified_chain_does_not_hold_waits_for_a_refresh() {
    let (vault, _worker, _state, marker) = granted();
    let before = state_of(vault.vault_id(), &vault.genesis);
    let service = Service::default();
    service.queue_page(marker_page(5, false, &[(5, 2, marker)]));
    let mut log = RemoteLog::connect(&service, credential(), &before).unwrap();

    assert_eq!(log.pull(5), Err(LogError::ResponseLost));
    assert_eq!(log.take_stop(), Some(ServiceStop::ChainBehind));
}

#[test]
fn gap_r2_a_held_marker_under_the_wrong_ordinal_is_accepted() {
    let (_vault, _worker, state, marker) = granted();
    let service = Service::default();
    service.queue_page(marker_page(5, false, &[(5, 7, marker)]));
    let mut log = RemoteLog::connect(&service, credential(), &state).unwrap();

    assert_eq!(log.pull(5), Ok(Vec::new()));
}

#[test]
fn gap_r2_a_wrong_key_epoch_label_is_not_refused() {
    let (vault, worker) = Published::new();
    let rows = vault
        .founder
        .grant(&vault.genesis, &DeviceKeys::generate().unwrap(), 5);
    let mut answer = chain_json(&rows);
    answer["epochs"][1]["key_epoch"] = json!("9");
    let service = Service::default();
    service.serve_json(&answer);

    // The label is dropped before the refresh: authority stays with the record.
    let map = refresh(&worker, &vault.witness, &service).unwrap();
    assert_eq!(map.state().key_epoch(), 1);
}

#[test]
fn r2_a_short_moved_foreign_or_rival_answer_adopts_nothing() {
    let (vault, worker, _state, _marker) = granted();
    let rows = worker
        .admit_sync(&vault.witness)
        .unwrap()
        .entries()
        .to_vec();
    let held = (1, vault.mark());
    let vault_id = vault.vault_id();

    assert_refused(
        refresh(&worker, &vault.witness, &Service::serving(&vault.genesis)),
        ChainRefreshError::Older,
    );

    let mut moved = rows.clone();
    moved[1].position = 4;
    assert_refused(
        refresh(&worker, &vault.witness, &Service::serving(&moved)),
        ChainRefreshError::Invalid,
    );

    let (_, foreign_root) = Founder::new([0x22; 16]);
    let foreign = Service::serving(&foreign_root);
    let chain = foreign.get_chain(&[0x22; 16]).unwrap();
    assert_refused(
        offer(&worker, &vault.witness, &chain),
        ChainRefreshError::Invalid,
    );

    let mut gapped = chain_json(&rows);
    gapped["epochs"][1]["ordinal"] = json!("3");
    let service = Service::default();
    service.serve_json(&gapped);
    assert!(matches!(
        service.get_chain(&vault_id),
        Err(ClientError::BadResponse { .. })
    ));

    let rival = vault
        .founder
        .grant(&vault.genesis, &DeviceKeys::generate().unwrap(), 5);
    let result = refresh(&worker, &vault.witness, &Service::serving(&rival));
    assert!(
        matches!(&result, Err(ChainRefreshError::Fork(error)) if error.halts_sync()),
        "{result:?}"
    );
    assert_eq!((map_rows(&worker), vault.mark()), held);
}

// ---- R3: cuts around the append and the mark ----------------------------------------------------

/// Two key changes after the genesis.
fn two_key_changes(vault: &Published) -> Vec<EpochMapEntry> {
    vault
        .founder
        .rotate(&vault.founder.rotate(&vault.genesis, 7), 9)
}

#[test]
fn r3_a_write_that_fails_midway_keeps_no_row_and_no_mark() {
    let (vault, worker) = Published::new();
    let mark = vault.mark();
    let rows = two_key_changes(&vault);
    let service = Service::serving(&rows);
    // Storage failure: the second insert of the batch aborts after the first has run.
    sql(
        &worker,
        "CREATE TRIGGER fail_second BEFORE INSERT ON sync_epoch_map WHEN NEW.ordinal = 3
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    );

    assert_refused(
        refresh(&worker, &vault.witness, &service),
        ChainRefreshError::Map(EpochMapError::Unavailable),
    );
    assert_eq!((map_rows(&worker), vault.mark()), (0, mark));
    drop(worker);

    let worker = vault.open();
    assert_eq!(
        worker.admit_sync(&vault.witness).unwrap().entries(),
        vault.genesis.as_slice()
    );
    sql(&worker, "DROP TRIGGER fail_second");
    refresh(&worker, &vault.witness, &service).unwrap();
    assert_eq!(map_rows(&worker), 2);
    assert_eq!(vault.mark(), Some(mark_of(vault.vault_id(), &rows)));
}

#[test]
fn r3_a_failed_mark_releases_no_map_and_a_local_reopen_settles_it() {
    for takes_effect in [false, true] {
        let (vault, worker) = Published::new();
        let rows = two_key_changes(&vault);
        let old = vault.mark().unwrap();
        let advanced = mark_of(vault.vault_id(), &rows);
        assert_ne!(old, advanced);
        let marks = vault.witness.mark_log().len();
        let service = Service::serving(&rows);
        let witness = FailingAdvance {
            inner: &vault.witness,
            takes_effect,
        };

        assert_refused(
            refresh(&worker, &witness, &service),
            ChainRefreshError::Map(EpochMapError::Verified(VerifiedStateError::Witness(
                WitnessError::Unavailable,
            ))),
        );
        assert_eq!(map_rows(&worker), 2, "committed before the mark");
        // What the witness holds at the cut, before any admission can repair it.
        let (at_cut, advances) = if takes_effect {
            (advanced, 1)
        } else {
            (old, 0)
        };
        assert_eq!(vault.mark(), Some(at_cut));
        assert_eq!(vault.witness.mark_log().len(), marks + advances);
        drop(worker);

        // Admission alone, with no request, reconciles the mark.
        let worker = vault.open();
        let map = worker.admit_sync(&vault.witness).unwrap();
        assert_eq!(map.entries(), rows.as_slice());
        assert_eq!(map.mark(), Some(advanced));
        assert_eq!(vault.mark(), Some(advanced));
        assert_eq!(chain_requests(&service), 1);

        refresh(&worker, &vault.witness, &service).unwrap();
        assert_eq!(map_rows(&worker), 2, "no duplicate");
        assert_eq!(vault.mark(), Some(advanced));
        assert_eq!(vault.witness.mark_log().len(), marks + 1, "one advance");
    }
}

#[test]
fn r3_a_basis_from_an_earlier_open_is_stale_though_nothing_changed() {
    let (vault, worker) = Published::new();
    let rows = two_key_changes(&vault);
    let earlier = worker.admit_sync(&vault.witness).unwrap();
    drop(worker);

    let worker = vault.open();
    let fresh = worker.admit_sync(&vault.witness).unwrap();
    assert_eq!(fresh.entries(), earlier.entries());
    assert_eq!(
        worker.append_epoch_records(&vault.witness, &earlier, &rows[1..]),
        Err(EpochMapError::Stale)
    );
    assert_eq!(map_rows(&worker), 0);

    // Control: the same records over a basis from this open.
    let map = worker
        .append_epoch_records(&vault.witness, &fresh, &rows[1..])
        .unwrap();
    assert_eq!(map.entries(), rows.as_slice());
    assert_eq!(map_rows(&worker), 2);
}

#[test]
fn r3_a_return_before_the_append_or_after_the_mark_is_whole_or_nothing() {
    let (vault, worker) = Published::new();
    let mark = vault.mark();
    let rows = two_key_changes(&vault);
    let service = Service::serving(&rows);

    // Simulated: fetched, then dropped before the refresh.
    service.get_chain(&vault.vault_id()).unwrap();
    drop(worker);
    let worker = vault.open();
    assert_eq!((map_rows(&worker), vault.mark()), (0, mark));

    // Simulated: refreshed, then dropped before the caller used the map.
    drop(refresh(&worker, &vault.witness, &service).unwrap());
    drop(worker);
    for _ in 0..2 {
        let worker = vault.open();
        let map = worker.admit_sync(&vault.witness).unwrap();
        assert_eq!(map.entries(), rows.as_slice());
        refresh(&worker, &vault.witness, &service).unwrap();
        assert_eq!(map_rows(&worker), 2);
    }
}

// ---- R4: revocation and rotation ----------------------------------------------------------------

#[test]
fn r4_an_absent_cutover_adds_nothing_and_a_lost_reply_installs_it_once() {
    let (vault, worker, _state, _marker) = granted();
    let before = worker
        .admit_sync(&vault.witness)
        .unwrap()
        .entries()
        .to_vec();
    let cutover = vault.founder.revoke(&before, 9);
    let service = Service::serving(&before);

    // Absent: the service has not accepted it. That is not permission to use it.
    let map = refresh(&worker, &vault.witness, &service).unwrap();
    assert_eq!(map.entries(), before.as_slice());
    assert_eq!(map.state().key_epoch(), 1);
    drop(worker);

    // Accepted, and the first answer is lost.
    let service = Service::default();
    assert_eq!(
        service.get_chain(&vault.vault_id()).err(),
        Some(ClientError::LostAnswer)
    );
    let worker = vault.open();
    assert_eq!(map_rows(&worker), 1);
    service.serve(&cutover);

    let marks = vault.witness.mark_log().len();
    refresh(&worker, &vault.witness, &service).unwrap();
    drop(worker);
    for _ in 0..2 {
        let worker = vault.open();
        let map = refresh(&worker, &vault.witness, &service).unwrap();
        assert_eq!(map.entries(), cutover.as_slice());
        assert_eq!(map.state().key_epoch(), 2);
        assert!(map
            .state()
            .authorized()
            .all(|member| member.device_id != SECOND_DEVICE));
        assert_eq!(map_rows(&worker), 2);
        assert_eq!(vault.witness.mark_log().len(), marks + 1);
    }
}

#[test]
fn r4_a_second_attempt_is_a_fork_once_the_first_is_installed() {
    let (vault, worker, _state, _marker) = granted();
    let before = worker
        .admit_sync(&vault.witness)
        .unwrap()
        .entries()
        .to_vec();
    // Each attempt draws its own key.
    let winner = vault.founder.revoke(&before, 9);
    let loser = vault.founder.revoke(&before, 9);
    refresh(&worker, &vault.witness, &Service::serving(&winner)).unwrap();
    drop(worker);

    let worker = vault.open();
    let held = (map_rows(&worker), vault.mark());
    let result = refresh(&worker, &vault.witness, &Service::serving(&loser));
    assert!(
        matches!(&result, Err(ChainRefreshError::Fork(error)) if error.halts_sync()),
        "{result:?}"
    );
    assert_eq!((map_rows(&worker), vault.mark()), held);
}

#[test]
fn r4_a_rotation_installs_once_and_leaves_membership_unchanged() {
    let (vault, worker, state, _marker) = granted();
    let before = worker
        .admit_sync(&vault.witness)
        .unwrap()
        .entries()
        .to_vec();
    let rotated = vault.founder.rotate(&before, 9);
    let service = Service::serving(&rotated);
    refresh(&worker, &vault.witness, &service).unwrap();
    drop(worker);

    let worker = vault.open();
    let map = refresh(&worker, &vault.witness, &service).unwrap();
    assert_eq!(map.state().key_epoch(), 2);
    assert_eq!(map.state().head_id(), state.head_id());
    assert_eq!(map.state().members(), state.members());
    assert_eq!(map_rows(&worker), 2);
}

#[test]
fn r4_foreign_unavailable_and_malformed_answers_settle_nothing() {
    let (vault, worker, _state, _marker) = granted();
    let held = (map_rows(&worker), vault.mark());
    let service = Service::default();

    assert_eq!(
        service.get_chain(&vault.vault_id()).err(),
        Some(ClientError::LostAnswer)
    );
    service.serve_bytes(b"{\"membership_head\":".to_vec());
    assert!(matches!(
        service.get_chain(&vault.vault_id()),
        Err(ClientError::BadResponse { .. })
    ));
    let (_, foreign_root) = Founder::new([0x22; 16]);
    let chain = Service::serving(&foreign_root)
        .get_chain(&[0x22; 16])
        .unwrap();
    assert_refused(
        offer(&worker, &vault.witness, &chain),
        ChainRefreshError::Invalid,
    );
    assert_eq!((map_rows(&worker), vault.mark()), held);
}

#[test]
fn r4_the_revoked_device_verifies_its_removal_and_keeps_its_local_work() {
    let (dir, worker, vault_id) = new_vault();
    let (founder, genesis) = Founder::new(vault_id);
    let joiner = DeviceKeys::generate().unwrap();
    let joined = founder.grant(&genesis, &joiner, 5);
    let witness = MockWitness::new();
    VerifiedStateGuard::new(&witness)
        .record(&vault_id, &mark_of(vault_id, &joined))
        .unwrap();
    create_accounts(&worker, 1);
    let cutover = founder.revoke(&joined, 9);
    let service = Service::serving(&cutover);

    // Negative control: the same vault before it holds the map takes nothing.
    assert_eq!(worker.admit_sync(&witness), Err(ROLLED_BACK));
    assert_refused(
        refresh(&worker, &witness, &service),
        ChainRefreshError::Map(ROLLED_BACK),
    );

    for row in &joined {
        insert_row(&worker, row);
    }
    let work = local_work(&worker);
    drop(worker);
    let worker = open(&dir);
    let map = refresh(&worker, &witness, &service).unwrap();
    assert_eq!(map.entries(), cutover.as_slice());
    assert!(map
        .state()
        .authorized()
        .all(|member| member.device_id != SECOND_DEVICE));
    assert_eq!(local_work(&worker), work);

    // The cutover seals nothing to the removed device.
    let last = &cutover[2];
    let accepted = accept_records(
        &state_of(vault_id, &joined),
        &[last.membership_record.as_deref().unwrap()],
        &[&last.epoch_record],
        &joiner,
    )
    .unwrap();
    assert!(accepted.installs.is_empty());
    assert!(accepted.tag_secret.is_none());
}

#[test]
fn gap_r4_the_wire_client_cannot_publish_a_key_change() {
    let (vault, _worker) = Published::new();
    let cutover = vault.founder.rotate(&vault.genesis, 3);
    let service = Service::default();
    let refused = sync_client::SyncClient::new(&service).install_epoch(
        Caller::Device(&credential()),
        &vault.vault_id(),
        None,
        &cutover[1].epoch_record,
        None,
        &[],
    );

    assert_eq!(
        refused.err(),
        Some(ClientError::InvalidRequest(
            InvalidRequest::ReasonOutOfSlice
        ))
    );
    assert!(service.requests().is_empty());
}
