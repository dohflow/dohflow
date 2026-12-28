//! One step of the Sync cycle (A3-1): send what is unsent, or prepare the rebuild that takes in
//! what the log holds past the base.
//!
//! [`step`] decides and prepares. It installs nothing, sends no acknowledgement, loads no key,
//! reads no setting and has no clock or thread; it has no caller outside its tests. A [`Stop`] is
//! worked out again on every call and stored nowhere. The step writes nothing to say that it
//! stopped. Before a service stop, [`crate::sync_push::push_pending`] may already have saved
//! newly sealed entries and their counters, or bound accepted entries before confirming them.
//! The step leaves that durable retry evidence in place.

use std::cell::Cell;
use std::path::Path;

use platform_traits::RollbackWitness;
use sync_core::artifact_transport::ArtifactTransport;
use sync_core::producer::UploadApproved;
use uuid::Uuid;
use vault_crypto::sync_envelope::{Verdict, Wait};

use crate::base_image::BaseImageStatus;
use crate::rebase::RebaseError;
use crate::sync_delta::ArtifactAccess;
use crate::sync_push::{
    push_run, Accepted, Admission, Confirmed, LogError, LogService, PulledEntry, PushDevice,
    PushError,
};
use crate::sync_rebase::{prepare_follow_with, prepare_rebase_with, PrepareError, PreparedRebase};
use crate::sync_receive::ReceiveError;
use crate::DbWorker;

/// Why the service did not give the last call a usable answer. Only [`CycleService::take_stop`]
/// carries it: to the push and the rebase such a call is one with no answer, so a refusal is never
/// read as "not accepted".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStop {
    /// A lost answer, a server error or a rate limit.
    Waiting {
        /// The seconds the service asked the client to wait, if it named any.
        retry_after: Option<u64>,
    },
    /// The service speaks a protocol or suite this build does not.
    UpdateRequired,
    /// The log holds a void, which this build does not process.
    VoidInLog,
    /// The log no longer reaches back to the base, or holds more than one catch-up takes.
    TooFarBehind,
    /// The service is taking no writes.
    WritesSuspended,
    /// The log is in a key epoch whose record this device's verified chain does not hold.
    ChainBehind,
    /// Any other refusal, by its registry name.
    Denied(&'static str),
    /// An identity is bound to a different envelope.
    ProtocolFork,
    /// The answer could not be read, was too large, had a gap or used an unknown code.
    BadAnswer,
    /// The client would not send the request.
    NotSent,
}

/// The Sync service as one cycle uses it.
///
/// Every answer that is not a success, [`LogError::HeadMismatch`] or [`LogError::ProtocolFork`] is
/// [`LogError::ResponseLost`], with the reason kept for [`CycleService::take_stop`].
pub trait CycleService: LogService {
    /// Tell the service this device has applied the log up to `seq`. [`step`] never calls it.
    ///
    /// # Errors
    /// [`LogError`].
    fn ack(&mut self, seq: u64) -> Result<(), LogError>;

    /// Why the last call failed, if it named a reason. Every call clears the one before it, and so
    /// does this.
    fn take_stop(&mut self) -> Option<ServiceStop>;
}

/// What one step did.
#[derive(Debug)]
pub enum Step {
    /// Nothing is unsent and the log holds nothing past the base.
    Idle {
        /// The position of the base.
        head: u64,
    },
    /// Commands were found in the pulled log and removed from the outbox.
    Confirmed(Vec<Confirmed>),
    /// A rebuilt vault is ready. It is not installed.
    Swap(Box<PreparedRebase>),
}

/// What made a step halt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// The log holds another envelope than the one saved, or the service gave a position that
    /// cannot be its own.
    Fork {
        /// The command.
        command_id: Uuid,
        /// The position.
        seq: u64,
    },
    /// The log has nothing where the service said it holds the command.
    LostWrite {
        /// The command.
        command_id: Uuid,
        /// The position.
        seq: u64,
    },
    /// An identity is bound to two envelopes.
    ProtocolFork,
    /// An envelope did not pass the receiver checks, or could not be applied.
    RefusedEnvelope {
        /// The position.
        seq: u64,
    },
    /// The log holds another command under the id of one this device applied.
    OwnCommandDiffers {
        /// The command.
        command_id: Uuid,
        /// The position.
        seq: u64,
    },
    /// The log holds a command that is still waiting for a choice.
    WaitingCommandInLog {
        /// The command.
        command_id: Uuid,
        /// The position.
        seq: u64,
    },
    /// The log and the outbox disagree about whether a command was accepted.
    Disagreement {
        /// The command.
        command_id: Uuid,
    },
    /// A push was refused for a head that a pull from the base does not show.
    HeadWithoutEntries {
        /// The head the service named.
        head_seq: u64,
    },
    /// The service's answer could not be used.
    BadAnswer,
}

