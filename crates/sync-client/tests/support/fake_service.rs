//! A wire-level stand-in for one vault's Sync service: a [`sync_client::Transport`] that speaks the
//! protocol's JSON over an in-memory log, for tests only.
//!
//! TEST SUPPORT, NEVER A REFERENCE SERVER. It does `getInfo`, `pushEnvelopes` (compare-and-append on
//! `base_seq`, exact-retry replay), `pullEnvelopes` (pages, floor), `ack`, scripted answers and lost
//! answers. It checks no credential, membership, epoch, nonce, quota or artifact, so passing
//! against it says nothing about what the real service accepts or refuses.

#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Cursor;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::{json, Value};
use sync_client::{Method, Request, Response, Transport, TransportError};
use sync_core::accepted::{decide_push, AcceptedIndex, AcceptedRecord, PushDecision};
use sync_core::header::IdempotencyKeyTag;
use sync_core::service::parse_push;

/// What happens to one request instead of, or as well as, the fake's own answer.
pub enum Script {
    /// Serve it as usual. Holds a place in the queue for a later script.
    Pass,
    /// The request never arrives.
    Lose,
    /// The request is served and its answer is lost.
    LoseAnswer,
    /// This answer, without touching the log.
    Answer {
        status: u16,
        retry_after: Option<u64>,
        body: String,
    },
}

/// One request as the fake received it.
pub struct Seen {
    pub method: Method,
    pub path: String,
    pub bearer: Option<String>,
    pub body: Option<Vec<u8>>,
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

struct Epoch {
    position: u64,
    ordinal: u64,
    record_id: [u8; 32],
}

/// The log of one vault. The envelope at `seq` is `envelopes[seq - 1]`.
pub struct FakeService {
    vault_id: [u8; 16],
    envelopes: RefCell<Vec<Vec<u8>>>,
    index: RefCell<Index>,
    epochs: RefCell<Vec<Epoch>>,
    script: RefCell<VecDeque<Script>>,
    pub seen: RefCell<Vec<Seen>>,
    /// `push_batch_max_envelopes`.
    pub batch_max: Cell<u64>,
    /// Envelopes per page.
    pub page_max: Cell<usize>,
    pub floor: Cell<u64>,
    pub acked: Cell<u64>,
    /// Put `voids` on a page and on a mismatch, and `void_claims` on push results.
    pub voids: Cell<bool>,
    /// A position every page leaves out.
    pub omit_seq: Cell<Option<u64>>,
}

impl FakeService {
    pub fn new(vault_id: [u8; 16]) -> Self {
        Self {
            vault_id,
            envelopes: RefCell::new(Vec::new()),
            index: RefCell::new(Index::default()),
            epochs: RefCell::new(Vec::new()),
            script: RefCell::new(VecDeque::new()),
            seen: RefCell::new(Vec::new()),
            batch_max: Cell::new(100),
            page_max: Cell::new(100),
            floor: Cell::new(0),
            acked: Cell::new(0),
            voids: Cell::new(false),
            omit_seq: Cell::new(None),
        }
    }

    /// Queue what happens to a later request, one script per request, in order.
    pub fn script(&self, script: Script) {
        self.script.borrow_mut().push_back(script);
    }

    /// Queue a refusal with a registry code.
    pub fn refuse(&self, status: u16, code: &str, details: Value, retry_after: Option<u64>) {
        self.script(Script::Answer {
            status,
            retry_after,
            body: error_body(code, details),
        });
    }

    /// Put `container` at the next position with no push checks. It is not indexed.
    pub fn append(&self, container: Vec<u8>) {
        self.envelopes.borrow_mut().push(container);
    }

    /// An epoch entry after the envelope at `position`.
    pub fn add_epoch(&self, position: u64, ordinal: u64, record_id: [u8; 32]) {
        self.epochs.borrow_mut().push(Epoch {
            position,
            ordinal,
            record_id,
        });
    }

    pub fn head_seq(&self) -> u64 {
        self.envelopes.borrow().len() as u64
    }

    /// How many requests named `path_part`.
    pub fn count(&self, method: Method, path_part: &str) -> usize {
        self.seen
            .borrow()
            .iter()
            .filter(|seen| seen.method == method && seen.path.contains(path_part))
            .count()
    }

