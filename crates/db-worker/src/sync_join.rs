//! Fetch and install a joining replica's starting snapshot. The caller supplies the already
//! verified chain and granted epoch key, and owns the backup gate and the new vault slot.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek};
use std::path::Path;
use std::sync::Arc;

use sync_core::header::parse_container;
use sync_core::membership::VerifiedState;
use sync_core::snapshot::{SnapshotError, Verified};
use sync_core::snapshot_service::{
    copy_snapshot_container, CopyError, ServiceError, SnapshotService,
};
use sync_core::status::EngineVersion;
use thiserror::Error;
use vault_crypto::sync_envelope::EpochKey;
use vault_crypto::sync_snapshot::{SnapshotOpenFailure, VerifiedOpenError};
use vault_crypto::Dek;

use crate::sync_bootstrap::{
    bootstrap_replica, BootstrapError, Bootstrapped, ClosureSource, ReplicaSource,
};

/// The authenticated snapshot and the facts needed to build its replica. Only `fetch_root` can
/// construct this value; callers cannot replace the root with a position from the service.
pub struct FetchedRoot {
    vault_id: [u8; 16],
    snapshot_id: [u8; 16],
    root: u64,
    snapshot: Verified,
    engine_version: EngineVersion,
}

impl FetchedRoot {
    /// The id of the authenticated snapshot.
    #[must_use]
    pub const fn snapshot_id(&self) -> [u8; 16] {
        self.snapshot_id
    }

    /// The last log position covered by the snapshot.
    #[must_use]
    pub const fn root(&self) -> u64 {
        self.root
    }

    /// The engine version from the authenticated header, equal to the local version.
    #[must_use]
    pub const fn engine_version(&self) -> &EngineVersion {
        &self.engine_version
    }

    /// The verified plaintext snapshot.
    #[must_use]
    pub const fn snapshot(&self) -> &Verified {
        &self.snapshot
    }
}

impl std::fmt::Debug for FetchedRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchedRoot")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

/// A refusal before any replica is built.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RootError {
    /// The service refused a read.
    #[error(transparent)]
    Service(#[from] ServiceError),
    /// The service holds no published snapshot.
    #[error("there is no published snapshot to join from")]
    NoSnapshot,
    /// Latest metadata names an epoch other than the supplied key's.
    #[error("the latest snapshot needs another key epoch")]
    WrongEpoch,
    /// The key is not for the requested vault and verified chain.
    #[error("the requested vault, granted key and verified chain do not agree")]
    KeyChainMismatch,
    /// The bounded stream copy failed.
    #[error(transparent)]
    Copy(#[from] CopyError),
    /// The container could not be authenticated or opened.
    #[error("the join snapshot could not be opened: {0}")]
    Open(SnapshotOpenFailure),
    /// The authenticated snapshot plaintext was not valid.
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    /// The service's snapshot id did not match the authenticated one.
    #[error("the returned snapshot does not match the requested snapshot id")]
    SnapshotIdMismatch,
    /// The service's position did not match the authenticated root.
    #[error("the snapshot's authenticated root disagrees with the service")]
    PositionMismatch,
    /// This client cannot safely use the snapshot's engine semantics.
    #[error("the snapshot uses another engine version; an update is required")]
    UpdateRequired,
    /// The scratch container could not be created or read.
    #[error("the temporary join container could not be created or read")]
    ScratchIo,
    /// The owned scratch container could not be removed; no root is returned.
    #[error("the temporary join container could not be removed")]
    Cleanup,
}

impl From<VerifiedOpenError> for RootError {
    fn from(error: VerifiedOpenError) -> Self {
        match error {
            VerifiedOpenError::Open(failure) => Self::Open(failure),
            VerifiedOpenError::Snapshot(error) => Self::Snapshot(error),
        }
    }
}

/// Owns only a file we created, never a pre-existing destination. The caller supplies a path
/// in its private staging directory and keeps that directory for this call alone.
struct Scratch<'a>(Option<&'a Path>);

