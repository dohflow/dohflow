//! An in-memory stand-in for one vault's Sync log (protocol 4.6 and 4.7), for tests only.
//!
//! The push decisions are production code, applied in the order C.10 gives them: `parse_push`,
//! then `decide_push`, then `check_new_push`. What this file supplies itself is storage and the
//! compare-and-append on `base_seq`. It models one vault, one epoch in force and unpaged pulls,
//! and no artifacts, nonce-reuse backstop or credentials.

use sync_core::accepted::{decide_push, AcceptedIndex, AcceptedRecord, PushDecision};
use sync_core::header::IdempotencyKeyTag;
use sync_core::membership::VerifiedState;
use sync_core::producer::UploadApproved;
use sync_core::service::{check_new_push, parse_push, PushView};

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    HeadMismatch { head_seq: u64 },
    ProtocolFork,
}

#[derive(Default)]
struct Index(Vec<AcceptedRecord>);

impl AcceptedIndex for Index {
    fn by_command_id(&self, command_id: &[u8; 16]) -> Option<&AcceptedRecord> {
        self.0.iter().find(|r| r.command_id == *command_id)
    }

    fn by_tag(&self, tag: &IdempotencyKeyTag) -> Option<&AcceptedRecord> {
        self.0.iter().find(|r| r.idempotency_key_tag == *tag)
    }
}

/// The log of one vault. The envelope at `seq` is `envelopes[seq - 1]`.
pub struct LogService {
    vault_id: [u8; 16],
    chain: VerifiedState,
    envelopes: Vec<Vec<u8>>,
    index: Index,
}

impl LogService {
    pub fn new(vault_id: [u8; 16], chain: VerifiedState) -> Self {
        Self {
            vault_id,
            chain,
            envelopes: Vec::new(),
            index: Index::default(),
        }
    }

    pub fn head_seq(&self) -> u64 {
        self.envelopes.len() as u64
    }

    /// Push one envelope. An exact retry answers its original `seq`, whatever `base_seq` says.
    pub fn push(&mut self, base_seq: u64, approved: &UploadApproved) -> Result<u64, Refused> {
        self.push_batch(base_seq, std::slice::from_ref(approved))
            .map(|seqs| seqs[0])
    }

    /// Push several envelopes as one unit and answer one `seq` each, in order: all the unknown
    /// ones are appended or none is (protocol section 5).
    pub fn push_batch(
        &mut self,
        base_seq: u64,
        approved: &[UploadApproved],
    ) -> Result<Vec<u64>, Refused> {
        let mut known = Vec::new();
        let mut unknown = Vec::new();
        for one in approved {
            let parsed = parse_push(one.bytes(), &self.vault_id).expect("a well formed push");
            match decide_push(&self.index, &parsed.identity).expect("a consistent index") {
                PushDecision::Replay(record) => {
                    known.push(Some(record.seq));
                    continue;
                }
                PushDecision::ProtocolFork => return Err(Refused::ProtocolFork),
                PushDecision::Unknown => known.push(None),
            }
            check_new_push(
                &parsed.header,
                &PushView {
                    routed_vault: self.vault_id,
                    chain: &self.chain,
                    epoch_in_force: self.chain.key_epoch(),
                },
            )
            .expect("a member sealing under the epoch in force");
            assert_eq!(parsed.header.base_seq, base_seq, "header and request agree");
            unknown.push((parsed, one.bytes()));
        }
        let head_seq = self.head_seq();
        if !unknown.is_empty() && base_seq != head_seq {
            return Err(Refused::HeadMismatch { head_seq });
        }
        let mut unknown = unknown.into_iter();
        Ok(known
            .into_iter()
            .map(|seq| {
                seq.unwrap_or_else(|| {
                    let (parsed, bytes) = unknown.next().expect("one per unknown envelope");
                    let seq = self.head_seq() + 1;
                    self.index
                        .0
                        .push(parsed.identity.accepted(parsed.header.key_epoch, seq, None));
                    self.envelopes.push(bytes.to_vec());
                    seq
                })
            })
            .collect())
    }

    /// Every entry after `after_seq`, in order.
    pub fn pull(&self, after_seq: u64) -> Vec<(u64, Vec<u8>)> {
        (1..)
            .zip(&self.envelopes)
            .filter(|(seq, _)| *seq > after_seq)
            .map(|(seq, bytes)| (seq, bytes.clone()))
            .collect()
    }
}
