//! One whole Sync cycle for an unlocked vault (personal-cfo-elciw): take
//! [`db_worker::sync_loop::step`]s, install what a step rebuilt, and acknowledge the position the
//! base image reached. No caller yet.
//!
//! The caller supplies the transport, the credential, the [`PushDevice`], the witness and the
//! permit. There is no clock or thread here, the only network calls are the transport's, and no
//! stop is stored: each is worked out again by the next cycle.
//!
//! The permit is asked at the start, before every request (`getInfo` and each page of a pull
//! included), before the swap freezes the vault and before the acknowledgement. One refusal ends
//! the cycle as [`Stop::Off`]. It is never asked between the freeze and the installed files, so a
//! swap that has begun finishes, and a refusal given during it is honoured at the next step.

use std::cell::Cell;

use db_worker::base_image::BaseImageStatus;
use db_worker::sync_loop::{step, CycleService, Evidence, Step, Stop};
use db_worker::sync_push::{Confirmed, LogError, PushDevice};
use db_worker::sync_switch::{Switch, SwitchChange, SwitchError};
use platform_traits::RollbackWitness;
use sync_client::{Credential, Request, Response, Transport, TransportError};

use crate::rebase_swap::CrashPoint;
use crate::sync_remote::RemoteLog;
use crate::{Kernel, KernelError, VaultController};

/// The most rebuilds one cycle tries to install. A log that moves faster waits for the next cycle.
pub const MAX_SWAPS_PER_CYCLE: u32 = 3;

/// A cycle that no stop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Synced {
    /// The position of the base image at the end. It was acknowledged if it is past zero.
    pub base_seq: u64,
    /// The commands this cycle's push confirmed.
    pub confirmed: Vec<Confirmed>,
    /// The rebuilt vaults this cycle installed.
    pub swaps: u32,
    /// A further rebuild was ready after [`MAX_SWAPS_PER_CYCLE`] tries and was thrown away: the
    /// log or the vault is still moving.
    pub swap_limit_reached: bool,
}

/// What a test may do to a cycle.
pub(crate) struct Hooks<'a> {
    /// Runs once a rebuild is ready, before the permit is asked for its swap.
    pub before_swap: &'a dyn Fn(&Kernel),
    /// Stops the swap as a process death would.
    pub crash: Option<CrashPoint>,
}

/// The transport behind the permit. A request it refuses is never sent.
struct Permitted<'a, T> {
    transport: T,
    permit: &'a dyn Fn() -> bool,
}

impl<T: Transport> Transport for Permitted<'_, T> {
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
        if (self.permit)() {
            self.transport.send(request)
        } else {
            Err(TransportError::NoAnswer)
        }
    }
}

impl VaultController {
    /// Run one Sync cycle on the unlocked vault. It ends after a confirmed push, when there is
    /// nothing to send or take in, or at the swap limit. It sends one run of the outbox at most,
    /// so commands may remain for the next cycle.
    ///
    /// The copy of the vault that a swap keeps is removed after the next accepted push.
    ///
    /// # Errors
    /// The [`Stop`] that ended the cycle. A vault that is not unlocked is [`Stop::LocalFault`].
    pub fn sync_cycle<T: Transport, W: RollbackWitness>(
        &mut self,
        transport: T,
        credential: Credential,
        device: &PushDevice<'_>,
        witness: &W,
        permit: &dyn Fn() -> bool,
    ) -> Result<Synced, Stop> {
        let hooks = Hooks {
            before_swap: &|_| {},
            crash: None,
        };
        self.sync_cycle_with(transport, credential, device, witness, permit, hooks)
    }

    /// Where this device's Sync switch stands ([`db_worker::sync_switch`]).
    ///
    /// # Errors
    /// As [`db_worker::DbWorker::sync_switch`]; a vault that is not unlocked is
    /// [`SwitchError::Unavailable`].
    pub fn sync_switch(&self) -> Result<Switch, SwitchError> {
        let kernel = self.kernel().ok_or(SwitchError::Unavailable)?;
        kernel.worker.sync_switch()
    }

    /// Turn Sync off on this device. A cycle already past its start is not stopped by this.
    ///
    /// # Errors
    /// As [`Self::sync_switch`].
    pub fn turn_sync_off(&self) -> Result<SwitchChange, SwitchError> {
        let kernel = self.kernel().ok_or(SwitchError::Unavailable)?;
        kernel.worker.turn_sync_off()
    }

    /// Turn Sync on again on this device.
    ///
    /// # Errors
    /// As [`Self::sync_switch`].
    pub fn turn_sync_on(&self) -> Result<SwitchChange, SwitchError> {
        let kernel = self.kernel().ok_or(SwitchError::Unavailable)?;
        kernel.worker.turn_sync_on()
    }

