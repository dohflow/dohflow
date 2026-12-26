//! A frozen corpus written by the RustCrypto generation that shipped before the move to the next one
//! (personal-cfo-7ie.22): `ed25519-dalek` 2, `x25519-dalek` 2, `hpke` 0.13, `aes-gcm` 0.10, `sha2` 0.10,
//! `hkdf` 0.12, `hmac` 0.12 and `argon2` 0.5. It was captured by [`capture_old_stack_corpus`] BEFORE
//! the manifest moved, and it is immutable evidence: the tests below open every item under whatever
//! stack is linked, so an older item that a later dependency generation cannot open fails here.
//!
//! The corpus holds one of each: a vault envelope (Argon2id KEK, AES-256-GCM wrapped DEK), an
//! attachment (a wrapped content key, the encrypted blob and its HMAC-keyed storage id), a signed
//! Sync membership record with its HPKE-sealed genesis epoch record, a standalone HPKE-sealed key
//! set, and a sealed Sync artifact under that epoch's key. Every secret in it is synthetic and
//! generated for this corpus; none is a real key, passphrase or financial record.
//!
//! The capture helper is ignored, takes an explicit NEW output path and refuses to replace a file:
//!
//! ```sh
//! RUSTCRYPTO_CORPUS_PATH=/path/to/new/corpus.json \
//!   cargo test -p vault-crypto --test old_stack_corpus capture_old_stack_corpus -- --ignored --exact
//! ```
//!
//! Random salts, nonces and keys mean a new capture is not byte-identical. Never regenerate the
//! checked-in file with a newer stack to make a test pass.

use std::fmt::Write as _;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sync_core::artifact::{ArtifactKind, TransportPlaintext};
use sync_core::membership::VerifiedState;
use vault_crypto::attachment::{
    decrypt_blob, encrypt_blob, generate_content_key, storage_id, unwrap_content_key,
    wrap_content_key, EncryptedBlob, WrappedContentKey,
};
use vault_crypto::envelope::{generate_dek, unwrap_dek, wrap_dek, Dek, VaultEnvelope};
use vault_crypto::sync::TagSecret;
use vault_crypto::sync_artifact::{first_artifact_id, open_artifact, seal_artifact, Fixity};
use vault_crypto::sync_envelope::EpochKey;
use vault_crypto::sync_keys::{
    epoch_key_commitment, generate_secret, tag_key_commitment, DeviceKeys,
};
use vault_crypto::sync_keyset::{seal_key_set, unseal_key_set, SealedKeySet};
use vault_crypto::sync_records::{accept_records, create_genesis_with};
use vault_crypto::{
    derive_kek, generate_salt, Argon2Params, SecretBytes, ALGORITHM, PARAMS_VERSION,
};

/// SHA-256 of `fixtures/rustcrypto-old/corpus.json`, checked before the file is decoded.
const CORPUS_SHA256: &str = "fab290f161a6e0289f7761b7075c984349782288df27e9ea3d246a600e36322d";
const CORPUS: &str = include_str!("fixtures/rustcrypto-old/corpus.json");

const PASSPHRASE: &[u8] = b"synthetic-corpus-passphrase-not-real";
const DOCUMENT: &[u8] = b"synthetic attachment: nothing here is real";
const METADATA: &[u8] = br#"{"mime_type":"text/plain"}"#;
const VAULT_ID: [u8; 16] = [0x7e; 16];
const DEVICE_ID: [u8; 16] = [0xd1; 16];
const ISSUED_AT: i64 = 1_790_000_000;
const KEY_SET_INFO: &[u8] = b"synthetic corpus info";
const KEY_SET_AAD: &[u8] = b"synthetic corpus aad";

/// Cheap but real Argon2id (the production code path, with the parameter stamps the vault stores).
fn kdf_params() -> Argon2Params {
    Argon2Params {
        algorithm: ALGORITHM,
        memory_kib: 8_192,
        time_cost: 2,
        parallelism: 1,
        version: PARAMS_VERSION,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        write!(out, "{b:02x}").unwrap();
        out
    })
}

