//! The revocation cutover and the forced rotation (`vault-format.md` C.7, C.9 "Re-addressing at a key-
//! changing epoch" and "The attempt's rows"; `personal-cfo-1cltt.6`, `C4a`).
//!
//! [`cutover_or_rotate`] moves the vault from `K_e` to a fresh `K_{e+1}` in one compare-and-swap at the
//! log head `h`: the signed records (a cutover's `revoke` record and its epoch record, or a rotation's
//! epoch record alone), every live artifact re-addressed and re-sealed under `K_{e+1}`, and the
//! snapshot exported from the state **of the log at `h`**, all installed by one `installEpoch`. It is
//! one library function over explicit inputs, not a UI command, and it persists no chain state: the
//! verified chain and the pulled tail are the caller's (`personal-cfo-elciw`), and the chain is
//! recorded through [`ChainRecorder`].
//!
//! # Order
//!
//! 1. **Refuse** a stopped or halted replica, before any key is read, any counter is spent or any
//!    request is made (Addendum D rule 5). The text keeps the operator order: the void comes first.
//!    Then refuse a chain of another vault, before an attempt is read, promoted or deleted.
//! 2. **Settle earlier attempts** against the chain ([`resume_cutover`]): an attempt the chain shows
//!    installed is promoted, one it shows another commitment against is deleted, and one the chain
//!    does not show is left alone. Nothing is ever deleted blindly.
//! 3. **Check the head**: the device must have pulled to the service's head `h`
//!    ([`CutoverError::NotAtHead`]); a head that moves afterwards is a lost compare-and-swap. A
//!    recorded void that reaches past the base image is refused here too
//!    ([`CutoverError::VoidAfterBase`]).
//! 4. **Build the records** with a fresh `K_{e+1}` on every attempt, and accept them as the sealer, so
//!    the key that seals comes from the same verified path any recipient takes.
//! 5. **Re-address the closure** (`readdress_closure`), then **export** the snapshot at `h`
//!    (`export_cutover_at_head`, from the base image plus the pulled tail, never the live vault)
//!    naming exactly the re-addressed closure and recording the whole void ledger, then **publish**
//!    it as a [`PublishKind::KeyChanging`]. A closure or a ledger that is not the exported state's
//!    discards this attempt's rows and stages nothing.
//! 6. **On install**, the device accepts the records the service installed (never the in-memory key),
//!    checks the answer (the epoch record's id, the epoch, the membership head, and the position
//!    equal to `h`), installs
//!    `K_{e+1}`, records the chain, and promotes the attempt whose commitment the **installed record**
//!    carries. **On a lost compare-and-swap** (`HeadMismatch`) it discards the attempt, zeroizes the
//!    key and answers [`CutoverOutcome::HeadMoved`]; the caller pulls and tries again with a fresh
//!    key. An earlier attempt the chain has not settled is **not** deleted when a retry starts: the
//!    chain this device holds may simply be behind, and that attempt may have been installed by an
//!    answer that was lost. It is deleted when this attempt installs (one record per epoch, so every
//!    other attempt at the epoch has lost) or when the chain shows another commitment at its epoch.
//!
//! An answer that is lost (`Unavailable`) leaves the attempt's rows and its saved container where they
//! are: the next call, or [`resume_cutover`] at open, reads the chain and decides.
//!
//! **Residual.** The saved container of a lost answer stays in `sync/snapshots`, also after
//! [`resume_cutover`] settles the attempt, which holds no snapshot id to remove it by. It is
//! ciphertext under `K_{e+1}`. Cleaning it up belongs to the open path (`personal-cfo-elciw`),
//! which holds the record ids.

use platform_traits::{RollbackWitness, SecretStore};
use sync_core::artifact_transport::ArtifactTransport;
use sync_core::epoch_position::{check_snapshot_position, EpochPositionError};
use sync_core::membership::VerifiedState;
use sync_core::snapshot_service::{InstalledEpoch, ServiceError, SnapshotService, SnapshotSource};
use sync_core::status::SyncStatus;
use thiserror::Error;
use vault_crypto::sync_counter::CounterRegister;
use vault_crypto::sync_custody::{CustodyError, SyncKeyCustody};
use vault_crypto::sync_envelope::SealerIdentity;
use vault_crypto::sync_records::{
    accept_records, create_key_changing, AcceptError, Accepted, BuildError, RevokeTarget,
};
use vault_crypto::sync_snapshot::{SavedSnapshotFiles, SnapshotFields, SnapshotSealer};
use vault_crypto::sync_snapshot_flow::{
    key_changing_snapshot_id, publish_keeping_saved, PublishError, PublishKind, PublishOutcome,
    PublishRequest,
};