/// Why a cycle ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The permit refused: no further service call was made.
    Off,
    /// Sync was never set up on this vault.
    NotSetUp,
    /// The service could not be reached or asked the client to wait.
    Waiting {
        /// The seconds the service asked for, if it named any.
        retry_after: Option<u64>,
    },
    /// The log or the service needs another version of the app.
    UpdateRequired,
    /// The log holds a void.
    VoidInLog,
    /// There is no usable base, or the log no longer connects to it.
    TooFarBehind,
    /// The service refused, by its registry name.
    Denied(&'static str),
    /// The service is taking no writes.
    WritesSuspended,
    /// The outbox or the log holds something this build cannot yet send or take in: an artifact,
    /// or more unsealed commands than one push carries.
    CannotSendYet,
    /// The log is in a key epoch this device's verified chain does not hold.
    ChainBehind,
    /// The log, the service and this vault disagree.
    Halted(Evidence),
    /// Something on this device failed.
    LocalFault,
}

impl Stop {
    /// Whether to try again on a timer. Every other stop waits for something to change.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Waiting { .. })
    }
}

impl From<ServiceStop> for Stop {
    fn from(stop: ServiceStop) -> Self {
        match stop {
            ServiceStop::Waiting { retry_after } => Self::Waiting { retry_after },
            ServiceStop::UpdateRequired => Self::UpdateRequired,
            ServiceStop::VoidInLog => Self::VoidInLog,
            ServiceStop::TooFarBehind => Self::TooFarBehind,
            ServiceStop::WritesSuspended => Self::WritesSuspended,
            ServiceStop::ChainBehind => Self::ChainBehind,
            ServiceStop::Denied(code) => Self::Denied(code),
            ServiceStop::ProtocolFork => Self::Halted(Evidence::ProtocolFork),
            ServiceStop::BadAnswer => Self::Halted(Evidence::BadAnswer),
            ServiceStop::NotSent => Self::LocalFault,
        }
    }
}

/// The service behind the permit: it is asked before every call that reaches the service.
struct Gated<'a, S> {
    service: &'a mut S,
    permit: &'a dyn Fn() -> bool,
    refused: bool,
    push_fork: bool,
}

impl<S> Gated<'_, S> {
    fn ask(&mut self) -> Result<(), LogError> {
        if (self.permit)() {
            Ok(())
        } else {
            self.refused = true;
            Err(LogError::ResponseLost)
        }
    }
}

impl<S: CycleService> LogService for Gated<'_, S> {
    fn push_batch_max(&self) -> usize {
        self.service.push_batch_max()
    }

    fn push(
        &mut self,
        base_seq: u64,
        approved: &[UploadApproved],
    ) -> Result<Vec<Accepted>, LogError> {
        self.ask()?;
        match self.service.push(base_seq, approved) {
            Err(LogError::ProtocolFork) => {
                // The rebase probe collects a ProtocolFork and goes on. End probing now, while
                // this fork is still the last answer, without treating it as a stale push.
                self.push_fork = true;
                Err(LogError::ResponseLost)
            }
            answer => answer,
        }
    }

    fn pull(&mut self, after_seq: u64) -> Result<Vec<PulledEntry>, LogError> {
        self.ask()?;
        self.service.pull(after_seq)
    }
}

