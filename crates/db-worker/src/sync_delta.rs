//! What an envelope that names class-1b artifacts needs around it (`vault-format.md` C.4 and C.9):
//! the producer's delta, with every receipt recorded before the envelope is sealed, the recovery of
//! an object the service lacks before saved bytes are sent again, and the live-closure rows an
//! accepted envelope adds.
//!
//! Nothing here defines a format: the objects are [`crate::sync_produce`]'s, and the verdict on a
//! delta is `check_delta`'s. There is no production [`ArtifactTransport`]; the caller supplies one.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension};
use sync_core::artifact::{ArtifactId, MAX_ARTIFACT_CONTAINER};
use sync_core::artifact_closure::{check_delta, BoundPlaintext, LogicalRef, PayloadRef};
use sync_core::artifact_transport::{ArtifactTransport, TransportError};
use sync_core::envelope::{BoundArtifact, BoundManifest};
use vault_crypto::sync_artifact::{open_artifact, SealedArtifact};
use vault_crypto::sync_artifact_flow::{
    fetch_container, put_sealed, FetchError, PublishError, Published,
};
use vault_crypto::sync_envelope::EpochKey;

use crate::sync_artifacts::{self, ArtifactKind};
use crate::sync_live_closure::{self, LiveEntry};
use crate::sync_produce::{BatchUse, ProduceError, ProducedArtifact};
use crate::sync_push::PushError;
use crate::sync_references::closure_references;
use crate::{DbError, DbWorker, WriteCommand};

/// The artifact service and the permit that is asked before every call to it.
#[derive(Clone, Copy)]
pub(crate) struct ArtifactAccess<'a> {
    pub(crate) transport: &'a dyn ArtifactTransport,
    pub(crate) permit: &'a dyn Fn() -> bool,
}

fn vault<E>(_: E) -> PushError {
    PushError::Vault
}

/// Whether a failed publication may succeed unchanged later, or needs something to change.
fn push_error(error: ProduceError) -> PushError {
    match error {
        ProduceError::Publish(PublishError::Transport(
            TransportError::ObjectConflict | TransportError::PayloadTooLarge,
        )) => PushError::Artifact,
        ProduceError::Publish(PublishError::Transport(_)) | ProduceError::Status => {
            PushError::ArtifactUnavailable
        }
        _ => PushError::Artifact,
    }
}

pub(crate) fn batch_of(conn: &Connection, record: &[u8; 16]) -> Result<[u8; 16], PushError> {
    let batch: Option<Vec<u8>> = conn
        .query_row(
            "SELECT r.source_batch_id FROM source_records r JOIN source_batches b
             ON b.id = r.source_batch_id WHERE r.id = ?1 AND b.status <> 'parsing'",
            [record.as_slice()],
            |r| r.get(0),
        )
        .optional()
        .map_err(vault)?;
    batch
        .and_then(|batch| <[u8; 16]>::try_from(batch).ok())
        .ok_or(PushError::Unsealable)
}

pub(crate) fn check_batches<'a>(
    worker: &DbWorker,
    commands: impl Iterator<Item = &'a WriteCommand>,
) -> Result<(), PushError> {
    let conn = worker.read_connection()?;
    for reference in commands.flat_map(closure_references) {
        if let PayloadRef::Record(record) = reference {
            batch_of(&conn, &record)?;
        }
    }
    Ok(())
}