use crate::base_image::{saved_snapshots_dir, BaseImageStatus};
use crate::rebase::PulledEnvelope;
use crate::sync_artifacts::MappingError;
use crate::sync_cutover_closure::{CutoverClosureError, LostArtifact};
use crate::sync_cutover_source::{recorded_voids, CutoverSourceError};
use crate::sync_register::SqliteRegisterStore;
use crate::{DbError, DbWorker, ENGINE_VERSION};

/// What the verified chain shows for one key epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainEpoch {
    /// An epoch record at this key epoch is on the chain, with this `key_commitment_ke`.
    Installed([u8; 32]),
    /// The chain this device has verified shows no record at this key epoch (yet).
    Absent,
}

/// Why the chain could not be read.
#[derive(Debug, Error)]
#[error("the verified chain could not be read")]
pub struct ChainReadError;

/// The verified chain, as a settlement of an attempt needs it: the commitment the chain carries at a
/// key epoch. The persisted chain is `personal-cfo-elciw`'s; a [`VerifiedState`] is one.
pub trait ChainRead {
    /// The vault the chain is of. A chain of another vault settles nothing.
    fn vault_id(&self) -> [u8; 16];

    /// What the chain shows at `key_epoch`.
    ///
    /// # Errors
    /// [`ChainReadError`].
    fn epoch_at(&self, key_epoch: u64) -> Result<ChainEpoch, ChainReadError>;
}

impl ChainRead for VerifiedState {
    fn vault_id(&self) -> [u8; 16] {
        // The inherent method, which answers a reference.
        *VerifiedState::vault_id(self)
    }

    fn epoch_at(&self, key_epoch: u64) -> Result<ChainEpoch, ChainReadError> {
        Ok(self
            .epoch_key_commitment(key_epoch)
            .map_or(ChainEpoch::Absent, ChainEpoch::Installed))
    }
}

/// Why the installed chain could not be recorded.
#[derive(Debug, Error)]
#[error("the installed chain could not be recorded")]
pub struct ChainRecordError;

/// What a recorder is handed after the service installed an epoch.
pub struct InstalledChain<'a> {
    /// The accepted chain after the installed records, as `accept_records` verified it from the
    /// records the service installed.
    pub accepted: &'a Accepted,
    /// The service's answer. Its epoch record id, key epoch, position and membership head were
    /// checked; its `ordinal` is the service's claim, which the device cannot verify here.
    pub installed: &'a InstalledEpoch,
    /// The `revoke` record that was installed, for a cutover.
    pub membership_record: Option<&'a [u8]>,
    /// The epoch record that was installed.
    pub epoch_record: &'a [u8],
}

/// Where the chain after an install is persisted. The persisted chain is `personal-cfo-elciw`'s (the
/// newest verified membership head, the accepted epoch chain and the per-position record map under
/// the anti-rollback witness): this crate writes none of it.
pub trait ChainRecorder {
    /// Record the chain after an installed epoch.
    ///
    /// # Errors
    /// [`ChainRecordError`]; the install already happened, and [`resume_cutover`] still promotes the
    /// attempt once the chain shows it.
    fn record(&self, installed: &InstalledChain<'_>) -> Result<(), ChainRecordError>;
}

/// One cutover or rotation attempt's inputs.
pub struct CutoverRequest<'a> {
    /// The verified chain up to the current head.
    pub chain: &'a VerifiedState,
    /// The replica's sync status: a stopped or halted replica is refused before anything.
    pub status: &'a SyncStatus,
    /// This device's id.
    pub device_id: [u8; 16],
    /// The device to revoke (a cutover, `reason 2`), or `None` for a forced rotation (`reason 4`).
    pub revoke: Option<RevokeTarget>,
    /// The log head `h` this device has pulled to and applied.
    pub head: u64,
    /// The pulled envelopes `(base_seq, h]`, in order.
    pub tail: &'a [PulledEnvelope<'a>],
    /// When the records are issued (Unix seconds).
    pub issued_at: i64,
}

/// How an attempt ended, short of an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CutoverOutcome {
    /// The epoch is installed and its attempt promoted.
    Installed {
        /// The epoch now in force.
        key_epoch: u64,
        /// The log head it was installed at.
        position: u64,
        /// How many artifacts the new epoch's closure holds.
        closure: usize,
    },
    /// The head moved before the compare-and-swap. Nothing was installed, the attempt's rows and its
    /// key are gone, and the caller pulls and tries again with a fresh key.
    HeadMoved {
        /// The head the service reported.
        service_head: u64,
    },
}