    /// [`Self::sync_cycle`] with test hooks.
    pub(crate) fn sync_cycle_with<T: Transport, W: RollbackWitness>(
        &mut self,
        transport: T,
        credential: Credential,
        device: &PushDevice<'_>,
        witness: &W,
        permit: &dyn Fn() -> bool,
        hooks: Hooks<'_>,
    ) -> Result<Synced, Stop> {
        // The first refusal holds for the rest of the cycle.
        let refused = Cell::new(false);
        let permit = || {
            let allowed = !refused.get() && permit();
            refused.set(!allowed);
            allowed
        };
        let kernel = self.kernel().ok_or(Stop::LocalFault)?;
        if !permit() {
            return Err(Stop::Off);
        }
        // The stored switch, read before any request. A vault never set up falls through.
        match kernel.worker.sync_switch() {
            Ok(Switch::Off) => return Err(Stop::Off),
            Err(SwitchError::Unavailable | SwitchError::Db(_)) => return Err(Stop::LocalFault),
            Ok(Switch::On) | Err(SwitchError::NotSetUp) => {}
        }
        // A vault never set up makes no request, `getInfo` included.
        if matches!(
            kernel.worker.base_image_status(),
            Ok(BaseImageStatus::SyncOff)
        ) {
            return Err(Stop::NotSetUp);
        }
        let transport = Permitted {
            transport,
            permit: &permit,
        };
        let ended = RemoteLog::connect(transport, credential, device.chain)
            .map_err(Stop::from)
            .and_then(|mut service| self.run_cycle(&mut service, device, witness, &permit, hooks));
        // A request that was not sent reads as unanswered below the gate.
        if refused.get() {
            Err(Stop::Off)
        } else {
            ended
        }
    }

    fn run_cycle<S: CycleService, W: RollbackWitness>(
        &mut self,
        service: &mut S,
        device: &PushDevice<'_>,
        witness: &W,
        permit: &dyn Fn() -> bool,
        hooks: Hooks<'_>,
    ) -> Result<Synced, Stop> {
        let scratch = db_worker::base_image::rebase_scratch_path(self.path());
        let mut swaps = 0;
        let mut tries = 0;
        loop {
            let kernel = self.kernel().ok_or(Stop::LocalFault)?;
            if !permit() {
                return Err(Stop::Off);
            }
            // A rebuild that was never installed leaves a whole copy of the vault behind, and
            // the next one refuses to write over it.
            abandon(kernel)?;
            let prepared = match step(&kernel.worker, service, device, witness, &scratch, permit) {
                Ok(Step::Idle { .. }) => {
                    return Ok(Synced {
                        base_seq: acknowledge(kernel, service, permit)?,
                        confirmed: Vec::new(),
                        swaps,
                        swap_limit_reached: false,
                    })
                }
                Ok(Step::Confirmed(confirmed)) => {
                    // An accepted push: the vault a swap replaced is no longer needed.
                    kernel
                        .discard_pre_rebase_copy()
                        .map_err(|_| Stop::LocalFault)?;
                    return Ok(Synced {
                        base_seq: acknowledge(kernel, service, permit)?,
                        confirmed,
                        swaps,
                        swap_limit_reached: false,
                    });
                }
                Ok(Step::Swap(prepared)) => prepared,
                Err(stop) => {
                    // Best effort: the stop is the answer, and the next cycle removes the rest.
                    let _ = abandon(kernel);
                    return Err(stop);
                }
            };
            if tries == MAX_SWAPS_PER_CYCLE {
                abandon(kernel)?;
                return Ok(Synced {
                    base_seq: acknowledge(kernel, service, permit)?,
                    confirmed: Vec::new(),
                    swaps,
                    swap_limit_reached: true,
                });
            }
            tries += 1;
            (hooks.before_swap)(kernel);
            if !permit() {
                abandon(kernel)?;
                return Err(Stop::Off);
            }
            match self.swap_rebased_with(&prepared.inputs, &prepared.captured, hooks.crash) {
                Ok(()) => swaps += 1,
                // Something was recorded while the rebuild was made. Nothing changed and the
                // rebuild's files are gone, so build it again.
                Err(KernelError::RebaseLiveMovedOn) => {}
                Err(_) => return Err(Stop::LocalFault),
            }
        }
    }
}

fn abandon(kernel: &Kernel) -> Result<(), Stop> {
    kernel
        .worker
        .abandon_rebase_files()
        .map(drop)
        .map_err(|_| Stop::LocalFault)
}

/// Tell the service the position of the base image, which holds only what this device has applied
/// and the log has confirmed. Nothing is sent for position zero.
fn acknowledge<S: CycleService>(
    kernel: &Kernel,
    service: &mut S,
    permit: &dyn Fn() -> bool,
) -> Result<u64, Stop> {
    let base_seq = match kernel.worker.base_image_status() {
        Ok(BaseImageStatus::Ready { base_seq }) => {
            u64::try_from(base_seq).map_err(|_| Stop::LocalFault)?
        }
        _ => return Err(Stop::LocalFault),
    };
    if base_seq == 0 {
        return Ok(base_seq);
    }
    if !permit() {
        return Err(Stop::Off);
    }
    if let Err(error) = service.ack(base_seq) {
        return Err(match (service.take_stop(), error) {
            (Some(stop), _) => stop.into(),
            (None, LogError::ResponseLost) => Stop::Waiting { retry_after: None },
            (None, LogError::ProtocolFork) => Stop::Halted(Evidence::ProtocolFork),
            (None, LogError::HeadMismatch { .. }) => Stop::Halted(Evidence::BadAnswer),
        });
    }
    Ok(base_seq)
}