impl<S: CycleService> Gated<'_, S> {
    fn push_stop(&mut self, error: PushError) -> Stop {
        match error {
            PushError::Log(error) => {
                if self.refused {
                    return Stop::Off;
                }
                let reason = self.service.take_stop();
                if self.push_fork {
                    return Stop::Halted(Evidence::ProtocolFork);
                }
                match (reason, error) {
                    (Some(stop), _) => stop.into(),
                    (None, LogError::ResponseLost) => Stop::Waiting { retry_after: None },
                    (None, LogError::ProtocolFork) => Stop::Halted(Evidence::ProtocolFork),
                    // Only a push can be stale, and `step` takes that one itself.
                    (None, LogError::HeadMismatch { .. }) => Stop::Halted(Evidence::BadAnswer),
                }
            }
            PushError::NoUsableBase => Stop::TooFarBehind,
            PushError::Unsupported => Stop::CannotSendYet,
            PushError::ArtifactUnavailable => Stop::Waiting { retry_after: None },
            PushError::VersionMismatch => Stop::UpdateRequired,
            PushError::LostWrite { command_id, seq } => {
                Stop::Halted(Evidence::LostWrite { command_id, seq })
            }
            PushError::Fork { command_id, seq } => Stop::Halted(Evidence::Fork { command_id, seq }),
            PushError::Vault
            | PushError::Artifact
            | PushError::Unsealable
            | PushError::Counter(_)
            | PushError::Seal(_)
            | PushError::Saved(_)
            | PushError::BaseNotAdvanced { .. } => Stop::LocalFault,
        }
    }

    fn prepare_stop(&mut self, error: PrepareError) -> Stop {
        match error {
            PrepareError::Push(error) => self.push_stop(error),
            PrepareError::Artifacts { seq, error } => match error {
                ReceiveError::NotDeterminable(_) => Stop::Waiting { retry_after: None },
                ReceiveError::Mismatch(_) => Stop::Halted(Evidence::RefusedEnvelope { seq }),
                ReceiveError::Materialization(_) => Stop::LocalFault,
            },
            PrepareError::Rebase(error) => rebase_stop(&error),
            PrepareError::Refused { seq, verdict } => match verdict {
                Verdict::NotDeterminable(Wait::UpdateRequired) => Stop::UpdateRequired,
                Verdict::NotDeterminable(Wait::ChainBehind | Wait::NoVerifiedKey) => {
                    Stop::ChainBehind
                }
                _ => Stop::Halted(Evidence::RefusedEnvelope { seq }),
            },
            PrepareError::OwnCommandDiffers { command_id, seq } => {
                Stop::Halted(Evidence::OwnCommandDiffers { command_id, seq })
            }
            PrepareError::WaitingCommandInTail { command_id, seq } => {
                Stop::Halted(Evidence::WaitingCommandInLog { command_id, seq })
            }
            // `step` takes `UnsentCommands` itself: the outbox changed under it.
            PrepareError::UnsentCommands | PrepareError::OtherVault => Stop::LocalFault,
        }
    }
}

fn rebase_stop(error: &RebaseError) -> Stop {
    let evidence = match error {
        RebaseError::NoUsableBase(_) => return Stop::TooFarBehind,
        RebaseError::Fork(fork) => Evidence::RefusedEnvelope { seq: fork.seq },
        RebaseError::PulledEnvelopeRefused { seq, .. } | RebaseError::Undecodable { seq, .. } => {
            Evidence::RefusedEnvelope { seq: *seq }
        }
        RebaseError::OutOfOrder { .. } => Evidence::BadAnswer,
        RebaseError::ProtocolFork(_) => Evidence::ProtocolFork,
        RebaseError::AcceptedButAbsent { command_id, seq } => Evidence::LostWrite {
            command_id: *command_id,
            seq: *seq,
        },
        RebaseError::EvidenceDisagrees { command_id, .. }
        | RebaseError::MemoPresent { command_id } => Evidence::Disagreement {
            command_id: *command_id,
        },
        _ => return Stop::LocalFault,
    };
    Stop::Halted(evidence)
}

/// The position of the base a cycle starts from.
fn base_position(worker: &DbWorker) -> Result<u64, Stop> {
    match worker.base_image_status().map_err(|_| Stop::LocalFault)? {
        BaseImageStatus::SyncOff => Err(Stop::NotSetUp),
        BaseImageStatus::Ready { base_seq } => {
            u64::try_from(base_seq).map_err(|_| Stop::LocalFault)
        }
        BaseImageStatus::NoBase => Err(Stop::TooFarBehind),
        BaseImageStatus::Rebasing { .. } => Err(Stop::LocalFault),
    }
}

fn has_unsent(worker: &DbWorker) -> Result<bool, Stop> {
    worker
        .read_connection()
        .map_err(|_| Stop::LocalFault)?
        .query_row("SELECT EXISTS(SELECT 1 FROM sync_outbox)", [], |r| r.get(0))
        .map_err(|_| Stop::LocalFault)
}

/// Take one step of the cycle for `worker`'s vault.
///
/// `permit` is asked at the start and again before every push and pull. With commands unsent the
/// oldest run is pushed ([`Step::Confirmed`]); a stale push prepares a rebase instead. With none
/// unsent the log is pulled from the base: a rebuild of what it holds, or [`Step::Idle`].
/// A [`Step::Swap`] is left at `scratch`, which must not exist yet.
///
/// # Errors
/// The [`Stop`] that ended the cycle.
pub fn step<S: CycleService, W: RollbackWitness>(
    worker: &DbWorker,
    service: &mut S,
    device: &PushDevice<'_>,
    witness: &W,
    scratch: &Path,
    permit: &dyn Fn() -> bool,
) -> Result<Step, Stop> {
    step_with(worker, service, None, device, witness, scratch, permit)
}