    fn serve(&self, request: &Request<'_>) -> (u16, Value) {
        let (path, query) = request.path.split_once('?').unwrap_or((request.path, ""));
        let body = || -> Value {
            serde_json::from_slice(request.body.expect("a body")).expect("a JSON body")
        };
        if path == "/info" {
            return (200, self.info());
        }
        match (request.method, path.rsplit('/').next()) {
            (Method::Post, Some("envelopes")) => self.push(&body()),
            (Method::Get, Some("envelopes")) => {
                let after = query
                    .strip_prefix("after_seq=")
                    .and_then(|n| n.parse().ok())
                    .expect("after_seq");
                self.pull(after)
            }
            (Method::Post, Some("acks")) => self.ack(&body()),
            _ => panic!("the fake does not serve this route"),
        }
    }

    fn info(&self) -> Value {
        json!({
            "protocol_versions": [1],
            "suites": [1],
            "limits": {
                "max_artifact_bytes": "1048576",
                "push_batch_max_envelopes": self.batch_max.get(),
                "pull_page_max_entries": self.page_max.get(),
                "pull_page_max_bytes": "1048576",
                "orphan_grace_seconds": 0,
                "superseded_root_window_seconds": 0,
            },
        })
    }

    fn push(&self, body: &Value) -> (u16, Value) {
        let base_seq: u64 = body["base_seq"].as_str().unwrap().parse().unwrap();
        let mut index = self.index.borrow_mut();
        let mut known = Vec::new();
        let mut parsed_all = Vec::new();
        for (at, one) in body["envelopes"].as_array().unwrap().iter().enumerate() {
            let bytes = URL_SAFE_NO_PAD
                .decode(one["envelope"].as_str().unwrap())
                .unwrap();
            let parsed = parse_push(&bytes, &self.vault_id).expect("a well formed push");
            let command_id = id_text(&parsed.header.object_id);
            match decide_push(&*index, &parsed.identity).expect("a consistent index") {
                PushDecision::Replay(record) => known.push(Some(record.seq)),
                PushDecision::Unknown => known.push(None),
                PushDecision::ProtocolFork => {
                    let accepted = index
                        .by_command_id(&parsed.header.object_id)
                        .map_or(1, |record| record.seq);
                    return error(
                        409,
                        "ProtocolFork",
                        json!({
                            "index": at,
                            "command_id": command_id,
                            "accepted_seq": accepted.to_string(),
                        }),
                    );
                }
            }
            parsed_all.push((parsed, bytes, command_id));
        }
        let head = self.head_seq();
        if known.iter().any(Option::is_none) && base_seq != head {
            let accepted: Vec<Value> = known
                .iter()
                .zip(&parsed_all)
                .filter_map(|(seq, (_, _, command_id))| {
                    seq.map(|seq| {
                        json!({
                            "command_id": command_id,
                            "seq": seq.to_string(),
                            "result_ref": null,
                        })
                    })
                })
                .collect();
            let floor = self.floor.get();
            let gone = base_seq < floor;
            let (entries, has_more) = if gone {
                (Vec::new(), false)
            } else {
                self.page(base_seq)
            };
            let mut details = json!({
                "head_seq": head.to_string(),
                "floor_seq": floor.to_string(),
                "accepted": accepted,
                "entries": entries,
                "has_more": has_more,
                "snapshot_required": gone,
            });
            if self.voids.get() {
                details["voids"] = json!([]);
            }
            return error(409, "HeadMismatch", details);
        }
        let mut results = Vec::new();
        for (seq, (parsed, bytes, command_id)) in known.into_iter().zip(parsed_all) {
            let duplicate = seq.is_some();
            let seq = seq.unwrap_or_else(|| {
                let seq = self.head_seq() + 1;
                index
                    .0
                    .push(parsed.identity.accepted(parsed.header.key_epoch, seq, None));
                self.envelopes.borrow_mut().push(bytes);
                seq
            });
            let mut result = json!({
                "command_id": command_id,
                "seq": seq.to_string(),
                "result_ref": null,
                "duplicate": duplicate,
            });
            if self.voids.get() {
                result["void_claims"] = json!([]);
            }
            results.push(result);
        }
        (
            200,
            json!({ "head_seq": self.head_seq().to_string(), "results": results }),
        )
    }