fn unhex(text: &str) -> Vec<u8> {
    assert_eq!(text.len() % 2, 0, "odd-length hex");
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn raw32(bytes: &[u8]) -> [u8; 32] {
    bytes.try_into().expect("32 bytes")
}

/// The 32 raw address bytes behind a [`storage_id`], which is their lowercase hex form (ADR 0023).
/// This release line has no production accessor for them.
fn storage_id_raw(dek: &Dek, plaintext: &[u8]) -> [u8; 32] {
    raw32(&unhex(storage_id(dek, plaintext).as_str()))
}

fn secret32() -> SecretBytes<32> {
    generate_secret().unwrap()
}

fn field<'a>(root: &'a Value, path: &[&str]) -> &'a str {
    path.iter()
        .fold(root, |node, key| &node[*key])
        .as_str()
        .unwrap_or_else(|| panic!("missing corpus field {path:?}"))
}

/// Writes a fresh corpus with whatever stack is linked. Ignored: it is run once, on the outgoing
/// stack, with a new path.
#[test]
#[ignore = "capture helper: run once on the outgoing stack"]
fn capture_old_stack_corpus() {
    let path = std::env::var("RUSTCRYPTO_CORPUS_PATH").expect("set RUSTCRYPTO_CORPUS_PATH");
    assert!(
        !std::path::Path::new(&path).exists(),
        "refusing to replace {path}"
    );

    // Vault envelope.
    let params = kdf_params();
    let salt = generate_salt().unwrap();
    let kek = derive_kek(PASSPHRASE, &salt, &params).unwrap();
    let dek = generate_dek().unwrap();
    let wrapped = wrap_dek(&kek, &dek).unwrap();
    let envelope = VaultEnvelope::new(params, salt, wrapped);

    // Attachment under that DEK.
    let content_key = generate_content_key().unwrap();
    let blob = encrypt_blob(&content_key, DOCUMENT).unwrap();
    let wrapped_key = wrap_content_key(&dek, &content_key).unwrap();
    let storage_raw = storage_id_raw(&dek, DOCUMENT);

    // Sync: a founding device, its genesis records, a standalone sealed key set and a sealed artifact.
    // The two private values are generated here so the corpus can keep them (a device's own keys
    // never expose them).
    let signing = secret32();
    let agreement = secret32();
    let device = DeviceKeys::from_secrets(
        SecretBytes::new(*signing.expose()),
        SecretBytes::new(*agreement.expose()),
    )
    .unwrap();
    let epoch_root = secret32();
    let tag_root = secret32();
    let epoch_key = EpochKey::from_verified(
        VAULT_ID,
        1,
        SecretBytes::new(*epoch_root.expose()),
        &epoch_key_commitment(&epoch_root),
    )
    .unwrap();
    let tag_secret = TagSecret::from_verified(
        SecretBytes::new(*tag_root.expose()),
        &tag_key_commitment(&tag_root),
    )
    .unwrap();
    let genesis = create_genesis_with(
        VAULT_ID,
        DEVICE_ID,
        &device,
        ISSUED_AT,
        &epoch_key,
        &tag_secret,
    )
    .unwrap();

    let public = device.public();
    let sealed_keys = seal_key_set(
        &public.kem_public_key,
        KEY_SET_INFO,
        KEY_SET_AAD,
        &epoch_root,
        &tag_root,
    )
    .unwrap();

    let artifact_id = first_artifact_id(&epoch_key, &storage_raw);
    let plaintext = TransportPlaintext {
        artifact_id,
        kind: ArtifactKind::Attachment,
        logical_metadata: METADATA,
        blob: DOCUMENT,
    };
    let sealed = seal_artifact(&epoch_key, &plaintext, Fixity::First).unwrap();

    let corpus = json!({
        "note": "synthetic; written by the pre-7ie.22 RustCrypto generation; see old_stack_corpus.rs",
        "vault": {
            "envelope": hex(&envelope.to_bytes()),
            "dek": hex(dek.expose_bytes()),
        },
        "attachment": {
            "blob_nonce": hex(&blob.nonce),
            "blob_ciphertext": hex(&blob.ciphertext),
            "wrapped_key_nonce": hex(&wrapped_key.nonce),
            "wrapped_key_ciphertext": hex(&wrapped_key.ciphertext),
            "storage_id": storage_id(&dek, DOCUMENT).as_str(),
            "storage_id_raw": hex(&storage_raw),
        },
        "sync": {
            "device_signing_secret": hex(signing.expose()),
            "device_agreement_secret": hex(agreement.expose()),
            "device_ed25519_pk": hex(&public.ed25519_pk),
            "device_kem_public_key": hex(&public.kem_public_key),
            "membership": hex(&genesis.membership),
            "epoch": hex(&genesis.epoch),
            "epoch_root": hex(epoch_root.expose()),
            "tag_secret": hex(tag_root.expose()),
            "sealed_key_set_enc": hex(&sealed_keys.enc),
            "sealed_key_set_ciphertext": hex(&sealed_keys.ciphertext),
            "artifact_id": hex(artifact_id.as_bytes()),
            "artifact_container": hex(&sealed.container),
        },
    });
    let mut text = serde_json::to_string_pretty(&corpus).unwrap();
    text.push('\n');
    std::fs::write(&path, &text).unwrap();
    eprintln!("corpus sha256 = {}", hex(&Sha256::digest(text.as_bytes())));
}

