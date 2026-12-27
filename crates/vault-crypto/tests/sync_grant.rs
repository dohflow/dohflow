//! Reason-3 grants using the real record verifier and key-set sealer.

use sync_core::membership::{
    Action, ChainError, EpochBody, MembershipBody, Reason, SignedRecord, VerifiedState, KEM_ID,
    MAX_EPOCH_BODY, SUITE_ID,
};
use vault_crypto::sync::{idempotency_key_tag, idempotency_tag_key, TagSecret};
use vault_crypto::sync_envelope::EpochKey;
use vault_crypto::sync_grant::{create_grant, GrantError, GrantRecords, GrantRequest};
use vault_crypto::sync_keys::{epoch_key_commitment, tag_key_commitment, DeviceKeys};
use vault_crypto::sync_records::{
    accept_records, create_genesis_with, create_key_changing, fresh_epoch_key, fresh_tag_secret,
    seal_epoch_record, sign_membership, AcceptError, GenesisRecords, RecipientKeys, SealSpec,
};
use vault_crypto::SecretBytes;

const VAULT: [u8; 16] = [1; 16];
const ADDER_ID: [u8; 16] = [2; 16];
const JOINER_ID: [u8; 16] = [3; 16];
const ISSUED_AT: i64 = 1_700_000_001;

struct Fixture {
    adder: DeviceKeys,
    joiner: DeviceKeys,
    key: EpochKey,
    tag: TagSecret,
    genesis: GenesisRecords,
    state: VerifiedState,
}

impl Fixture {
    fn new() -> Self {
        let adder = DeviceKeys::generate().unwrap();
        let joiner = DeviceKeys::generate().unwrap();
        let key = fresh_epoch_key(VAULT, 1).unwrap();
        let tag = fresh_tag_secret().unwrap();
        let genesis =
            create_genesis_with(VAULT, ADDER_ID, &adder, ISSUED_AT - 1, &key, &tag).unwrap();
        let state = accept_records(
            &VerifiedState::empty(VAULT),
            &[&genesis.membership],
            &[&genesis.epoch],
            &adder,
        )
        .unwrap()
        .state;
        Self {
            adder,
            joiner,
            key,
            tag,
            genesis,
            state,
        }
    }

    fn accept_on_both(&self, add: &[u8], add_id: [u8; 32], epoch: &[u8]) {
        let at_a = accept_records(&self.state, &[add], &[epoch], &self.adder).unwrap();
        let at_b = accept_records(
            &VerifiedState::empty(VAULT),
            &[&self.genesis.membership, add],
            &[&self.genesis.epoch, epoch],
            &self.joiner,
        )
        .unwrap();
        assert_eq!(at_a.state.head_id(), Some(add_id));
        assert_eq!(at_b.state.head_id(), Some(add_id));
        assert!(at_a.installs.is_empty());
        assert!(at_a.tag_secret.is_none());
        assert_eq!(at_b.installs.len(), 1);
        assert!(at_b.tag_secret.is_some());
    }
}

#[test]
fn control_the_fixture_grant_of_sync_two_replica_is_accepted_by_both_devices() {
    // Same hand-built path as #403's Enrollment::new / grant / enroll, without SQL or custody.
    let f = Fixture::new();
    let public = f.joiner.public();
    let add = sign_membership(
        &f.adder,
        &MembershipBody {
            suite_id: SUITE_ID,
            kem_id: KEM_ID,
            vault_id: VAULT,
            version: f.state.head_version() + 1,
            prev_id: f.state.head_id(),
            action: Action::Add,
            signer_fingerprint: f.adder.public().fingerprint,
            device_id: JOINER_ID,
            ed25519_pk: public.ed25519_pk,
            kem_public_key: public.kem_public_key,
            issued_at: ISSUED_AT,
        },
    )
    .unwrap();
    let add_id = SignedRecord::parse(&add, MAX_EPOCH_BODY).unwrap().id();
    let epoch = seal_epoch_record(&SealSpec {
        reason: Reason::Grant,
        membership_head: add_id,
        prev_epoch_id: f.state.epoch_head_id(),
        sealer: &f.adder,
        epoch_key: &f.key,
        tag_secret: &f.tag,
        recipients: &[RecipientKeys {
            device_id: JOINER_ID,
            public,
        }],
    })
    .unwrap();
    f.accept_on_both(&add, add_id, &epoch);
}