/// Why a cutover or rotation did not finish.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CutoverError {
    /// The chain handed over is another vault's. Refused before an attempt is read or changed.
    #[error("the chain is not this vault's")]
    WrongVault,
    /// A recorded void reaches past the base image, so the snapshot cannot be built from it.
    /// Refused before anything is made; the base advances first.
    #[error(
        "a void reaches position {last}, after the base image at {base_seq}: advance the base before the cutover"
    )]
    VoidAfterBase {
        /// The base image's position.
        base_seq: i64,
        /// The last position the newest void skips.
        last: u64,
    },
    /// The replica is halted at a poisoned position (Addendum D rule 5). Refused before anything.
    #[error("sync is halted: the void comes first and the cutover after it")]
    Halted,
    /// The replica is stopped at an invalid envelope or an engine version it does not run (Addendum
    /// D rule 5). Refused before anything.
    #[error("sync is stopped: the void comes first and the cutover after it")]
    Stopped,
    /// The service's head is not the position this device has pulled to. Nothing was made.
    #[error("pull to the log head before the cutover: this device is at {local}, the service at {service}")]
    NotAtHead {
        /// The position this device has applied.
        local: u64,
        /// The service's head.
        service: u64,
    },
    /// Some artifacts of the closure are lost: the service does not hold them and no local copy is
    /// the published plaintext. Nothing was sealed or put; the owner is asked once (the lost-set
    /// confirmation).
    #[error("{} artifacts of the closure are lost", .0.len())]
    ArtifactsLost(Vec<LostArtifact>),
    /// The answer to the install is not the record that was sent (its id, its epoch or its
    /// membership head). Nothing was promoted.
    #[error("the service's answer is not the epoch that was installed")]
    InstalledMismatch,
    /// A key could not be read or installed.
    #[error("{0}")]
    Custody(CustodyError),
    /// The records could not be built.
    #[error("{0}")]
    Build(BuildError),
    /// The records could not be accepted.
    #[error("{0}")]
    Accept(AcceptError),
    /// The closure could not be re-addressed (other than a lost artifact).
    #[error("{0}")]
    Closure(CutoverClosureError),
    /// The snapshot could not be exported at the head.
    #[error("{0}")]
    Source(CutoverSourceError),
    /// The publish was refused or failed. A lost answer (`Unavailable`) may have taken effect: the
    /// chain settles it ([`resume_cutover`]).
    #[error("{0}")]
    Publish(PublishError),
    /// The service did not answer the head.
    #[error("{0}")]
    Service(ServiceError),
    /// The position the service reported is not the snapshot's `base_seq`.
    #[error("{0}")]
    Position(EpochPositionError),
    /// The chain could not be read or recorded.
    #[error("the chain could not be read or recorded")]
    Chain,
    /// The attempt's rows could not be read or written.
    #[error("{0}")]
    Mapping(MappingError),
    /// The database failed.
    #[error("{0}")]
    Db(DbError),
    /// The saved snapshot directory could not be created.
    #[error("the saved snapshot directory could not be created")]
    Io,
}

macro_rules! from_error {
    ($($ty:ty => $variant:ident),* $(,)?) => {$(
        impl From<$ty> for CutoverError {
            fn from(error: $ty) -> Self {
                Self::$variant(error)
            }
        }
    )*};
}

from_error! {
    CustodyError => Custody,
    BuildError => Build,
    AcceptError => Accept,
    CutoverSourceError => Source,
    PublishError => Publish,
    ServiceError => Service,
    EpochPositionError => Position,
    MappingError => Mapping,
    DbError => Db,
}

impl From<CutoverClosureError> for CutoverError {
    fn from(error: CutoverClosureError) -> Self {
        match error {
            CutoverClosureError::CutoverArtifactsLost(lost) => Self::ArtifactsLost(lost),
            other => Self::Closure(other),
        }
    }
}

impl From<ChainReadError> for CutoverError {
    fn from(_: ChainReadError) -> Self {
        Self::Chain
    }
}

impl From<ChainRecordError> for CutoverError {
    fn from(_: ChainRecordError) -> Self {
        Self::Chain
    }
}

/// What [`resume_cutover`] did with the attempts the vault holds rows for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settled {
    /// Attempts the chain shows installed: their rows were promoted into `sync_artifacts` and the
    /// live closure rebuilt, with the commitment and the epoch.
    pub promoted: Vec<([u8; 32], u64)>,
    /// Attempts the chain shows another commitment against (a lost compare-and-swap, or an
    /// attempt a later epoch superseded): their rows were deleted.
    pub discarded: Vec<([u8; 32], u64)>,
    /// Attempts the chain does not show: left as they are, because the chain this device has
    /// verified may simply not be current. They are removed by the next attempt's fresh key, or when
    /// the chain shows another commitment at their epoch.
    pub pending: Vec<([u8; 32], u64)>,
}

