//! The Sync service as the cycle step sees it (personal-cfo-elciw): [`sync_client::SyncClient`]
//! behind `db_worker`'s [`LogService`] and [`CycleService`]. No caller yet.
//!
//! Every answer that is not success, `HeadMismatch` or `ProtocolFork` is
//! [`LogError::ResponseLost`], on which the engine keeps every outbox entry, so a refusal is never
//! read as "not accepted, seal again". The typed reason is kept for [`CycleService::take_stop`],
//! which describes the last call only. A `HeadMismatch` that requires a snapshot, or whose page
//! holds an epoch this device cannot verify, is such an answer too.
//!
//! It names no host and stores nothing: the caller supplies the transport and the credential, and
//! builds one [`RemoteLog`] per cycle.

use db_worker::sync_loop::{CycleService, ServiceStop};
use db_worker::sync_push::{Accepted, LogError, LogService, PulledEntry};
use sync_client::{
    ClientError, Credential, ErrorCode, LogEntry, OutboundEnvelope, SyncClient, Transport,
};
use sync_core::membership::{EpochAtPosition, VerifiedState};
use sync_core::producer::UploadApproved;

/// The most envelopes one catch-up holds. More is [`ServiceStop::TooFarBehind`]: a stall, with
/// nothing lost.
pub const MAX_CATCH_UP_ENVELOPES: usize = 4096;

/// One cycle's connection to one vault's log.
pub struct RemoteLog<T: Transport> {
    client: SyncClient<T>,
    credential: Credential,
    /// The chain this device verified for itself. It names the vault.
    chain: VerifiedState,
    push_batch_max: usize,
    stop: Option<ServiceStop>,
}

impl<T: Transport> std::fmt::Debug for RemoteLog<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteLog").finish_non_exhaustive()
    }
}

impl<T: Transport> RemoteLog<T> {
    /// Read the service's limits (`getInfo`) for this cycle.
    ///
    /// # Errors
    /// The [`ServiceStop`] that `getInfo` came to.
    pub fn connect(
        transport: T,
        credential: Credential,
        chain: &VerifiedState,
    ) -> Result<Self, ServiceStop> {
        let client = SyncClient::new(transport);
        let info = client.get_info().map_err(|error| stop_of(&error))?;
        Ok(Self {
            client,
            credential,
            chain: chain.clone(),
            push_batch_max: usize::try_from(info.limits.push_batch_max_envelopes)
                .unwrap_or(usize::MAX),
            stop: None,
        })
    }

    fn lost(&mut self, stop: ServiceStop) -> LogError {
        self.stop = Some(stop);
        LogError::ResponseLost
    }

    fn knows_epoch(&self, record_id: &[u8; 32]) -> bool {
        EpochAtPosition::after_epoch_record(&self.chain, record_id).is_some()
    }
}

impl<T: Transport> LogService for RemoteLog<T> {
    fn push_batch_max(&self) -> usize {
        self.push_batch_max
    }

    fn push(
        &mut self,
        base_seq: u64,
        approved: &[UploadApproved],
    ) -> Result<Vec<Accepted>, LogError> {
        self.stop = None;
        // The sidecar is the verified plaintext's own; the client refuses one that is not the
        // header's. The cycle here has no artifact service, so it seals none itself yet.
        let envelopes: Vec<OutboundEnvelope<'_>> = approved
            .iter()
            .map(|one| OutboundEnvelope {
                container: one.bytes(),
                artifact_manifest: one.artifact_manifest(),
            })
            .collect();
        match self.client.push(
            &self.credential,
            self.chain.vault_id(),
            base_seq,
            &envelopes,
        ) {
            Ok(accepted) => Ok(accepted
                .results
                .into_iter()
                .map(|one| Accepted {
                    seq: one.seq,
                    result_ref: one.result_ref,
                })
                .collect()),
            // The rebase probes after its pull and reads a mismatch as "unknown", so no later
            // pull is certain to see what this page says. A stop in it is raised here.
            Err(ClientError::HeadMismatch(mismatch)) => Err(if mismatch.snapshot_required {
                self.lost(ServiceStop::TooFarBehind)
            } else if mismatch.entries.iter().any(|entry| {
                matches!(entry, LogEntry::Epoch { record_id, .. } if !self.knows_epoch(record_id))
            }) {
                self.lost(ServiceStop::ChainBehind)
            } else {
                // Not a stop: the engine rebases, and pulls the envelopes again.
                LogError::HeadMismatch {
                    head_seq: mismatch.head_seq,
                }
            }),
            Err(error) => {
                let stop = stop_of(&error);
                let lost = self.lost(stop);
                Err(if stop == ServiceStop::ProtocolFork {
                    LogError::ProtocolFork
                } else {
                    lost
                })
            }
        }
    }

    /// Every page after `after_seq` as one list, or nothing.
    fn pull(&mut self, after_seq: u64) -> Result<Vec<PulledEntry>, LogError> {
        self.stop = None;
        let mut pulled = Vec::new();
        // The highest envelope position read: never the head and never an epoch's position. The
        // client refuses a page that does not continue it, or that claims more without moving it.
        let mut cursor = after_seq;
        loop {
            let page = self
                .client
                .pull(&self.credential, self.chain.vault_id(), cursor)
                .map_err(|error| self.lost(stop_of(&error)))?;
            for entry in page.entries {
                match entry {
                    LogEntry::Envelope { seq, container, .. } => {
                        cursor = seq;
                        pulled.push(PulledEntry {
                            seq,
                            envelope: container,
                        });
                    }
                    LogEntry::Epoch { record_id, .. } => {
                        if !self.knows_epoch(&record_id) {
                            return Err(self.lost(ServiceStop::ChainBehind));
                        }
                    }
                }
            }
            if pulled.len() > MAX_CATCH_UP_ENVELOPES {
                return Err(self.lost(ServiceStop::TooFarBehind));
            }
            if !page.has_more {
                return Ok(pulled);
            }
        }
    }
}

impl<T: Transport> CycleService for RemoteLog<T> {
    fn ack(&mut self, seq: u64) -> Result<(), LogError> {
        self.stop = None;
        // The answer is the server's own record; no local cursor follows it.
        self.client
            .ack(&self.credential, self.chain.vault_id(), seq)
            .map(drop)
            .map_err(|error| self.lost(stop_of(&error)))
    }

    fn take_stop(&mut self) -> Option<ServiceStop> {
        self.stop.take()
    }
}

fn stop_of(error: &ClientError) -> ServiceStop {
    if error.retry_unchanged() {
        return ServiceStop::Waiting {
            retry_after: error.retry_after(),
        };
    }
    match error {
        ClientError::UnsupportedVoids => ServiceStop::VoidInLog,
        ClientError::TailTruncated(_) => ServiceStop::TooFarBehind,
        ClientError::InvalidRequest(_) => ServiceStop::NotSent,
        ClientError::Service(refused) => match refused.code {
            ErrorCode::UnsupportedProtocol | ErrorCode::UnsupportedSuite => {
                ServiceStop::UpdateRequired
            }
            ErrorCode::WritesSuspended => ServiceStop::WritesSuspended,
            ErrorCode::ProtocolFork => ServiceStop::ProtocolFork,
            code => ServiceStop::Denied(code.name()),
        },
        _ => ServiceStop::BadAnswer,
    }
}