/// [`step`] with an artifact service, so that commands naming an import or an attachment are sent
/// and taken in. Without one they are [`Stop::CannotSendYet`]. `permit` is asked before every call
/// to it too.
///
/// What a pulled envelope names is materialized into the live vault (never a class-1 row) before
/// the rebuild applies it.
///
/// # Errors
/// The [`Stop`] that ended the cycle.
pub fn step_with<S: CycleService, W: RollbackWitness>(
    worker: &DbWorker,
    service: &mut S,
    artifacts: Option<&dyn ArtifactTransport>,
    device: &PushDevice<'_>,
    witness: &W,
    scratch: &Path,
    permit: &dyn Fn() -> bool,
) -> Result<Step, Stop> {
    let refused = Cell::new(false);
    let asked = || {
        let allowed = permit();
        if !allowed {
            refused.set(true);
        }
        allowed
    };
    let access = artifacts.map(|transport| ArtifactAccess {
        transport,
        permit: &asked,
    });
    let ended = cycle(
        worker,
        service,
        access.as_ref(),
        (device, witness),
        Admission::CURRENT,
        scratch,
        permit,
    );
    // A request to the artifact service that was not sent reads as unanswered.
    if refused.get() {
        Err(Stop::Off)
    } else {
        ended
    }
}

#[cfg(test)]
fn historical_step<S: CycleService, W: RollbackWitness>(
    worker: &DbWorker,
    service: &mut S,
    artifacts: Option<&dyn ArtifactTransport>,
    device: &PushDevice<'_>,
    witness: &W,
    scratch: &Path,
    permit: &dyn Fn() -> bool,
) -> Result<Step, Stop> {
    // Only the in-memory fixture below can call this entry. Never transport
    // a recorded private input, even in the historical tests.
    let recorded: bool = worker.read_connection().unwrap().query_row(
        "SELECT EXISTS(SELECT 1 FROM private_imports) OR EXISTS(SELECT 1 FROM private_import_members)",
        [], |row| row.get(0),
    ).unwrap();
    assert!(!recorded);
    let access = artifacts.map(|transport| ArtifactAccess { transport, permit });
    cycle(
        worker,
        service,
        access.as_ref(),
        (device, witness),
        Admission::HISTORICAL,
        scratch,
        permit,
    )
}

fn cycle<S: CycleService, W: RollbackWitness>(
    worker: &DbWorker,
    service: &mut S,
    artifacts: Option<&ArtifactAccess<'_>>,
    (device, witness): (&PushDevice<'_>, &W),
    admission: Admission,
    scratch: &Path,
    permit: &dyn Fn() -> bool,
) -> Result<Step, Stop> {
    if !permit() {
        return Err(Stop::Off);
    }
    let mut log = Gated {
        service,
        permit,
        refused: false,
        push_fork: false,
    };
    // Twice at most: a command recorded between the look at the outbox and the follow's own
    // capture sends the step back to push it.
    loop {
        let head = base_position(worker)?;
        if has_unsent(worker)? {
            return match push_run(worker, &mut log, artifacts, device, witness, admission) {
                Ok(confirmed) => Ok(Step::Confirmed(confirmed)),
                Err(PushError::Log(LogError::HeadMismatch { head_seq })) => {
                    match prepare_rebase_with(
                        worker, &mut log, artifacts, device, scratch, admission,
                    ) {
                        Ok(Some(prepared)) => Ok(Step::Swap(Box::new(prepared))),
                        Ok(None) => Err(Stop::Halted(Evidence::HeadWithoutEntries { head_seq })),
                        Err(error) => Err(log.prepare_stop(error)),
                    }
                }
                Err(error) => Err(log.push_stop(error)),
            };
        }
        match prepare_follow_with(worker, &mut log, artifacts, device, scratch) {
            Ok(Some(prepared)) => return Ok(Step::Swap(Box::new(prepared))),
            Ok(None) => return Ok(Step::Idle { head }),
            Err(PrepareError::UnsentCommands) => {}
            Err(error) => return Err(log.prepare_stop(error)),
        }
    }
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../tests/support/historical_cycle.rs"]
mod historical_cycle;
