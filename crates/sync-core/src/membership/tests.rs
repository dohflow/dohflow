//! A chain held at [`MAX_CHAIN_LEN`] still judges a conflicting record (C.6; personal-cfo-elciw).
//! The bound stops appends, not fork detection. The fixtures pad a real chain to the bound.

use ed25519_dalek::{Signer, SigningKey};

use super::*;

const VAULT: [u8; 16] = [0x42; 16];
const KEM_PK: [u8; 32] = [0x31; 32];

fn founder() -> SigningKey {
    SigningKey::from_bytes(&[1; 32])
}

fn fingerprint(key: &SigningKey) -> Fingerprint {
    device_fingerprint(SUITE_ID, KEM_ID, &key.verifying_key().to_bytes(), &KEM_PK)
}

fn signed(body: Vec<u8>) -> Vec<u8> {
    SignedRecord {
        signature: founder().sign(&body).to_bytes(),
        body,
    }
    .encode()
    .unwrap()
}

fn torn(mut record: Vec<u8>) -> Vec<u8> {
    *record.last_mut().unwrap() ^= 0x01;
    record
}

fn id_of(record: &[u8]) -> [u8; 32] {
    SignedRecord::parse(record, MAX_EPOCH_BODY).unwrap().id()
}

fn membership(version: u64, prev_id: Option<[u8; 32]>, device: u8) -> Vec<u8> {
    let subject = SigningKey::from_bytes(&[device; 32]);
    signed(
        MembershipBody {
            suite_id: SUITE_ID,
            kem_id: KEM_ID,
            vault_id: VAULT,
            version,
            prev_id,
            action: Action::Add,
            signer_fingerprint: fingerprint(&founder()),
            device_id: [device; 16],
            ed25519_pk: subject.verifying_key().to_bytes(),
            kem_public_key: KEM_PK,
            issued_at: 1,
        }
        .encode()
        .unwrap(),
    )
}

/// An epoch record sealed by the founder to the founder alone, under membership `head`.
fn epoch(
    reason: Reason,
    key_epoch: u64,
    head: [u8; 32],
    prev: Option<[u8; 32]>,
    ke: u8,
) -> Vec<u8> {
    signed(
        EpochBody {
            suite_id: SUITE_ID,
            kem_id: KEM_ID,
            vault_id: VAULT,
            key_epoch,
            reason,
            membership_head: head,
            prev_epoch_id: prev,
            key_commitment_ke: [ke; 32],
            key_commitment_s: [0x55; 32],
            sealer_fingerprint: fingerprint(&founder()),
            recipients: vec![Recipient {
                device_id: [1; 16],
                fingerprint: fingerprint(&founder()),
                suite_id: SUITE_ID,
                kem_id: KEM_ID,
                enc: [0x66; 32],
                ciphertext: vec![0x77; SEALED_KEYS_CIPHERTEXT_LEN],
            }],
        }
        .encode()
        .unwrap(),
    )
}

/// The founder's genesis: the state, its membership id and its epoch id.
fn genesis() -> (VerifiedState, [u8; 32], [u8; 32]) {
    let member = membership(1, None, 1);
    let head = id_of(&member);
    let first = epoch(Reason::Genesis, 1, head, None, 1);
    let state = verify_chain(&VAULT, &[&member], &[&first]).unwrap();
    (state, head, id_of(&first))
}

fn filler_id(n: usize) -> [u8; 32] {
    let mut id = [0xee; 32];
    id[..8].copy_from_slice(&(n as u64).to_le_bytes());
    id
}

#[test]
fn a_full_epoch_chain_still_reports_equivocation_and_takes_no_more() {
    let (genesis_state, head, first) = genesis();
    let accepted = epoch(Reason::Rotation, 2, head, Some(first), 2);
    let rival = epoch(Reason::Rotation, 2, head, Some(first), 3);
    let mut state = extend(&genesis_state, &[], &[&accepted]).unwrap();
    while state.epochs.len() < MAX_CHAIN_LEN {
        let previous = *state.epochs.last().unwrap();
        state.epochs.push(EpochRef {
            id: filler_id(state.epochs.len()),
            prev_epoch_id: Some(previous.id),
            key_epoch: previous.key_epoch + 1,
            ..previous
        });
    }

    assert_eq!(
        extend(&state, &[], &[&rival]),
        Err(ChainError::EpochEquivocation {
            accepted: id_of(&accepted),
            conflicting: id_of(&rival),
        })
    );
    assert_eq!(
        extend(&state, &[], &[&torn(rival)]),
        Err(ChainError::EpochBadSignature { at: 0 }),
        "unauthenticated bytes are never the halt class"
    );
    assert_eq!(extend(&state, &[], &[&accepted]), Ok(state.clone()));
    let next = epoch(
        Reason::Rotation,
        state.key_epoch() + 1,
        head,
        state.epoch_head_id(),
        4,
    );
    assert_eq!(extend(&state, &[], &[&next]), Err(ChainError::TooLong));
    assert!(matches!(
        fork_evidence(
            &state,
            &[],
            &[&epoch(Reason::Rotation, 2, head, Some(first), 3)]
        ),
        Some(ChainError::EpochEquivocation { .. })
    ));
}

#[test]
fn authenticated_membership_conflicts_do_not_grant_authority() {
    let (state, head, _) = genesis();
    // Each add reuses a KEM key: neither may extend the chain, but both
    // authenticate at the right predecessor under the founder's key.
    let a = membership(2, Some(head), 2);
    let b = membership(2, Some(head), 3);
    let wrong = membership(2, Some([0; 32]), 4);
    assert_eq!(
        fork_evidence(&state, &[&a, &wrong, &torn(b.clone())], &[]),
        None
    );
    assert_eq!(
        fork_evidence(&state, &[&a, &b], &[]),
        Some(ChainError::Fork {
            version: 2,
            accepted: id_of(&a),
            conflicting: id_of(&b),
        })
    );
    let x = epoch(Reason::Rotation, 3, id_of(&a), Some([9; 32]), 3);
    let y = epoch(Reason::Rotation, 3, id_of(&a), Some([9; 32]), 4);
    assert_eq!(fork_evidence(&state, &[&a], &[&x, &y]), None);
}

#[test]
fn a_full_membership_chain_still_reports_a_fork_and_takes_no_more() {
    let (mut state, _, _) = genesis();
    while state.steps.len() < MAX_CHAIN_LEN {
        let id = filler_id(state.steps.len());
        state.steps.push(StepRef {
            id,
            action: Action::Add,
        });
    }
    let last = MAX_CHAIN_LEN as u64;
    let before_last = state.steps[MAX_CHAIN_LEN - 2].id;
    let rival = membership(last, Some(before_last), 9);

    assert_eq!(
        extend(&state, &[&rival], &[]),
        Err(ChainError::Fork {
            version: last,
            accepted: state.steps[MAX_CHAIN_LEN - 1].id,
            conflicting: id_of(&rival),
        })
    );
    assert_eq!(
        extend(&state, &[&torn(rival)], &[]),
        Err(ChainError::BadSignature { at: 0 })
    );
    let next = membership(last + 1, state.head_id(), 9);
    assert_eq!(extend(&state, &[&next], &[]), Err(ChainError::TooLong));
}