fn corpus() -> Value {
    assert_eq!(
        hex(&Sha256::digest(CORPUS.as_bytes())),
        CORPUS_SHA256,
        "the frozen corpus changed; it is immutable evidence"
    );
    serde_json::from_str(CORPUS).unwrap()
}

#[test]
fn the_old_vault_envelope_opens_with_the_same_passphrase() {
    let c = corpus();
    let envelope = VaultEnvelope::from_bytes(&unhex(field(&c, &["vault", "envelope"]))).unwrap();
    // The Argon2id parameters the old stack stamped are the ones this code still reads back.
    assert_eq!(&envelope.kdf, &kdf_params());
    let kek = derive_kek(PASSPHRASE, &envelope.salt, &envelope.kdf).unwrap();
    let dek = unwrap_dek(&kek, &envelope.wrapped).unwrap();
    assert_eq!(hex(dek.expose_bytes()), field(&c, &["vault", "dek"]));
    // A wrong passphrase must still fail the AEAD tag.
    let wrong = derive_kek(b"not the passphrase", &envelope.salt, &envelope.kdf).unwrap();
    assert!(unwrap_dek(&wrong, &envelope.wrapped).is_err());
    // And it round-trips: the envelope re-encodes to the same bytes.
    assert_eq!(hex(&envelope.to_bytes()), field(&c, &["vault", "envelope"]));
}

#[test]
fn the_old_attachment_decrypts_and_keeps_its_keyed_storage_id() {
    let c = corpus();
    let envelope = VaultEnvelope::from_bytes(&unhex(field(&c, &["vault", "envelope"]))).unwrap();
    let kek = derive_kek(PASSPHRASE, &envelope.salt, &envelope.kdf).unwrap();
    let dek = unwrap_dek(&kek, &envelope.wrapped).unwrap();
    let wrapped_key = WrappedContentKey {
        nonce: unhex(field(&c, &["attachment", "wrapped_key_nonce"]))
            .try_into()
            .unwrap(),
        ciphertext: unhex(field(&c, &["attachment", "wrapped_key_ciphertext"])),
    };
    let content_key = unwrap_content_key(&dek, &wrapped_key).unwrap();
    let blob = EncryptedBlob {
        nonce: unhex(field(&c, &["attachment", "blob_nonce"]))
            .try_into()
            .unwrap(),
        ciphertext: unhex(field(&c, &["attachment", "blob_ciphertext"])),
    };
    assert_eq!(decrypt_blob(&content_key, &blob).unwrap(), DOCUMENT);
    // The HMAC-keyed address is deterministic: the new stack derives the same one.
    assert_eq!(
        storage_id(&dek, DOCUMENT).as_str(),
        field(&c, &["attachment", "storage_id"])
    );
    assert_eq!(
        hex(&storage_id_raw(&dek, DOCUMENT)),
        field(&c, &["attachment", "storage_id_raw"])
    );
}