/// Settle every attempt the vault holds rows for against `chain`, at open and before a new attempt:
/// **a crash after the service accepted the epoch resumes by promoting the attempt the chain shows,
/// and a lost compare-and-swap is deleted only because the chain shows another commitment.** Nothing
/// is deleted blindly and no in-memory "current attempt" is ever promoted.
///
/// # Errors
/// [`CutoverError`]; an attempt settled before the error stays settled. A chain of another vault is
/// [`CutoverError::WrongVault`], and no attempt is read or changed.
pub fn resume_cutover(worker: &DbWorker, chain: &impl ChainRead) -> Result<Settled, CutoverError> {
    if chain.vault_id() != *worker.vault_id()?.as_bytes() {
        return Err(CutoverError::WrongVault);
    }
    let mut settled = Settled::default();
    for (commitment, key_epoch) in worker.cutover_attempts()? {
        match chain.epoch_at(key_epoch)? {
            ChainEpoch::Installed(installed) if installed == commitment => {
                worker.promote_cutover_attempt(&commitment, key_epoch)?;
                settled.promoted.push((commitment, key_epoch));
            }
            ChainEpoch::Installed(_) => {
                worker.discard_cutover_attempt(&commitment)?;
                settled.discarded.push((commitment, key_epoch));
            }
            ChainEpoch::Absent => settled.pending.push((commitment, key_epoch)),
        }
    }
    Ok(settled)
}