impl Scratch<'_> {
    fn remove(&mut self) -> Result<(), RootError> {
        if let Some(path) = self.0 {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(RootError::Cleanup),
            }
            self.0 = None;
        }
        Ok(())
    }
}

impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

/// Fetch the current published snapshot, using metadata only to locate it and then checking it
/// against the authenticated header. No recorded digest is available on the joining device.
/// `dest` must be a fresh path in a private staging directory. It holds only ciphertext and is
/// removed before a result is returned. The service stream never writes more than `max_bytes`.
///
/// # Errors
/// Returns a typed [`RootError`] for a missing snapshot, refusal, mismatch or I/O failure.
pub fn fetch_root<S: SnapshotService + ?Sized>(
    service: &S,
    vault_id: &[u8; 16],
    key: &EpochKey,
    chain: &VerifiedState,
    own_engine_version: &EngineVersion,
    dest: &Path,
    max_bytes: u64,
) -> Result<FetchedRoot, RootError> {
    let latest = service
        .latest_snapshot(vault_id)?
        .ok_or(RootError::NoSnapshot)?;
    if latest.key_epoch != key.key_epoch() {
        return Err(RootError::WrongEpoch);
    }
    if key.vault_id() != vault_id
        || chain.vault_id() != vault_id
        || chain.epoch_key_commitment(key.key_epoch()) != Some(key.commitment())
    {
        return Err(RootError::KeyChainMismatch);
    }

    let mut reader = service.get_snapshot(vault_id, &latest.snapshot_id)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|_| RootError::ScratchIo)?;
    let mut scratch = Scratch(Some(dest));
    let bytes = read_bounded(file, &mut reader, max_bytes);
    scratch.remove()?;
    let bytes = bytes?;
    let parsed =
        parse_container(&bytes).map_err(|_| RootError::Open(SnapshotOpenFailure::NotASnapshot))?;
    let (snapshot, engine_version) =
        vault_crypto::sync_snapshot::open_verified_snapshot(key, chain, &parsed)?;
    let header = &parsed.header;
    if header.object_id != latest.snapshot_id {
        return Err(RootError::SnapshotIdMismatch);
    }
    if header.base_seq != latest.base_seq {
        return Err(RootError::PositionMismatch);
    }
    if &engine_version != own_engine_version {
        return Err(RootError::UpdateRequired);
    }
    Ok(FetchedRoot {
        vault_id: header.vault_id,
        snapshot_id: header.object_id,
        root: header.base_seq,
        snapshot,
        engine_version,
    })
}

/// Copy the container into the scratch file under the bound and read back what was written.
fn read_bounded(
    mut file: File,
    reader: &mut dyn Read,
    max_bytes: u64,
) -> Result<Vec<u8>, RootError> {
    let copied = copy_snapshot_container(reader, &mut file, max_bytes, None)?;
    file.rewind().map_err(|_| RootError::ScratchIo)?;
    let mut bytes = Vec::new();
    file.take(copied.len)
        .read_to_end(&mut bytes)
        .map_err(|_| RootError::ScratchIo)?;
    Ok(bytes)
}

/// Build into a new vault path. This slice does not hold any voids from the tail and does not
/// select a fallback on failure.
///
/// # Errors
/// Returns the underlying [`BootstrapError`] unchanged.
pub fn join_replica(
    path: &Path,
    dek: &Arc<Dek>,
    fetched: &FetchedRoot,
    closure: Option<ClosureSource<'_>>,
) -> Result<Bootstrapped, BootstrapError> {
    bootstrap_replica(
        path,
        dek,
        &ReplicaSource {
            vault_id: fetched.vault_id,
            root: fetched.root,
            snapshot: &fetched.snapshot,
            engine_version: &fetched.engine_version,
            // Fetch already checked that the header's version equals the local version.
            own_engine_version: &fetched.engine_version,
            held_voids: &[],
            closure,
        },
    )
}