/// Restore only this producer's recorded bytes, and prove membership from
/// the service response even after a successful re-put. Corruption is not loss.
fn fetch_held(
    worker: &DbWorker,
    access: &ArtifactAccess<'_>,
    key: &EpochKey,
    entry: &LiveEntry,
) -> Result<Vec<u8>, PushError> {
    let fetch = || {
        if !(access.permit)() {
            return Err(FetchError::Unavailable);
        }
        fetch_container(access.transport, key, &entry.id, &entry.ciphertext_sha256)
    };
    match fetch() {
        Ok(bytes) => Ok(bytes),
        Err(FetchError::Missing) => {
            let stored = sync_artifacts::lookup(
                &worker.read_connection()?,
                key.key_epoch(),
                entry.id.as_bytes(),
            )
            .map_err(vault)?
            .ok_or(PushError::Artifact)?;
            if stored.origin != sync_artifacts::Origin::Produced {
                return Err(PushError::ArtifactUnavailable);
            }
            if stored.mapping.ciphertext_sha256 != entry.ciphertext_sha256
                || stored.descriptor.is_none()
            {
                return Err(PushError::Artifact);
            }
            worker
                .reput_closure_permitted(access.transport, key, &[entry.id], access.permit)
                .map_err(push_error)?;
            fetch().map_err(|_| PushError::ArtifactUnavailable)
        }
        Err(_) => Err(PushError::ArtifactUnavailable),
    }
}

