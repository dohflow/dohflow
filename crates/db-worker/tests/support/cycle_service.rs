//! The in-memory log as [`CycleService`] shows it to a cycle, for tests only. A refusal or a lost
//! answer is one the push path cannot tell from silence, with its reason kept for `take_stop`.
//! It reads no wire format: turning an answer into a [`ServiceStop`] is the adapter's job.

use std::collections::VecDeque;

use db_worker::sync_loop::{CycleService, ServiceStop};
use db_worker::sync_push::{Accepted, LogError, LogService as ClientLog, PulledEntry};
use sync_core::producer::UploadApproved;

use crate::log_service::{LogService, Refused};

/// A call that reached the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    Push,
    Pull(u64),
    Ack(u64),
}

/// What the service does wrong. The default does nothing wrong.
#[derive(Default)]
pub struct Faults {
    /// Refuse every push without handling it.
    pub push: Option<ServiceStop>,
    /// Refuse successive single-entry pushes in the order given (for rebase probes).
    pub single_push_stops: VecDeque<ServiceStop>,
    /// Refuse every pull.
    pub pull: Option<ServiceStop>,
    /// Handle each push and lose its answer.
    pub lose_answer: bool,
    /// Answers carry a `voids` member, with these positions or none: every push and pull is
    /// refused for it.
    pub voids: Option<Vec<u64>>,
    /// Call every push stale at this head, without handling it.
    pub stale_at: Option<u64>,
    /// Leave this position out of every pull.
    pub omit: Option<u64>,
    /// Flip the last byte of the envelope pulled from this position.
    pub flip: Option<u64>,
}

pub struct Cycle {
    pub log: LogService,
    pub faults: Faults,
    pub calls: Vec<Call>,
    /// The envelopes of every push that reached the service.
    pub pushed: Vec<Vec<Vec<u8>>>,
    stop: Option<ServiceStop>,
}

impl Cycle {
    pub fn new(log: LogService) -> Self {
        Self {
            log,
            faults: Faults::default(),
            calls: Vec::new(),
            pushed: Vec::new(),
            stop: None,
        }
    }

    fn refuse(&mut self, stop: ServiceStop) -> LogError {
        self.stop = Some(stop);
        if stop == ServiceStop::ProtocolFork {
            LogError::ProtocolFork
        } else {
            LogError::ResponseLost
        }
    }

    fn voided(&self) -> Option<ServiceStop> {
        self.faults.voids.as_ref().map(|_| ServiceStop::VoidInLog)
    }
}

impl ClientLog for Cycle {
    fn push_batch_max(&self) -> usize {
        64
    }

    fn push(
        &mut self,
        base_seq: u64,
        approved: &[UploadApproved],
    ) -> Result<Vec<Accepted>, LogError> {
        self.stop = None;
        self.calls.push(Call::Push);
        self.pushed
            .push(approved.iter().map(|one| one.bytes().to_vec()).collect());
        let scripted = if approved.len() == 1 {
            self.faults.single_push_stops.pop_front()
        } else {
            None
        };
        if let Some(stop) = self.voided().or(self.faults.push).or(scripted) {
            return Err(self.refuse(stop));
        }
        if let Some(head_seq) = self.faults.stale_at {
            return Err(LogError::HeadMismatch { head_seq });
        }
        let answer = self.log.push_batch(base_seq, approved);
        if self.faults.lose_answer {
            return Err(self.refuse(ServiceStop::Waiting { retry_after: None }));
        }
        match answer {
            Ok(seqs) => Ok(seqs
                .into_iter()
                .map(|seq| Accepted {
                    seq,
                    result_ref: None,
                })
                .collect()),
            Err(Refused::HeadMismatch { head_seq }) => Err(LogError::HeadMismatch { head_seq }),
            Err(Refused::ProtocolFork) => Err(self.refuse(ServiceStop::ProtocolFork)),
        }
    }

    fn pull(&mut self, after_seq: u64) -> Result<Vec<PulledEntry>, LogError> {
        self.stop = None;
        self.calls.push(Call::Pull(after_seq));
        if let Some(stop) = self.voided().or(self.faults.pull) {
            return Err(self.refuse(stop));
        }
        Ok(self
            .log
            .pull(after_seq)
            .into_iter()
            .filter(|(seq, _)| Some(*seq) != self.faults.omit)
            .map(|(seq, mut envelope)| {
                if Some(seq) == self.faults.flip {
                    *envelope.last_mut().unwrap() ^= 1;
                }
                PulledEntry { seq, envelope }
            })
            .collect())
    }
}

impl CycleService for Cycle {
    fn ack(&mut self, seq: u64) -> Result<(), LogError> {
        self.stop = None;
        self.calls.push(Call::Ack(seq));
        Ok(())
    }

    fn take_stop(&mut self) -> Option<ServiceStop> {
        self.stop.take()
    }
}