    /// The entries after `after`, at most `page_max` envelopes, and whether more remain.
    fn page(&self, after: u64) -> (Vec<Value>, bool) {
        let envelopes = self.envelopes.borrow();
        let head = envelopes.len() as u64;
        let last = head.min(after.saturating_add(self.page_max.get() as u64));
        let mut entries = Vec::new();
        self.epochs_at(after, after == 0, &mut entries);
        for seq in after + 1..=last {
            if self.omit_seq.get() != Some(seq) {
                entries.push(json!({
                    "type": "envelope",
                    "seq": seq.to_string(),
                    "envelope": URL_SAFE_NO_PAD.encode(&envelopes[(seq - 1) as usize]),
                    "artifact_manifest": [],
                }));
            }
            self.epochs_at(seq, true, &mut entries);
        }
        (entries, last < head)
    }

    fn epochs_at(&self, position: u64, include: bool, entries: &mut Vec<Value>) {
        for epoch in self.epochs.borrow().iter() {
            if include && epoch.position == position {
                entries.push(json!({
                    "type": "epoch",
                    "position": position.to_string(),
                    "ordinal": epoch.ordinal.to_string(),
                    "epoch_record_id": hex(&epoch.record_id),
                }));
            }
        }
    }

    fn pull(&self, after: u64) -> (u16, Value) {
        let floor = self.floor.get();
        if after < floor {
            return error(
                410,
                "TailTruncated",
                json!({
                    "latest_snapshot": {
                        "snapshot_id": id_text(&[0x77; 16]),
                        "base_seq": floor.to_string(),
                        "key_epoch": "1",
                    },
                }),
            );
        }
        let (entries, has_more) = self.page(after);
        let mut page = json!({
            "head_seq": self.head_seq().to_string(),
            "floor_seq": floor.to_string(),
            "has_more": has_more,
            "entries": entries,
        });
        if self.voids.get() {
            page["voids"] = json!([]);
        }
        (200, page)
    }

    fn ack(&self, body: &Value) -> (u16, Value) {
        let seq: u64 = body["seq"].as_str().unwrap().parse().unwrap();
        if seq > self.head_seq() {
            return error(409, "AckBeyondHead", json!({}));
        }
        self.acked.set(self.acked.get().max(seq));
        (200, json!({ "last_ack_seq": self.acked.get().to_string() }))
    }
}

impl Transport for FakeService {
    fn send(&self, request: &Request<'_>) -> Result<Response<'_>, TransportError> {
        self.seen.borrow_mut().push(Seen {
            method: request.method,
            path: request.path.to_owned(),
            bearer: request.bearer.map(str::to_owned),
            body: request.body.map(<[u8]>::to_vec),
        });
        let script = self.script.borrow_mut().pop_front();
        match script {
            Some(Script::Lose) => Err(TransportError::NoAnswer),
            Some(Script::LoseAnswer) => {
                self.serve(request);
                Err(TransportError::NoAnswer)
            }
            Some(Script::Answer {
                status,
                retry_after,
                body,
            }) => Ok(Response {
                status,
                retry_after,
                body: Box::new(Cursor::new(body.into_bytes())),
            }),
            Some(Script::Pass) | None => {
                let (status, body) = self.serve(request);
                Ok(Response {
                    status,
                    retry_after: None,
                    body: Box::new(Cursor::new(body.to_string().into_bytes())),
                })
            }
        }
    }
}

pub fn error_body(code: &str, details: Value) -> String {
    json!({ "error": { "code": code, "message": "synthetic", "details": details } }).to_string()
}

pub fn id_text(id: &[u8; 16]) -> String {
    uuid::Uuid::from_bytes(*id).hyphenated().to_string()
}

fn error(status: u16, code: &str, details: Value) -> (u16, Value) {
    (
        status,
        json!({ "error": { "code": code, "message": "synthetic", "details": details } }),
    )
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