fn request(keys: &DeviceKeys, device_id: [u8; 16]) -> GrantRequest {
    let public = keys.public();
    GrantRequest {
        device_id,
        ed25519_pk: public.ed25519_pk,
        kem_public_key: public.kem_public_key,
    }
}

fn build(f: &Fixture, request: &GrantRequest) -> Result<GrantRecords, GrantError> {
    create_grant(&f.state, &f.adder, &f.key, &f.tag, request, ISSUED_AT)
}

fn decode_epoch(grant: &GrantRecords) -> EpochBody {
    EpochBody::decode(
        &SignedRecord::parse(&grant.epoch, MAX_EPOCH_BODY)
            .unwrap()
            .body,
    )
    .unwrap()
}

#[test]
fn a_built_grant_is_accepted_by_the_adder_and_by_the_new_device() {
    let f = Fixture::new();
    let grant = build(&f, &request(&f.joiner, JOINER_ID)).unwrap();
    let signed_add = SignedRecord::parse(&grant.add, MAX_EPOCH_BODY).unwrap();
    let add = MembershipBody::decode(&signed_add.body).unwrap();
    assert_eq!(signed_add.id(), grant.add_id);
    assert_eq!(add.version, f.state.head_version() + 1);
    assert_eq!(add.prev_id, f.state.head_id());
    assert_eq!(add.action, Action::Add);
    assert_eq!(add.issued_at, ISSUED_AT);
    f.accept_on_both(&grant.add, grant.add_id, &grant.epoch);
}

#[test]
fn the_new_device_unseals_the_key_in_force_and_the_tag_secret() {
    let f = Fixture::new();
    let rotation = create_key_changing(&f.state, &f.adder, None, &f.tag, ISSUED_AT - 1).unwrap();
    let rotated = accept_records(&f.state, &[], &[&rotation.epoch], &f.adder).unwrap();
    let key = &rotated.installs[0].epoch_key;
    let grant = create_grant(
        &rotated.state,
        &f.adder,
        key,
        &f.tag,
        &request(&f.joiner, JOINER_ID),
        ISSUED_AT,
    )
    .unwrap();
    assert_eq!(
        decode_epoch(&grant).prev_epoch_id,
        rotated.state.epoch_head_id()
    );
    let accepted =
        accept_records(&rotated.state, &[&grant.add], &[&grant.epoch], &f.joiner).unwrap();
    assert_eq!(accepted.installs.len(), 1);
    let installed = &accepted.installs[0].epoch_key;
    assert_eq!(installed.vault_id(), &VAULT);
    assert_eq!(installed.key_epoch(), 2);
    assert_eq!(installed.commitment(), key.commitment());
    let tag_for =
        |secret: &TagSecret| idempotency_key_tag(&idempotency_tag_key(secret, &VAULT), &[5; 16]);
    assert_eq!(tag_for(&accepted.tag_secret.unwrap()), tag_for(&f.tag));
}

#[test]
fn the_adder_gets_no_key_from_its_own_grant() {
    let f = Fixture::new();
    let grant = build(&f, &request(&f.joiner, JOINER_ID)).unwrap();
    let accepted = accept_records(&f.state, &[&grant.add], &[&grant.epoch], &f.adder).unwrap();
    assert!(accepted.installs.is_empty());
    assert!(accepted.tag_secret.is_none());
}

#[test]
fn the_grant_lists_only_the_new_device() {
    let f = Fixture::new();
    let grant = build(&f, &request(&f.joiner, JOINER_ID)).unwrap();
    let epoch = decode_epoch(&grant);
    assert_eq!(epoch.reason, Reason::Grant);
    assert_eq!(epoch.membership_head, grant.add_id);
    assert_eq!(epoch.recipients.len(), 1);
    assert_eq!(epoch.recipients[0].device_id, JOINER_ID);
    assert_eq!(
        epoch.recipients[0].fingerprint,
        f.joiner.public().fingerprint
    );
}

#[test]
fn a_device_id_already_in_the_chain_is_refused() {
    let f = Fixture::new();
    assert!(matches!(
        build(&f, &request(&f.joiner, ADDER_ID)),
        Err(GrantError::NotAccepted(AcceptError::Chain(
            ChainError::DeviceIdReused { .. }
        )))
    ));
}