/// Run one cutover (`request.revoke` names the device) or forced rotation (`None`). See the module
/// comment for the order and for what is refused before anything is made.
///
/// # Errors
/// A [`CutoverError`]. [`CutoverError::Halted`], [`CutoverError::Stopped`] and
/// [`CutoverError::WrongVault`] change nothing. Every later refusal comes after [`resume_cutover`],
/// which may already have promoted or deleted earlier attempts. A closure or void list that is not
/// the exported state's discards this attempt's rows; any other error after they are written and
/// before the install leaves them for the chain to settle.
#[allow(clippy::too_many_lines)]
pub fn cutover_or_rotate<W, Service, Artifacts>(
    worker: &DbWorker,
    secrets: &dyn SecretStore,
    witness: &W,
    service: &Service,
    artifacts: &Artifacts,
    recorder: &dyn ChainRecorder,
    request: &CutoverRequest<'_>,
) -> Result<CutoverOutcome, CutoverError>
where
    W: RollbackWitness,
    Service: SnapshotService,
    Artifacts: ArtifactTransport,
{
    // 1. Addendum D rule 5, before a key is read, a counter spent or a request made.
    match request.status {
        SyncStatus::Healthy => {}
        SyncStatus::Halted(_) => return Err(CutoverError::Halted),
        _ => return Err(CutoverError::Stopped),
    }
    let vault_id = *worker.vault_id()?.as_bytes();
    if ChainRead::vault_id(request.chain) != vault_id {
        return Err(CutoverError::WrongVault);
    }

    // 2. Earlier attempts, settled against the chain this device has verified.
    resume_cutover(worker, request.chain)?;

    // 3. The device has pulled to the service's head.
    let service_head = service.log_head(&vault_id)?;
    if service_head != request.head {
        return Err(CutoverError::NotAtHead {
            local: request.head,
            service: service_head,
        });
    }
    // The snapshot is built from the base image and the tail, and a tail cannot cross a void.
    let voids = recorded_voids(worker)?;
    if let BaseImageStatus::Ready { base_seq } = worker.base_image_status()? {
        let base = u64::try_from(base_seq).unwrap_or(0);
        if let Some(last) = voids.iter().map(|v| v.last).filter(|&l| l > base).max() {
            return Err(CutoverError::VoidAfterBase { base_seq, last });
        }
    }

    // 4. Records under a fresh `K_{e+1}`, accepted as the sealer so the sealing key comes from the
    //    verified path.
    let custody = SyncKeyCustody::new(secrets, vault_id);
    let keys = custody.load_device_keys()?;
    let tag_secret = custody.load_tag_secret(request.chain)?;
    let old_key = custody.load_epoch_key(request.chain, request.chain.key_epoch())?;
    let records = create_key_changing(
        request.chain,
        &keys,
        request.revoke.as_ref(),
        &tag_secret,
        request.issued_at,
    )?;
    let memberships: Vec<&[u8]> = records.membership.iter().map(Vec::as_slice).collect();
    let attempt = accept_records(
        request.chain,
        &memberships,
        &[records.epoch.as_slice()],
        &keys,
    )?;
    let install = attempt
        .installs
        .first()
        .ok_or(CutoverError::InstalledMismatch)?;
    let new_key = &install.epoch_key;
    if new_key.key_epoch() != old_key.key_epoch() + 1 {
        return Err(CutoverError::InstalledMismatch);
    }
    let commitment = new_key.commitment();

    // 5. Re-address, export at the head, publish.
    let closure = worker.readdress_closure(artifacts, &old_key, new_key)?;
    let exported = worker
        .export_cutover_at_head(request.head, request.tail, &closure, &voids)
        .or_else(|error| -> Result<_, CutoverError> {
            // This attempt was never sent, so it cannot have been installed.
            if matches!(
                error,
                CutoverSourceError::ClosureNotAtHead { .. }
                    | CutoverSourceError::VoidLedgerNotAtHead
            ) {
                worker.discard_cutover_attempt(&commitment)?;
            }
            Err(CutoverError::from(error))
        })?;
    let snapshot_id = key_changing_snapshot_id(&install.record_id);
    let identity = SealerIdentity {
        vault_id,
        device_id: request.device_id,
        fingerprint: keys.public().fingerprint,
    };
    let snapshots = saved_snapshots_dir(worker.db_path());
    std::fs::create_dir_all(&snapshots).map_err(|_| CutoverError::Io)?;
    let files = SavedSnapshotFiles::new(&snapshots);
    let store = SqliteRegisterStore::new(worker);
    let register = CounterRegister::new(&store, witness);
    let sealer = SnapshotSealer {
        register: &register,
        files: &files,
        key: new_key,
        sealer: &identity,
        chain: &attempt.state,
    };
    let published = publish_keeping_saved(
        service,
        &sealer,
        request.status,
        &PublishRequest {
            kind: PublishKind::KeyChanging {
                membership_record: records.membership.as_deref(),
                epoch_record: &records.epoch,
            },
            source: SnapshotSource::StateAtHead {
                head: exported.head,
            },
            fields: SnapshotFields {
                object_id: snapshot_id,
                base_seq: exported.head,
                payload_schema_version: crate::payload::PAYLOAD_SCHEMA_VERSION,
                engine_version: ENGINE_VERSION.to_owned(),
                schema_version: u32::try_from(worker.schema_version())
                    .map_err(|_| CutoverError::Io)?,
            },
            plaintext: &exported.plaintext,
        },
    );
    let installed = match published {
        Ok(PublishOutcome::EpochInstalled(installed)) => installed,
        Ok(_) => return Err(PublishError::GenesisSource.into()),
        // The compare-and-swap was lost: the attempt is abandoned, its rows and its saved container
        // are dropped, and the key goes out of scope (zeroized) with this call.
        Err(PublishError::Service(ServiceError::HeadMismatch { head })) => {
            worker.discard_cutover_attempt(&commitment)?;
            sealer
                .discard(&snapshot_id)
                .map_err(PublishError::Snapshot)?;
            return Ok(CutoverOutcome::HeadMoved { service_head: head });
        }
        Err(other) => return Err(other.into()),
    };

    // 6. Accept the records the service INSTALLED, never the key that sealed them.
    let accepted = accept_records(
        request.chain,
        &memberships,
        &[records.epoch.as_slice()],
        &keys,
    )?;
    let installed_key = &accepted
        .installs
        .first()
        .ok_or(CutoverError::InstalledMismatch)?;
    if installed.epoch_record_id != installed_key.record_id
        || installed.key_epoch != installed_key.epoch_key.key_epoch()
        || Some(installed.membership_head) != accepted.state.head_id()
    {
        return Err(CutoverError::InstalledMismatch);
    }
    check_snapshot_position(installed.position, exported.head)?;
    custody.install(&accepted)?;
    recorder.record(&InstalledChain {
        accepted: &accepted,
        installed: &installed,
        membership_record: records.membership.as_deref(),
        epoch_record: &records.epoch,
    })?;
    let installed_commitment = installed_key.epoch_key.commitment();
    worker.promote_cutover_attempt(&installed_commitment, installed.key_epoch)?;
    worker.discard_cutover_attempts_except(installed.key_epoch, &installed_commitment)?;
    sealer
        .discard(&snapshot_id)
        .map_err(PublishError::Snapshot)?;
    Ok(CutoverOutcome::Installed {
        key_epoch: installed.key_epoch,
        position: installed.position,
        closure: closure.len(),
    })
}