fn device(c: &Value) -> DeviceKeys {
    DeviceKeys::from_secrets(
        SecretBytes::new(raw32(&unhex(field(c, &["sync", "device_signing_secret"])))),
        SecretBytes::new(raw32(&unhex(field(
            c,
            &["sync", "device_agreement_secret"],
        )))),
    )
    .unwrap()
}

#[test]
fn the_old_device_keys_derive_the_same_public_keys() {
    let c = corpus();
    let public = device(&c).public();
    assert_eq!(
        hex(&public.ed25519_pk),
        field(&c, &["sync", "device_ed25519_pk"])
    );
    assert_eq!(
        hex(&public.kem_public_key),
        field(&c, &["sync", "device_kem_public_key"])
    );
}

#[test]
fn the_old_membership_and_hpke_sealed_epoch_records_are_accepted_and_open_the_old_artifact() {
    let c = corpus();
    let keys = device(&c);
    let membership = unhex(field(&c, &["sync", "membership"]));
    let epoch = unhex(field(&c, &["sync", "epoch"]));
    // Signature, linkage and authorization are checked, then this device's HPKE entry is opened
    // and both keys are checked against their commitments.
    let accepted = accept_records(
        &VerifiedState::empty(VAULT_ID),
        &[&membership],
        &[&epoch],
        &keys,
    )
    .unwrap();
    assert!(accepted.tag_secret.is_some());
    assert_eq!(accepted.installs.len(), 1);
    // The key HPKE delivered opens the artifact the old stack sealed under it.
    let epoch_key = &accepted.installs[0].epoch_key;
    let raw = unhex(field(&c, &["attachment", "storage_id_raw"]));
    let id = first_artifact_id(epoch_key, &raw32(&raw));
    assert_eq!(hex(id.as_bytes()), field(&c, &["sync", "artifact_id"]));
    let container = unhex(field(&c, &["sync", "artifact_container"]));
    let opened = open_artifact(epoch_key, &id, &container, container.len()).unwrap();
    let plaintext = opened.plaintext();
    assert_eq!(plaintext.blob, DOCUMENT);
    assert_eq!(plaintext.logical_metadata, METADATA);
    // A fresh seal under the same key and address is byte-identical (AES-GCM here is deterministic
    // given the address-derived nonce), so the new stack writes what the old one wrote.
    let resealed = seal_artifact(
        epoch_key,
        &TransportPlaintext {
            artifact_id: id,
            kind: ArtifactKind::Attachment,
            logical_metadata: METADATA,
            blob: DOCUMENT,
        },
        Fixity::First,
    )
    .unwrap();
    assert_eq!(
        hex(&resealed.container),
        field(&c, &["sync", "artifact_container"])
    );
}

#[test]
fn the_old_standalone_hpke_sealed_key_set_opens() {
    let c = corpus();
    let keys = device(&c);
    let sealed = SealedKeySet {
        enc: raw32(&unhex(field(&c, &["sync", "sealed_key_set_enc"]))),
        ciphertext: unhex(field(&c, &["sync", "sealed_key_set_ciphertext"])),
    };
    let opened = unseal_key_set(&keys, &sealed, KEY_SET_INFO, KEY_SET_AAD).unwrap();
    assert_eq!(
        hex(opened.epoch_root.expose()),
        field(&c, &["sync", "epoch_root"])
    );
    assert_eq!(
        hex(opened.tag_secret.expose()),
        field(&c, &["sync", "tag_secret"])
    );
    // The wrong context must still be refused.
    assert!(unseal_key_set(&keys, &sealed, b"other info", KEY_SET_AAD).is_err());
    assert!(unseal_key_set(&keys, &sealed, KEY_SET_INFO, b"other aad").is_err());
}