/// The delta of `command` under `key`'s epoch. An object the live closure holds is named by the
/// ids and hashes bound there; any other is published, its receipt recorded, and judged as a
/// receiver will judge it. Nothing is reserved or sealed here, so an interrupted upload leaves the
/// command as it was and a later call puts the same bytes.
pub(crate) fn command_delta(
    worker: &DbWorker,
    access: &ArtifactAccess<'_>,
    key: &EpochKey,
    command: &WriteCommand,
) -> Result<BoundManifest, PushError> {
    let references = closure_references(command);
    if references.is_empty() {
        return Ok(BoundManifest::empty());
    }
    let (live, held, wanted) = {
        let conn = worker.read_connection()?;
        let live = sync_live_closure::load(&conn, key.key_epoch()).map_err(vault)?;
        let held = sync_live_closure::entries(&conn, key.key_epoch()).map_err(vault)?;
        let mut wanted = Vec::with_capacity(references.len());
        for reference in &references {
            let logical = match reference {
                PayloadRef::Attachment(id) => LogicalRef::Attachment(*id),
                PayloadRef::Record(record) => LogicalRef::Batch(batch_of(&conn, record)?),
            };
            wanted.push(logical);
        }
        (live, held, wanted)
    };

    let mut bound: BTreeMap<[u8; 32], [u8; 32]> = BTreeMap::new();
    let mut included = BTreeSet::new();
    let mut sealed: Vec<(ArtifactId, [u8; 32], Vec<u8>)> = Vec::new();
    for logical in wanted {
        if !included.insert(logical) {
            continue;
        }
        let mut already = held.iter().filter(|e| e.logical == logical).peekable();
        if already.peek().is_some() {
            // Local source_records can grow after publication. Only the original
            // hash-bound parts prove which records a receiver will actually see.
            for entry in already {
                let container = fetch_held(worker, access, key, entry)?;
                sealed.push((entry.id, entry.ciphertext_sha256, container));
                bound.insert(*entry.id.as_bytes(), entry.ciphertext_sha256);
            }
            continue;
        }
        let mut put =
            |id: &ArtifactId, object: &SealedArtifact| -> Result<Published, PublishError> {
                if !(access.permit)() {
                    return Err(PublishError::Transport(TransportError::Unavailable));
                }
                let answer = put_sealed(access.transport, key, id, object)?;
                sealed.push((
                    *id,
                    object.receipt.ciphertext_sha256,
                    object.container.clone(),
                ));
                Ok(answer)
            };
        let produced: Vec<ProducedArtifact> = match logical {
            LogicalRef::Attachment(id) => worker
                .produce_attachment_with(key, &id, &mut put)
                .map(|one| vec![one]),
            LogicalRef::Batch(id) => {
                worker.produce_batch_for(key, &id, BatchUse::Envelope, &mut put)
            }
        }
        .map_err(push_error)?;
        bound.extend(
            produced
                .iter()
                .map(|one| (*one.id.as_bytes(), one.ciphertext_sha256)),
        );
    }

    // C.4 "Push and producer rules" (3): stage 9 against this device's own artifacts.
    {
        let opened = sealed
            .iter()
            .map(|(id, hash, container)| {
                open_artifact(key, id, container, MAX_ARTIFACT_CONTAINER)
                    .map(|artifact| (artifact, *hash))
                    .map_err(|_| PushError::Artifact)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let plaintexts: Vec<BoundPlaintext<'_>> = opened
            .iter()
            .map(|(artifact, hash)| BoundPlaintext {
                plaintext: artifact.plaintext(),
                ciphertext_sha256: *hash,
            })
            .collect();
        check_delta(&references, &plaintexts, &live).map_err(|_| PushError::Artifact)?;
    }

    BoundManifest::new(
        bound
            .into_iter()
            .map(|(id, ciphertext_sha256)| BoundArtifact {
                id,
                ciphertext_sha256,
            })
            .collect(),
    )
    .map_err(|_| PushError::Unsealable)
}

/// Before saved envelopes are sent again: put again whatever the service no longer holds of the
/// artifacts they name (AC5). It seals the recorded plaintext at the recorded address only.
pub(crate) fn restore_missing(
    worker: &DbWorker,
    access: &ArtifactAccess<'_>,
    key: &EpochKey,
    ids: &[[u8; 32]],
) -> Result<(), PushError> {
    if ids.is_empty() {
        return Ok(());
    }
    let ids: Vec<ArtifactId> = ids.iter().copied().map(ArtifactId::from_derived).collect();
    worker
        .reput_closure_permitted(access.transport, key, &ids, access.permit)
        .map_err(push_error)
}

/// The live-closure rows of a received delta, read from the mappings materialization recorded.
pub(crate) fn delta_entries(
    conn: &Connection,
    key_epoch: u64,
    delta: &BoundManifest,
) -> Result<Vec<LiveEntry>, PushError> {
    delta
        .entries()
        .iter()
        .map(|entry| {
            let stored = sync_artifacts::lookup(conn, key_epoch, &entry.id)
                .map_err(vault)?
                .ok_or(PushError::Vault)?;
            let logical = match stored.mapping.kind {
                ArtifactKind::Attachment => LogicalRef::Attachment(stored.mapping.logical_id),
                ArtifactKind::BatchPart { .. } => LogicalRef::Batch(stored.mapping.logical_id),
            };
            Ok(LiveEntry {
                id: ArtifactId::from_derived(entry.id),
                ciphertext_sha256: entry.ciphertext_sha256,
                logical,
            })
        })
        .collect()
}

/// The artifacts this device published, with a receipt, for objects the live closure does not
/// hold yet. Read in the transaction that empties the outbox: every command is then accepted, so
/// those still reachable are referenced by the log, and the prune drops the rest.
pub(crate) fn published_since(
    conn: &Connection,
    key_epoch: u64,
) -> Result<Vec<LiveEntry>, PushError> {
    let epoch = i64::try_from(key_epoch).map_err(vault)?;
    let mut statement = conn
        .prepare(
            "SELECT a.sync_artifact_id, a.ciphertext_sha256, a.kind, a.logical_id
               FROM sync_artifacts a
              WHERE a.key_epoch = ?1 AND a.origin = 'produced' AND a.receipt_at IS NOT NULL
                AND NOT EXISTS (
                    SELECT 1 FROM sync_live_closure c
                     WHERE c.key_epoch = a.key_epoch AND c.logical_id = a.logical_id
                       AND c.logical_kind = CASE a.kind WHEN 1 THEN 'attachment' ELSE 'batch' END)",
        )
        .map_err(vault)?;
    let rows = statement
        .query_map([epoch], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })
        .map_err(vault)?;
    let mut entries = Vec::new();
    for row in rows {
        let (id, hash, kind, logical) = row.map_err(|e| PushError::from(DbError::from(e)))?;
        let logical = <[u8; 16]>::try_from(logical).map_err(vault)?;
        entries.push(LiveEntry {
            id: ArtifactId::from_derived(<[u8; 32]>::try_from(id).map_err(vault)?),
            ciphertext_sha256: <[u8; 32]>::try_from(hash).map_err(vault)?,
            logical: if kind == 1 {
                LogicalRef::Attachment(logical)
            } else {
                LogicalRef::Batch(logical)
            },
        });
    }
    Ok(entries)
}