#[test]
fn a_key_or_fingerprint_already_in_the_chain_is_refused() {
    let f = Fixture::new();
    let reused = request(&f.adder, JOINER_ID);
    let fresh = request(&f.joiner, JOINER_ID);
    assert!(matches!(
        build(&f, &reused),
        Err(GrantError::NotAccepted(AcceptError::Chain(
            ChainError::FingerprintReused { .. }
        )))
    ));
    for partial in [
        GrantRequest {
            ed25519_pk: reused.ed25519_pk,
            ..fresh
        },
        GrantRequest {
            kem_public_key: reused.kem_public_key,
            ..fresh
        },
    ] {
        assert!(matches!(
            build(&f, &partial),
            Err(GrantError::NotAccepted(AcceptError::Chain(
                ChainError::KeyReused { .. }
            )))
        ));
    }
}

#[test]
fn a_low_order_or_non_canonical_key_is_refused() {
    let f = Fixture::new();
    let fresh = request(&f.joiner, JOINER_ID);
    for invalid in [[0; 32], [255; 32]] {
        for bad in [
            GrantRequest {
                ed25519_pk: invalid,
                ..fresh
            },
            GrantRequest {
                kem_public_key: invalid,
                ..fresh
            },
        ] {
            assert!(matches!(
                build(&f, &bad),
                Err(GrantError::UnacceptableDeviceKey)
            ));
        }
    }
}

#[test]
fn an_adder_the_chain_does_not_authorize_is_refused() {
    let f = Fixture::new();
    assert!(matches!(
        create_grant(
            &f.state,
            &f.joiner,
            &f.key,
            &f.tag,
            &request(&f.joiner, JOINER_ID),
            ISSUED_AT
        ),
        Err(GrantError::AdderNotAuthorized)
    ));
}

#[test]
fn a_key_that_is_not_the_epoch_in_force_is_refused() {
    let f = Fixture::new();
    let rotation = create_key_changing(&f.state, &f.adder, None, &f.tag, ISSUED_AT - 1).unwrap();
    let rotated = accept_records(&f.state, &[], &[&rotation.epoch], &f.adder).unwrap();
    assert!(matches!(
        create_grant(
            &rotated.state,
            &f.adder,
            &f.key,
            &f.tag,
            &request(&f.joiner, JOINER_ID),
            ISSUED_AT
        ),
        Err(GrantError::EpochKeyMismatch)
    ));
}

#[test]
fn a_tag_secret_the_chain_does_not_commit_to_is_refused() {
    let f = Fixture::new();
    let other = fresh_tag_secret().unwrap();
    assert!(matches!(
        create_grant(
            &f.state,
            &f.adder,
            &f.key,
            &other,
            &request(&f.joiner, JOINER_ID),
            ISSUED_AT
        ),
        Err(GrantError::TagSecretMismatch)
    ));
}

#[test]
fn no_key_byte_in_any_error_or_debug_text() {
    let f = Fixture::new();
    let marker = *b"synthetic-grant-redaction-marker";
    let epoch_root = SecretBytes::new(marker);
    let tag_root = SecretBytes::new(marker);
    let wrong_epoch = EpochKey::from_verified(
        VAULT,
        1,
        epoch_root,
        &epoch_key_commitment(&SecretBytes::new(marker)),
    )
    .unwrap();
    let wrong_tag =
        TagSecret::from_verified(tag_root, &tag_key_commitment(&SecretBytes::new(marker))).unwrap();
    let joiner = request(&f.joiner, JOINER_ID);
    let wrong_vault = EpochKey::from_verified(
        [9; 16],
        1,
        SecretBytes::new(marker),
        &wrong_epoch.commitment(),
    )
    .unwrap();
    for key in [&wrong_epoch, &wrong_vault] {
        let result = create_grant(&f.state, &f.adder, key, &f.tag, &joiner, ISSUED_AT);
        assert!(matches!(result, Err(GrantError::EpochKeyMismatch)));
        assert_redacted(&result, &marker);
    }
    let result = create_grant(&f.state, &f.adder, &f.key, &wrong_tag, &joiner, ISSUED_AT);
    assert!(matches!(result, Err(GrantError::TagSecretMismatch)));
    assert_redacted(&result, &marker);
}

fn assert_redacted(result: &Result<GrantRecords, GrantError>, marker: &[u8; 32]) {
    let plain = std::str::from_utf8(marker).unwrap();
    let hex: String = marker.iter().map(|b| format!("{b:02x}")).collect();
    let decimal = format!("{marker:?}");
    let error = result.as_ref().unwrap_err();
    for text in [
        format!("{result:?}"),
        format!("{error:?}"),
        error.to_string(),
    ] {
        assert!(!text.contains(plain) && !text.contains(&hex) && !text.contains(&decimal));
    }
}
