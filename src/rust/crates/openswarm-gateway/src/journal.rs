//! `ledger.jsonl`: the append-only transition journal (docs/RUST_ACCOUNTING.md). This module is the
//! record format, its strict parser, the replay that validates a journal and projects the books
//! from it, the terminal `seal` record and the finalization checks, the `Summary` (and its 8-field
//! wire view `LedgerSummary`) that `verify` returns and the gateway writes to `ledger.json`, and
//! the policy hash the header binds. The actor that writes the journal is `ledger.rs`. No `f64`
//! lives here.
#![deny(unused_must_use)]
#![deny(clippy::let_underscore_must_use)]

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::Read as _,
    path::{Path, PathBuf},
};

use openswarm_proto::Spend;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    books::{Books, Limits},
    safeopen::{self, DirRule, FileRule, Owner as FileOwner},
    sys,
};

/// The journal format this binary writes and reads.
pub const FORMAT: u32 = 2;
pub const JOURNAL: &str = "ledger.jsonl";
pub const LOCK: &str = "ledger.lock";
/// The 8-field `LedgerSummary` the gateway writes at seal (and at stop-admission, unsealed).
pub const SUMMARY: &str = "ledger.json";
/// The full `Summary` beside it.
pub const DETAIL: &str = "ledger-detail.json";
pub const SPEND: &str = "spend.jsonl";
/// The canonical commit of this binary, or `dev` outside a release build.
pub const BINARY: &str = match option_env!("OPENSWARM_COMMIT") {
    Some(c) => c,
    None => "dev",
};
pub const DEFAULT_MAX_RECORD_BYTES: u32 = 4096;
/// The largest journal or report `verify` and the gateway read.
pub const MAX_JOURNAL_READ: u64 = 1 << 30;
/// `ledger.json` and `ledger-detail.json` are each at most this many bytes, written and read. With
/// the journal's 192 MiB and the report's 48 MiB defaults the run directory's ledger files fit a
/// 256 MiB reservation.
pub const MAX_SUMMARY_BYTES: u64 = 8 << 20;

/// Every way the ledger refuses. Messages name paths, rules and counts, never request values or
/// secrets.
#[derive(Debug, Error)]
pub enum LedgerError {
    #[error("ledger: {op} {path}: {source}")]
    Io {
        path: PathBuf,
        op: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("ledger: {path}: {why}")]
    UnsafePath { path: PathBuf, why: String },
    #[error("ledger: the run directory is on `{fstype}`, not an allowed local filesystem")]
    UnsupportedFs { fstype: String },
    #[error("ledger: {path} is held by another gateway ({owner})")]
    Owned { path: PathBuf, owner: String },
    #[error("ledger: {path} was {what}: ownership lost")]
    LockLost { path: PathBuf, what: &'static str },
    #[error("ledger: the journal was written under a different policy ({group} differ)")]
    PolicyMismatch { group: &'static str },
    #[error("ledger: the journal belongs to run `{journal}`, not `{given}`")]
    RunMismatch { journal: String, given: String },
    #[error("ledger: the {which} limit ({limit}) is reached")]
    Full { which: &'static str, limit: u64 },
    #[error("ledger: record {seq} is {bytes} bytes, over the bound")]
    RecordTooLarge { seq: u64, bytes: u64 },
    #[error("ledger: invalid journal at line {line}, byte {offset}: {why}")]
    InvalidJournal { line: u64, offset: u64, why: String },
    #[error("ledger: invalid report {path} at line {line}: {why}")]
    InvalidReport { path: PathBuf, line: u64, why: String },
    #[error("ledger: the report does not match the sealed journal: {why}")]
    ReportMismatch { why: String },
    #[error(
        "ledger: the journal is not sealed (last seq {last_seq}); the run has no durable closure"
    )]
    NotSealed { last_seq: u64 },
    #[error("ledger: call {call} is already settled")]
    AlreadySettled { call: u64 },
    #[error("ledger: call {call} cannot go from {from} to {to}")]
    IllegalTransition { call: u64, from: &'static str, to: &'static str },
    #[error("ledger: admission is blocked ({why} on call {call}) until reconciliation")]
    Blocked { why: &'static str, call: u64 },
    #[error("ledger: the writer queue is full")]
    Busy,
    #[error("ledger: admission stopped by the operator")]
    Stopped,
    #[error("ledger: {in_flight} calls still in flight after the drain deadline")]
    Drain { in_flight: u64 },
    #[error("ledger: {log} still had queued call lines at the flush deadline")]
    CallsFlush { log: &'static str },
    #[error("ledger failed: {reason}")]
    Failed { reason: String },
}

impl LedgerError {
    /// The refusal code a guest sees, 1:1 with the variant.
    pub fn code(&self) -> &'static str {
        match self {
            LedgerError::Io { .. } |
            LedgerError::LockLost { .. } |
            LedgerError::Failed { .. } |
            LedgerError::Busy => "ledger_unavailable",
            LedgerError::Full { .. } => "ledger_full",
            LedgerError::Blocked { .. } => "run_blocked",
            LedgerError::Stopped => "admission_stopped",
            LedgerError::UnsafePath { .. } => "unsafe_path",
            LedgerError::UnsupportedFs { .. } => "unsupported_fs",
            LedgerError::Owned { .. } => "owned",
            LedgerError::PolicyMismatch { .. } => "policy_mismatch",
            LedgerError::RunMismatch { .. } => "run_mismatch",
            LedgerError::RecordTooLarge { .. } => "record_too_large",
            LedgerError::InvalidJournal { .. } => "invalid_journal",
            LedgerError::InvalidReport { .. } => "invalid_report",
            LedgerError::ReportMismatch { .. } => "report_mismatch",
            LedgerError::NotSealed { .. } => "not_sealed",
            LedgerError::Drain { .. } => "drain_timeout",
            LedgerError::CallsFlush { .. } => "calls_flush_timeout",
            LedgerError::AlreadySettled { .. } => "already_settled",
            LedgerError::IllegalTransition { .. } => "illegal_transition",
        }
    }

    /// The HTTP status for a refusal at admission.
    pub fn status(&self) -> u16 {
        match self {
            LedgerError::Blocked { .. } => 409,
            LedgerError::AlreadySettled { .. } | LedgerError::IllegalTransition { .. } => 500,
            _ => 503,
        }
    }
}

// ---- records
// --------------------------------------------------------------------------------------------------------

/// Who wrote the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    pub pid: u32,
    pub uid: u32,
    pub host: String,
}

/// The token and request rate limits bound at open; `verify` rebuilds the books from these.
/// Historical monetary fields are refused as unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Caps {
    pub rpm: Option<u32>,
    pub tpm: Option<u64>,
}

impl Caps {
    pub fn limits(self) -> Limits {
        Limits { rpm: self.rpm, tpm: self.tpm }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Recovered {
    pub uncertain: u64,
}

/// How a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The reply's usage, non-zero.
    Usage,
    /// Mock mode: scripted usage, no provider call.
    Mock,
    /// Usage unknown: token estimates retained by the owner that dispatched.
    Reservation,
    /// Recovery closed a call whose provider outcome is uncertain.
    Uncertain,
    /// The provider answered with a failure (an HTTP 4xx/5xx, or a stream that ended in
    /// `response.failed` or `error`) and reported no usage: settled at zero tokens, the
    /// reservation released, the error type recorded. It does not block the run.
    UpstreamError,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Usage => "usage",
            Outcome::Mock => "mock",
            Outcome::Reservation => "reservation",
            Outcome::Uncertain => "uncertain",
            Outcome::UpstreamError => "upstream_error",
        }
    }
}

/// The longest error type an `upstream_error` settle records.
pub const MAX_ERROR_TYPE: usize = 64;

/// Whether `e` may stand as an `upstream_error` settle's error type: 1 to [`MAX_ERROR_TYPE`]
/// bytes of `[A-Za-z0-9_.-]`. A type or code, never a message: the alphabet has no space.
pub fn valid_error_type(e: &str) -> bool {
    !e.is_empty() &&
        e.len() <= MAX_ERROR_TYPE &&
        e.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Why admission is blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockWhy {
    Unknown,
    Uncertain,
}

impl BlockWhy {
    pub fn name(self) -> &'static str {
        match self {
            BlockWhy::Unknown => "unknown",
            BlockWhy::Uncertain => "uncertain",
        }
    }
}

/// One journal line. Parsed strictly: unknown fields, duplicate fields, a non-object, trailing data
/// all refuse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Record {
    Header {
        seq: u64,
        format: u32,
        binary: String,
        run: String,
        policy: String,
        secrets: String,
        fstype: String,
        caps: Caps,
        at_ms: i64,
        owner: Owner,
    },
    Open {
        seq: u64,
        at_ms: i64,
        binary: String,
        owner: Owner,
        recovered: Recovered,
    },
    Reserve {
        seq: u64,
        call: u64,
        agent: String,
        request: String,
        route: String,
        model: String,
        tokens: u64,
        est_in: u64,
        max_out: u64,
        at_ms: i64,
    },
    Dispatch {
        seq: u64,
        call: u64,
        at_ms: i64,
    },
    Response {
        seq: u64,
        call: u64,
        status: u16,
        at_ms: i64,
    },
    Settle {
        seq: u64,
        call: u64,
        outcome: Outcome,
        input: u64,
        output: u64,
        cached: u64,
        status: u16,
        ms: u64,
        /// On an `upstream_error` settle only: the provider's error type ([`valid_error_type`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Block {
        seq: u64,
        why: BlockWhy,
        call: u64,
        at_ms: i64,
    },
    /// The durable closure: bound to the exact last sequence and the SHA-256 of every journal byte
    /// before this line, and to the report (`spend.jsonl`) as reconciled when sealing. Only an
    /// `open` may follow it.
    Seal {
        seq: u64,
        at_ms: i64,
        last_seq: u64,
        digest: String,
        spend_lines: u64,
        spend_digest: String,
        storage_failures: u64,
    },
}

impl Record {
    pub fn seq(&self) -> u64 {
        match self {
            Record::Header { seq, .. } |
            Record::Open { seq, .. } |
            Record::Reserve { seq, .. } |
            Record::Dispatch { seq, .. } |
            Record::Response { seq, .. } |
            Record::Settle { seq, .. } |
            Record::Block { seq, .. } |
            Record::Seal { seq, .. } => *seq,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Record::Header { .. } => "header",
            Record::Open { .. } => "open",
            Record::Reserve { .. } => "reserve",
            Record::Dispatch { .. } => "dispatch",
            Record::Response { .. } => "response",
            Record::Settle { .. } => "settle",
            Record::Block { .. } => "block",
            Record::Seal { .. } => "seal",
        }
    }

    /// The line, newline-terminated.
    pub fn encode(&self) -> Vec<u8> {
        let mut v = serde_json::to_vec(self).expect("a Record serializes");
        v.push(b'\n');
        v
    }
}

/// Parse one line (without its newline) strictly.
pub fn parse_record(line: &[u8]) -> Result<Record, String> {
    if line.first() != Some(&b'{') || line.last() != Some(&b'}') {
        return Err("a record is one JSON object with nothing before or after it".into());
    }
    serde_json::from_slice::<Record>(line).map_err(|e| e.to_string())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// ---- replay
// ---------------------------------------------------------------------------------------------------------

/// Where a call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Reserved,
    Dispatched,
    ResponseSeen,
    Settled(Outcome),
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::Reserved => "reserved",
            Stage::Dispatched => "dispatched",
            Stage::ResponseSeen => "response_seen",
            Stage::Settled(_) => "settled",
        }
    }
}

/// What a settle said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    pub outcome: Outcome,
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub status: u16,
    pub ms: u64,
    /// The provider's error type of an `upstream_error` settle.
    pub error: Option<String>,
}

/// One call as the journal describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallState {
    pub agent: String,
    pub request: String,
    pub route: String,
    pub model: String,
    pub tokens: u64,
    pub est_in: u64,
    pub max_out: u64,
    pub at_ms: i64,
    pub stage: Stage,
    /// The settle record's numbers, once settled.
    pub settled: Option<Settled>,
}

impl CallState {
    /// The `spend.jsonl` line of a settled call.
    pub fn spend_line(&self, call: u64) -> Option<Spend> {
        let s = self.settled.as_ref()?;
        Some(Spend {
            at_ms: self.at_ms,
            agent: self.agent.clone(),
            request: self.request.clone(),
            route: self.route.clone(),
            model: self.model.clone(),
            status: s.status,
            input_tokens: s.input,
            output_tokens: s.output,
            cached_tokens: s.cached,
            basis: s.outcome.name().to_string(),
            ms: s.ms,
            call: Some(call),
            ns: openswarm_proto::agent_namespace(&self.agent).map(str::to_string),
            error: s.error.clone(),
        })
    }
}

/// The header as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub format: u32,
    pub binary: String,
    pub run: String,
    pub policy: String,
    pub secrets: String,
    pub fstype: String,
    pub caps: Caps,
    pub owner: Owner,
}

/// The seal in force (the last record), as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealInfo {
    pub seq: u64,
    pub digest: String,
    pub spend_lines: u64,
    pub spend_digest: String,
    pub storage_failures: u64,
}

/// A validated journal, projected.
#[derive(Debug, Clone)]
pub struct Replay {
    pub header: Header,
    pub calls: BTreeMap<u64, CallState>,
    pub books: Books,
    pub blocked: bool,
    /// The latest block: (call, why).
    pub last_block: Option<(u64, BlockWhy)>,
    pub unknown: u64,
    pub uncertain: u64,
    pub last_seq: u64,
    pub bytes: u64,
    pub lines: u64,
    /// Set while the last record is a `seal`.
    pub seal: Option<SealInfo>,
    pending_block: Option<(u64, BlockWhy)>,
    /// The call of an unknown-usage settle that was the previous record. Journals written before
    /// unknown usage stopped blocking the run follow that settle with a `block`; it is still
    /// accepted there, and only there.
    legacy_block: Option<u64>,
}

impl Replay {
    fn invalid(line: u64, offset: u64, why: impl Into<String>) -> LedgerError {
        LedgerError::InvalidJournal { line, offset, why: why.into() }
    }

    /// Apply one record, in order. `line`/`offset` name it in an error. A `seal`'s digest is
    /// checked by `replay`, which has the bytes; `apply` checks its sequence binding.
    pub fn apply(&mut self, r: &Record, line: u64, offset: u64) -> Result<(), LedgerError> {
        let inv = |why: String| Self::invalid(line, offset, why);
        let seq = r.seq();
        if seq != self.last_seq + 1 {
            return Err(inv(format!("seq {seq} after {}", self.last_seq)));
        }
        let legacy_block = self.legacy_block.take();
        if let Some((call, why)) = self.pending_block {
            match r {
                Record::Block { why: w, call: c, .. } if *w == why && *c == call => {}
                _ => {
                    return Err(inv(format!(
                        "settle of call {call} lacks its block ({})",
                        why.name()
                    )))
                }
            }
        }
        if self.seal.is_some() && !matches!(r, Record::Open { .. }) {
            return Err(inv(format!("{} after the seal; only an open may follow it", r.kind())));
        }
        match r {
            Record::Header { .. } => return Err(inv("a second header".into())),
            Record::Open { .. } => self.seal = None,
            Record::Reserve {
                call,
                agent,
                request,
                route,
                model,
                tokens,
                est_in,
                max_out,
                at_ms,
                ..
            } => {
                if *call != seq {
                    return Err(inv(format!("reserve call {call} is not its seq {seq}")));
                }
                if self.calls.contains_key(call) {
                    return Err(inv(format!("call {call} reserved twice")));
                }
                self.books.hold(agent, *call, *tokens, *at_ms);
                self.calls.insert(
                    *call,
                    CallState {
                        agent: agent.clone(),
                        request: request.clone(),
                        route: route.clone(),
                        model: model.clone(),
                        tokens: *tokens,
                        est_in: *est_in,
                        max_out: *max_out,
                        at_ms: *at_ms,
                        stage: Stage::Reserved,
                        settled: None,
                    },
                );
            }
            Record::Dispatch { call, .. } => {
                let c = self
                    .calls
                    .get_mut(call)
                    .ok_or_else(|| inv(format!("dispatch of unknown call {call}")))?;
                if c.stage != Stage::Reserved {
                    return Err(inv(format!("dispatch of call {call} from {}", c.stage.name())));
                }
                c.stage = Stage::Dispatched;
            }
            Record::Response { call, .. } => {
                let c = self
                    .calls
                    .get_mut(call)
                    .ok_or_else(|| inv(format!("response of unknown call {call}")))?;
                if c.stage != Stage::Dispatched {
                    return Err(inv(format!("response of call {call} from {}", c.stage.name())));
                }
                c.stage = Stage::ResponseSeen;
            }
            Record::Settle { call, outcome, input, output, cached, status, ms, error, .. } => {
                let c = self
                    .calls
                    .get_mut(call)
                    .ok_or_else(|| inv(format!("settle of unknown call {call}")))?;
                let legal = match (outcome, c.stage) {
                    (_, Stage::Settled(_)) => false,
                    (Outcome::Mock, Stage::Reserved) => true,
                    (
                        Outcome::Usage | Outcome::Reservation,
                        Stage::Dispatched | Stage::ResponseSeen,
                    ) => true,
                    (Outcome::Uncertain, _) => true,
                    // a failure is a provider's answer: there was a response
                    (Outcome::UpstreamError, Stage::ResponseSeen) => true,
                    _ => false,
                };
                if !legal {
                    return Err(inv(format!(
                        "settle {} of call {call} from {}",
                        outcome.name(),
                        c.stage.name()
                    )));
                }
                // An upstream error carries its type and no tokens; no other settle carries a type.
                let failed = *outcome == Outcome::UpstreamError;
                let error_ok = match error {
                    Some(e) => {
                        failed && valid_error_type(e) && *input == 0 && *output == 0 && *cached == 0
                    }
                    None => !failed,
                };
                if !error_ok {
                    return Err(inv(format!(
                        "settle {} of call {call} with an invalid error type or token counts",
                        outcome.name()
                    )));
                }
                c.stage = Stage::Settled(*outcome);
                c.settled = Some(Settled {
                    outcome: *outcome,
                    input: *input,
                    output: *output,
                    cached: *cached,
                    status: *status,
                    ms: *ms,
                    error: error.clone(),
                });
                let agent = c.agent.clone();
                self.books.settle(&agent, *call, *input, *output, *cached);
                if failed {
                    self.books.note_failed(&agent);
                }
                // Unknown usage is counted and the run goes on: the call is already charged at
                // its reservation, the most it can have used. Only an uncertain outcome blocks.
                self.pending_block = match outcome {
                    Outcome::Uncertain => Some((*call, BlockWhy::Uncertain)),
                    _ => None,
                };
                if *outcome == Outcome::Reservation {
                    self.unknown += 1;
                    self.legacy_block = Some(*call);
                }
            }
            Record::Block { why, call, .. } => {
                match (self.pending_block.take(), why) {
                    (Some((c, w)), _) if c == *call && w == *why => self.uncertain += 1,
                    // Written by a gateway that still blocked on unknown usage; the settle before
                    // it has counted the call.
                    (None, BlockWhy::Unknown) if legacy_block == Some(*call) => {}
                    _ => {
                        return Err(inv(format!(
                            "block {} of call {call} without its settle",
                            why.name()
                        )))
                    }
                }
                self.blocked = true;
                self.last_block = Some((*call, *why));
            }
            Record::Seal {
                last_seq, digest, spend_lines, spend_digest, storage_failures, ..
            } => {
                if *last_seq != self.last_seq {
                    return Err(inv(format!(
                        "seal binds last seq {last_seq}, the journal is at {}",
                        self.last_seq
                    )));
                }
                self.seal = Some(SealInfo {
                    seq,
                    digest: digest.clone(),
                    spend_lines: *spend_lines,
                    spend_digest: spend_digest.clone(),
                    storage_failures: *storage_failures,
                });
            }
        }
        self.last_seq = seq;
        Ok(())
    }

    /// Nothing may be left half done at the end of the journal.
    pub fn finish(&self, line: u64, offset: u64) -> Result<(), LedgerError> {
        if let Some((call, why)) = self.pending_block {
            return Err(Self::invalid(
                line,
                offset,
                format!("settle of call {call} lacks its block ({})", why.name()),
            ));
        }
        Ok(())
    }

    /// Calls that are not settled, in seq order.
    pub fn open_calls(&self) -> impl Iterator<Item = (u64, &CallState)> {
        self.calls
            .iter()
            .filter(|(_, c)| !matches!(c.stage, Stage::Settled(_)))
            .map(|(k, c)| (*k, c))
    }

    /// Settled calls, in seq order.
    pub fn settled_calls(&self) -> impl Iterator<Item = (u64, &CallState)> {
        self.calls.iter().filter(|(_, c)| c.settled.is_some()).map(|(k, c)| (*k, c))
    }

    /// The summary of this journal. `live_storage_failures` is what the running gateway knows (the
    /// seal carries the count it had; a file alone reports the seal's). `spend` is the report
    /// as reconciled, when it was read.
    pub fn summary(&self, live_storage_failures: u64, spend: Option<&SpendCheck>) -> Summary {
        let held_reservations = self.books.open();
        let reconciled = self.unknown == 0 && self.uncertain == 0;
        let storage_failures =
            self.seal.as_ref().map_or(0, |s| s.storage_failures).max(live_storage_failures);
        let sealed = self.seal.is_some();
        let spend_reconciled = match (&self.seal, spend) {
            (Some(seal), Some(check)) => {
                seal.spend_lines == check.lines && seal.spend_digest == check.digest
            }
            _ => false,
        };
        // Unknown usage does not stop a run from completing: it is reported in
        // `unknown_settlements` and makes `reconciled` false.
        let complete = self.uncertain == 0 &&
            held_reservations == 0 &&
            !self.blocked &&
            storage_failures == 0 &&
            sealed &&
            spend_reconciled;
        let agents = self
            .books
            .agents()
            .iter()
            .map(|(a, b)| (a.clone(), AgentSummary { calls: b.calls, open: b.open }))
            .collect();
        Summary {
            complete,
            reconciled,
            calls: self.calls.len() as u64,
            held_reservations,
            unknown_settlements: self.unknown,
            uncertain_settlements: self.uncertain,
            budget_violations: 0,
            storage_failures,
            sealed,
            spend_reconciled,
            journal_digest: self.seal.as_ref().map(|s| s.digest.clone()),
            blocked: self.blocked,
            secrets_profile: self.header.secrets.clone(),
            format_version: self.header.format,
            run: self.header.run.clone(),
            last_seq: self.last_seq,
            agents,
        }
    }
}

/// Validate a whole journal (its bytes) and project it. `max_record` bounds a line. A `seal`'s
/// digest must be the SHA-256 of every byte before its line.
pub fn replay(bytes: &[u8], max_record: u64) -> Result<Replay, LedgerError> {
    let inv =
        |line: u64, offset: u64, why: String| LedgerError::InvalidJournal { line, offset, why };
    if bytes.is_empty() {
        return Err(inv(1, 0, "empty journal".into()));
    }
    if bytes.last() != Some(&b'\n') {
        let line = bytes.iter().filter(|&&b| b == b'\n').count() as u64 + 1;
        let offset = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |p| p as u64 + 1);
        return Err(inv(
            line,
            offset,
            "the last line is not newline-terminated (torn write)".into(),
        ));
    }
    let mut replay: Option<Replay> = None;
    let mut offset = 0u64;
    let mut line = 0u64;
    for raw in bytes[..bytes.len() - 1].split(|&b| b == b'\n') {
        line += 1;
        if raw.len() as u64 > max_record {
            return Err(inv(
                line,
                offset,
                format!("record is {} bytes, over the {max_record} byte bound", raw.len()),
            ));
        }
        let rec = parse_record(raw).map_err(|e| inv(line, offset, e))?;
        if let Record::Seal { digest, .. } = &rec {
            let before = sha256_hex(&bytes[..offset as usize]);
            if *digest != before {
                return Err(inv(
                    line,
                    offset,
                    "seal digest does not match the journal bytes before it".into(),
                ));
            }
        }
        match (&mut replay, &rec) {
            (
                None,
                Record::Header {
                    seq,
                    format,
                    binary,
                    run,
                    policy,
                    secrets,
                    fstype,
                    caps,
                    owner,
                    ..
                },
            ) => {
                if *seq != 0 {
                    return Err(inv(line, offset, format!("header has seq {seq}")));
                }
                if *format != FORMAT {
                    return Err(inv(
                        line,
                        offset,
                        format!(
                        "journal format {format}; this binary reads token-only format {FORMAT}; \
                         use the original binary to verify historical journals"
                    ),
                    ));
                }
                replay = Some(Replay {
                    header: Header {
                        format: *format,
                        binary: binary.clone(),
                        run: run.clone(),
                        policy: policy.clone(),
                        secrets: secrets.clone(),
                        fstype: fstype.clone(),
                        caps: *caps,
                        owner: owner.clone(),
                    },
                    calls: BTreeMap::new(),
                    books: Books::new(caps.limits()),
                    blocked: false,
                    last_block: None,
                    unknown: 0,
                    uncertain: 0,
                    last_seq: 0,
                    bytes: 0,
                    lines: 0,
                    seal: None,
                    pending_block: None,
                    legacy_block: None,
                });
            }
            (None, _) => return Err(inv(line, offset, "the first record is not the header".into())),
            (Some(r), rec) => r.apply(rec, line, offset)?,
        }
        offset += raw.len() as u64 + 1;
    }
    let mut r = replay.expect("a header was seen");
    r.finish(line + 1, offset)?;
    r.bytes = bytes.len() as u64;
    r.lines = line;
    Ok(r)
}

// ---- the report
// -----------------------------------------------------------------------------------------------------

/// `spend.jsonl` as reconciled against a journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpendCheck {
    pub lines: u64,
    pub digest: String,
    /// Call ids with a line.
    pub calls: BTreeMap<u64, ()>,
}

/// Check every report line against its journal call, including tokens, identity and outcome.
/// A refusal has no call or token usage. A disagreeing report is an error, never skipped.
/// Missing settled-call lines are backfilled at open, before sealing.
pub fn reconcile_spend(
    replay: &Replay,
    bytes: &[u8],
    path: &Path,
) -> Result<SpendCheck, LedgerError> {
    let bad =
        |line: u64, why: String| LedgerError::InvalidReport { path: path.to_path_buf(), line, why };
    if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
        let line = bytes.iter().filter(|&&b| b == b'\n').count() as u64 + 1;
        return Err(bad(line, "the last line is not newline-terminated".into()));
    }
    let mut calls = BTreeMap::new();
    let mut lines = 0u64;
    if !bytes.is_empty() {
        for raw in bytes[..bytes.len() - 1].split(|&b| b == b'\n') {
            lines += 1;
            let s: Spend = serde_json::from_slice(raw).map_err(|e| bad(lines, e.to_string()))?;
            match s.call {
                Some(call) => {
                    let c = replay.calls.get(&call).filter(|c| c.settled.is_some()).ok_or_else(
                        || bad(lines, format!("call {call} is not a settled call of the journal")),
                    )?;
                    if c.spend_line(call).as_ref() != Some(&s) {
                        return Err(bad(lines, format!("call {call} disagrees with the journal")));
                    }
                    if calls.insert(call, ()).is_some() {
                        return Err(bad(lines, format!("call {call} has two lines")));
                    }
                }
                None => {
                    if s.basis != "refused" ||
                        s.input_tokens != 0 ||
                        s.output_tokens != 0 ||
                        s.cached_tokens != 0
                    {
                        return Err(bad(
                            lines,
                            "a line without a call must be a refusal with no token usage".into(),
                        ));
                    }
                }
            }
        }
    }
    Ok(SpendCheck { lines, digest: sha256_hex(bytes), calls })
}

// ---- summary
// --------------------------------------------------------------------------------------------------------

/// What a journal says about a run: `ledger::verify`'s result, `ledger-detail.json`, and the admin
/// `/status` `detail`. Its 8-field wire view is [`LedgerSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Summary {
    /// `uncertain == 0 ∧ every call terminal ∧ !blocked ∧ storage_failures == 0 ∧ sealed ∧
    /// spend_reconciled`. A complete ledger may hold unknown settlements; `reconciled` says
    /// whether it does.
    pub complete: bool,
    /// `unknown == 0 ∧ uncertain == 0`. Every admitted call has known usage or a mock result.
    pub reconciled: bool,
    pub calls: u64,
    /// Calls not yet settled.
    pub held_reservations: u64,
    /// `reservation` settles (usage unknown while the owner was alive). Each is charged at its
    /// reservation and the run goes on.
    pub unknown_settlements: u64,
    /// `uncertain` settles (closed by recovery).
    pub uncertain_settlements: u64,
    /// Always 0: there are no money caps to violate (removed 2026-10-14). Kept because recorded
    /// runs carry it.
    pub budget_violations: u64,
    /// Live failures of the gateway that wrote the journal, carried by the seal.
    pub storage_failures: u64,
    /// The last record is a `seal` bound to the journal's digest.
    pub sealed: bool,
    /// `spend.jsonl` matches the seal's line count and digest and agrees with the journal line by
    /// line.
    pub spend_reconciled: bool,
    /// The seal's digest of the journal bytes before it.
    pub journal_digest: Option<String>,
    pub blocked: bool,
    pub secrets_profile: String,
    pub format_version: u32,
    pub run: String,
    pub last_seq: u64,
    pub agents: BTreeMap<String, AgentSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentSummary {
    pub calls: u64,
    pub open: u64,
}

/// The wire view the completion check reads (docs/RUST_RECORDING.md §7): exactly these eight
/// fields, camelCase, `deny_unknown_fields`. `ledger.json` holds it; `/status` carries it as
/// `summary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LedgerSummary {
    pub complete: bool,
    pub reconciled: bool,
    pub calls: u64,
    pub held_reservations: u64,
    pub unknown_settlements: u64,
    pub uncertain_settlements: u64,
    pub budget_violations: u64,
    pub storage_failures: u64,
}

impl Summary {
    pub fn wire(&self) -> LedgerSummary {
        LedgerSummary {
            complete: self.complete,
            reconciled: self.reconciled,
            calls: self.calls,
            held_reservations: self.held_reservations,
            unknown_settlements: self.unknown_settlements,
            uncertain_settlements: self.uncertain_settlements,
            budget_violations: self.budget_violations,
            storage_failures: self.storage_failures,
        }
    }
}

// ---- reading a run directory
// --------------------------------------------------------------------------------------

/// Read one file of a run directory through the descriptor-safe path: a no-follow walk to `dir`
/// under `owner`'s rule, `openat` with `O_NOFOLLOW|O_NONBLOCK` (a FIFO cannot block before the type
/// check), the checks on the descriptor (regular, link count 1, owner, bound), then a bounded read.
pub fn read_run_file(
    dir: &Path,
    name: &str,
    owner: FileOwner,
    max: u64,
) -> Result<Vec<u8>, LedgerError> {
    let path = dir.join(name);
    let unsafe_err = |u: safeopen::Unsafe| LedgerError::UnsafePath { path: u.path, why: u.why };
    let dirfd = safeopen::walk(dir, DirRule { owner, allow_sticky: true }).map_err(unsafe_err)?;
    let f = safeopen::open_in(&dirfd, OsStr::new(name), libc::O_RDONLY | libc::O_NONBLOCK, 0)
        .map_err(|e| LedgerError::Io { path: path.clone(), op: "open", source: e })?;
    let rule =
        FileRule { owner, gid: None, exact_mode: None, no_group_other: false, max_size: max };
    safeopen::check_file(&f, &path, rule).map_err(unsafe_err)?;
    let mut bytes = Vec::new();
    f.take(max + 1).read_to_end(&mut bytes).map_err(|e| LedgerError::Io {
        path: path.clone(),
        op: "read",
        source: e,
    })?;
    if bytes.len() as u64 > max {
        return Err(LedgerError::UnsafePath { path, why: "over the read bound".into() });
    }
    Ok(bytes)
}

/// Validate the run directory's journal and report and summarise them, as `owner` (root or the
/// gateway's uid for the gateway's own checks; the Witness names the gateway's uid). The same
/// reader the gateway uses at open: a journal the gateway would refuse, `verify_run` refuses with
/// the same error; a corrupted report is an error too.
///
/// ```no_run
/// use openswarm_gateway::safeopen::Owner;
/// let s = openswarm_gateway::journal::verify_run(
///     std::path::Path::new("runs/r-7"),
///     Owner::RootOrUid(1000),
/// )
/// .unwrap();
/// assert!(s.sealed || !s.complete);
/// ```
pub fn verify_run(dir: &Path, owner: FileOwner) -> Result<Summary, LedgerError> {
    let journal = read_run_file(dir, JOURNAL, owner, MAX_JOURNAL_READ)?;
    let r = replay(&journal, u64::from(DEFAULT_MAX_RECORD_BYTES))?;
    let spend = match read_run_file(dir, SPEND, owner, MAX_JOURNAL_READ) {
        Ok(bytes) => Some(reconcile_spend(&r, &bytes, &dir.join(SPEND))?),
        Err(LedgerError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            None
        }
        Err(e) => return Err(e),
    };
    let mut s = r.summary(0, spend.as_ref());
    if s.sealed {
        // A seal counts only with its publication: `ledger-detail.json` is written after the seal's
        // sync returned, so a seal whose sync failed (its bytes may still be visible) has
        // no publication and is no closure.
        let published = read_run_file(dir, DETAIL, owner, MAX_SUMMARY_BYTES)
            .ok()
            .and_then(|b| serde_json::from_slice::<Summary>(&b).ok())
            .is_some_and(|d| d.sealed && d.journal_digest == s.journal_digest);
        if !published {
            s.sealed = false;
            s.complete = false;
        }
    }
    Ok(s)
}

/// Validate the journal at `path` (`<run>/ledger.jsonl`) and its run's report, as the current uid
/// or root.
pub fn verify(path: &Path) -> Result<Summary, LedgerError> {
    let (dir, name) =
        safeopen::split(path).map_err(|u| LedgerError::UnsafePath { path: u.path, why: u.why })?;
    if name != JOURNAL {
        return Err(LedgerError::UnsafePath {
            path: path.to_path_buf(),
            why: format!("not {JOURNAL}"),
        });
    }
    verify_run(&dir, FileOwner::RootOrUid(sys::euid()))
}

/// The finalization a completion check may rely on: the journal is sealed (its last record binds
/// the exact last sequence and the digest of every byte before it) and the report matches the seal
/// line by line. A missing seal or a disagreeing report is a typed refusal, never a summary. This
/// is the development `LedgerSource` for `run`: give it the run directory and the uid that owns it.
pub fn finalized(dir: &Path, owner: FileOwner) -> Result<Summary, LedgerError> {
    let s = verify_run(dir, owner)?;
    if !s.sealed {
        return Err(LedgerError::NotSealed { last_seq: s.last_seq });
    }
    if !s.spend_reconciled {
        return Err(LedgerError::ReportMismatch {
            why: "line count or digest differ from the seal".into(),
        });
    }
    Ok(s)
}

/// A `LedgerSummary` a live gateway reported on its admin socket (`/status` → `summary`), accepted
/// only when it says it is sealed by also carrying `detail.sealed == true`: the other
/// `LedgerSource`, for the Witness or `run` while the gateway is up.
pub fn from_status(status: &Value) -> Result<LedgerSummary, LedgerError> {
    let detail: Summary = serde_json::from_value(status["detail"].clone())
        .map_err(|e| LedgerError::ReportMismatch { why: format!("status detail: {e}") })?;
    let wire: LedgerSummary = serde_json::from_value(status["summary"].clone())
        .map_err(|e| LedgerError::ReportMismatch { why: format!("status summary: {e}") })?;
    if !detail.sealed {
        return Err(LedgerError::NotSealed { last_seq: detail.last_seq });
    }
    if wire != detail.wire() {
        return Err(LedgerError::ReportMismatch {
            why: "status summary and detail disagree".into(),
        });
    }
    Ok(wire)
}

// ---- policy
// ---------------------------------------------------------------------------------------------------------

/// Everything the header binds. A changed field group refuses a reopen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub format: u32,
    pub request_policy: u32,
    pub mode: String,
    pub upstream: String,
    pub models: Vec<String>,
    pub caps: Caps,
    pub max_output_tokens: u64,
    pub request_overhead_tokens: u64,
    pub media_ceiling_tokens: Option<u64>,
}

impl Policy {
    fn value(&self) -> Value {
        json!({
            "format": self.format,
            "request_policy": self.request_policy,
            "mode": self.mode,
            "upstream": self.upstream,
            "models": self.models,
            "agent": {
                "rpm": self.caps.rpm, "tpm": self.caps.tpm,
                "max_output_tokens": self.max_output_tokens,
                "request_overhead_tokens": self.request_overhead_tokens,
                "media_ceiling_tokens": self.media_ceiling_tokens,
            },
        })
    }

    /// SHA-256 of the canonical JSON of the policy.
    pub fn hash(&self) -> String {
        let canon = openswarm_proto::canonical(&self.value());
        sha256_hex(canon.as_bytes())
    }

    /// The first field group that differs from `other`, by name, never by value.
    pub fn differs_from(&self, other: &Policy) -> Option<&'static str> {
        if self.format != other.format {
            Some("format")
        } else if self.request_policy != other.request_policy {
            Some("request policy")
        } else if self.mode != other.mode || self.upstream != other.upstream {
            Some("mode or upstream")
        } else if self.models != other.models {
            Some("models")
        } else if self.caps != other.caps {
            Some("caps")
        } else if self.max_output_tokens != other.max_output_tokens ||
            self.request_overhead_tokens != other.request_overhead_tokens ||
            self.media_ceiling_tokens != other.media_ceiling_tokens
        {
            Some("token bounds")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> Owner {
        Owner { pid: 1, uid: 2, host: "h".into() }
    }

    fn header() -> Record {
        Record::Header {
            seq: 0,
            format: FORMAT,
            binary: "dev".into(),
            run: "r".into(),
            policy: "p".into(),
            secrets: "dev".into(),
            fstype: "apfs".into(),
            caps: Caps::default(),
            at_ms: 1,
            owner: owner(),
        }
    }

    fn reserve(seq: u64, tokens: u64) -> Record {
        Record::Reserve {
            seq,
            call: seq,
            agent: "a".into(),
            request: "r1".into(),
            route: "/v1/responses".into(),
            model: "m".into(),
            tokens,
            est_in: 5,
            max_out: 5,
            at_ms: 1,
        }
    }

    fn settle(seq: u64, call: u64, outcome: Outcome, input: u64) -> Record {
        Record::Settle {
            seq,
            call,
            outcome,
            input,
            output: 1,
            cached: 0,
            status: 200,
            ms: 1,
            error: None,
        }
    }

    fn journal(records: &[Record]) -> Vec<u8> {
        records.iter().flat_map(Record::encode).collect()
    }

    /// Append a seal to `j` bound to its bytes and `spend`.
    fn sealed(mut j: Vec<u8>, spend: &[u8], storage_failures: u64) -> Vec<u8> {
        let r = replay(&j, 4096).unwrap();
        let lines =
            if spend.is_empty() { 0 } else { spend.iter().filter(|&&b| b == b'\n').count() as u64 };
        let seal = Record::Seal {
            seq: r.last_seq + 1,
            at_ms: 1,
            last_seq: r.last_seq,
            digest: sha256_hex(&j),
            spend_lines: lines,
            spend_digest: sha256_hex(spend),
            storage_failures,
        };
        j.extend(seal.encode());
        j
    }

    #[test]
    fn an_upstream_error_settles_at_zero_with_its_type_only_after_a_response() {
        let failed = |seq, error: Option<&str>, input| Record::Settle {
            seq,
            call: 1,
            outcome: Outcome::UpstreamError,
            input,
            output: 0,
            cached: 0,
            status: 429,
            ms: 1,
            error: error.map(String::from),
        };
        let head = [
            header(),
            reserve(1, 100),
            Record::Dispatch { seq: 2, call: 1, at_ms: 1 },
            Record::Response { seq: 3, call: 1, status: 429, at_ms: 1 },
        ];
        let mut ok = head.to_vec();
        ok.push(failed(4, Some("insufficient_quota"), 0));
        let r = replay(&journal(&ok), 4096).unwrap();
        let s = r.summary(0, None);
        assert!(s.reconciled && !s.blocked && s.held_reservations == 0, "{s:?}");
        assert_eq!(r.books.agents()["a"].failed, 1);
        let line = r.calls[&1].spend_line(1).unwrap();
        assert_eq!(
            (line.basis.as_str(), line.input_tokens, line.error.as_deref()),
            ("upstream_error", 0, Some("insufficient_quota"))
        );
        // The type travels only on an upstream error; it is required there, a short token, with
        // no tokens; and only a call whose response was seen can have failed upstream.
        let usage_with_type = Record::Settle {
            seq: 4,
            call: 1,
            outcome: Outcome::Usage,
            input: 3,
            output: 1,
            cached: 0,
            status: 200,
            ms: 1,
            error: Some("x".into()),
        };
        for bad in [
            failed(4, None, 0),
            failed(4, Some("no spaces allowed"), 0),
            failed(4, Some(&"a".repeat(MAX_ERROR_TYPE + 1)), 0),
            failed(4, Some("insufficient_quota"), 7),
            usage_with_type,
        ] {
            let mut j = head.to_vec();
            j.push(bad.clone());
            assert!(replay(&journal(&j), 4096).is_err(), "{bad:?}");
        }
        let early = [
            header(),
            reserve(1, 100),
            Record::Dispatch { seq: 2, call: 1, at_ms: 1 },
            failed(3, Some("insufficient_quota"), 0),
        ];
        assert!(replay(&journal(&early), 4096).is_err(), "no response, no upstream error");
        // An older settle line (no `error` key) is byte-for-byte what it was.
        assert!(!String::from_utf8(settle(4, 1, Outcome::Usage, 40).encode())
            .unwrap()
            .contains("error"));
    }

    #[test]
    fn a_clean_journal_replays_and_only_a_seal_completes_it() {
        let j = journal(&[
            header(),
            reserve(1, 100),
            Record::Dispatch { seq: 2, call: 1, at_ms: 1 },
            Record::Response { seq: 3, call: 1, status: 200, at_ms: 1 },
            settle(4, 1, Outcome::Usage, 40),
            reserve(5, 100),
            settle(6, 5, Outcome::Mock, 0),
        ]);
        let r = replay(&j, 4096).unwrap();
        let s = r.summary(0, None);
        assert!(s.reconciled && !s.blocked && !s.sealed && !s.complete, "unsealed: never complete");
        assert_eq!((s.calls, s.held_reservations, s.last_seq), (2, 0, 6));
        // The report: one line per settled call, agreeing with the journal.
        let spend: Vec<u8> = r
            .settled_calls()
            .flat_map(|(c, cs)| {
                let mut v = serde_json::to_vec(&cs.spend_line(c).unwrap()).unwrap();
                v.push(b'\n');
                v
            })
            .collect();
        let check = reconcile_spend(&r, &spend, Path::new("spend.jsonl")).unwrap();
        assert_eq!(check.lines, 2);
        let j = sealed(j, &spend, 0);
        let r = replay(&j, 4096).unwrap();
        let s = r.summary(0, Some(&check));
        assert!(s.sealed && s.spend_reconciled && s.complete, "{s:?}");
        let wire = serde_json::to_value(s.wire()).unwrap();
        assert_eq!(wire.as_object().unwrap().len(), 8);
        assert!(wire["heldReservations"] == 0 && wire["complete"] == true);
        assert_eq!(
            serde_json::from_str::<Summary>(&serde_json::to_string(&s).unwrap()).unwrap(),
            s
        );
        // A seal with live failures, or a report that drifted, is not complete.
        assert!(
            !replay(&sealed(journal(&[header()]), b"", 1), 4096).unwrap().summary(0, None).complete
        );
        let drifted = SpendCheck { lines: 3, ..check.clone() };
        assert!(!r.summary(0, Some(&drifted)).complete);
        // An open after a seal reopens the run; the seal is no longer in force.
        let mut j2 = j.clone();
        j2.extend(
            Record::Open {
                seq: 8,
                at_ms: 1,
                binary: "dev".into(),
                owner: owner(),
                recovered: Recovered::default(),
            }
            .encode(),
        );
        assert!(!replay(&j2, 4096).unwrap().summary(0, Some(&check)).sealed);
        let mut j3 = j;
        j3.extend(reserve(8, 1).encode());
        assert!(
            matches!(replay(&j3, 4096), Err(LedgerError::InvalidJournal { .. })),
            "only an open follows a seal"
        );
    }

    #[test]
    fn legacy_priced_journal_refuses_without_reinterpreting_history() {
        let mut legacy = header();
        if let Record::Header { format, .. } = &mut legacy {
            *format = 1;
        }
        let error = replay(&journal(&[legacy]), 4096).unwrap_err();
        assert!(matches!(error, LedgerError::InvalidJournal { line: 1, .. }));
        assert!(error
            .to_string()
            .contains("use the original binary to verify historical journals"));
    }

    #[test]
    fn unknown_usage_is_counted_without_a_block() {
        let settled = [
            header(),
            reserve(1, 100),
            Record::Dispatch { seq: 2, call: 1, at_ms: 1 },
            settle(3, 1, Outcome::Reservation, 100),
            reserve(4, 100),
        ];
        let r = replay(&journal(&settled), 4096).unwrap();
        let s = r.summary(0, None);
        assert!(!s.blocked && !s.reconciled, "{s:?}");
        assert_eq!((s.unknown_settlements, s.uncertain_settlements), (1, 0));
        // An older gateway's block is accepted only as the record right after its settle.
        let mut late = settled.to_vec();
        late.push(Record::Block { seq: 5, why: BlockWhy::Unknown, call: 1, at_ms: 1 });
        assert!(replay(&journal(&late), 4096).is_err());
    }

    #[test]
    fn open_calls_and_blocks() {
        let j = journal(&[
            header(),
            reserve(1, 100),
            Record::Dispatch { seq: 2, call: 1, at_ms: 1 },
            reserve(3, 100),
            Record::Dispatch { seq: 4, call: 3, at_ms: 1 },
            settle(5, 3, Outcome::Reservation, 100),
            Record::Block { seq: 6, why: BlockWhy::Unknown, call: 3, at_ms: 1 },
        ]);
        let r = replay(&j, 4096).unwrap();
        assert_eq!(r.open_calls().map(|(c, _)| c).collect::<Vec<_>>(), vec![1]);
        let s = r.summary(0, None);
        assert!(s.blocked && !s.reconciled && !s.complete);
        assert_eq!((s.unknown_settlements, s.held_reservations), (1, 1));
        let j = journal(&[
            header(),
            reserve(1, 100),
            Record::Dispatch { seq: 2, call: 1, at_ms: 1 },
            settle(3, 1, Outcome::Usage, 150),
        ]);
        // Reported usage is recorded as is: no clipping to the admission estimate.
        let s = replay(&j, 4096).unwrap().summary(0, None);
        assert_eq!((s.budget_violations, s.blocked, s.reconciled), (0, false, true));
    }

    #[test]
    fn reports_are_checked_line_by_line() {
        let j = journal(&[
            header(),
            reserve(1, 100),
            Record::Dispatch { seq: 2, call: 1, at_ms: 1 },
            settle(3, 1, Outcome::Usage, 40),
        ]);
        let r = replay(&j, 4096).unwrap();
        let line = |s: &Spend| {
            let mut v = serde_json::to_vec(s).unwrap();
            v.push(b'\n');
            v
        };
        let good = r.calls[&1].spend_line(1).unwrap();
        assert!(reconcile_spend(&r, &line(&good), Path::new("s")).is_ok());
        assert!(reconcile_spend(&r, b"", Path::new("s")).is_ok(), "empty is a valid report");
        let mut wrong = good.clone();
        wrong.input_tokens = 41;
        let err = reconcile_spend(&r, &line(&wrong), Path::new("s")).unwrap_err();
        assert!(matches!(err, LedgerError::InvalidReport { line: 1, .. }), "{err}");
        let mut two = line(&good);
        two.extend(line(&good));
        assert!(reconcile_spend(&r, &two, Path::new("s")).is_err(), "two lines for one call");
        let mut unknown = good.clone();
        unknown.call = Some(9);
        assert!(reconcile_spend(&r, &line(&unknown), Path::new("s")).is_err());
        let mut refusal = good;
        refusal.call = None;
        assert!(
            reconcile_spend(&r, &line(&refusal), Path::new("s")).is_err(),
            "usage without a call"
        );
        refusal.basis = "refused".into();
        refusal.input_tokens = 0;
        refusal.output_tokens = 0;
        assert!(reconcile_spend(&r, &line(&refusal), Path::new("s")).is_ok());
        assert!(reconcile_spend(&r, b"{\"at_ms\":1", Path::new("s")).is_err(), "torn");
        assert!(reconcile_spend(&r, b"not json\n", Path::new("s")).is_err(), "never skipped");
    }

    #[test]
    fn invalid_journals_refuse_with_line_and_offset() {
        let base = [header(), reserve(1, 100), Record::Dispatch { seq: 2, call: 1, at_ms: 1 }];
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("torn tail", {
                let mut j = journal(&base);
                j.pop();
                j
            }),
            ("seq gap", journal(&[header(), reserve(2, 100)])),
            ("duplicate settle", {
                let mut v = base.to_vec();
                v.push(settle(3, 1, Outcome::Usage, 10));
                v.push(settle(4, 1, Outcome::Usage, 10));
                journal(&v)
            }),
            ("unknown call", journal(&[header(), Record::Dispatch { seq: 1, call: 9, at_ms: 1 }])),
            (
                "response before dispatch",
                journal(&[
                    header(),
                    reserve(1, 100),
                    Record::Response { seq: 2, call: 1, status: 200, at_ms: 1 },
                ]),
            ),
            ("settle lacking its block", {
                let mut v = base.to_vec();
                v.push(settle(3, 1, Outcome::Uncertain, 100));
                journal(&v)
            }),
            ("block without a cause", {
                let mut v = base.to_vec();
                v.push(Record::Block { seq: 3, why: BlockWhy::Unknown, call: 1, at_ms: 1 });
                journal(&v)
            }),
            ("no header", journal(&[reserve(0, 1)])),
            ("second header", journal(&[header(), header()])),
            ("empty", Vec::new()),
            ("array for a record", b"[1]\n".to_vec()),
            ("mid-file bad line", {
                let mut j = journal(&[header()]);
                j.extend_from_slice(b"not json\n");
                j
            }),
            ("extra field", {
                let mut j = journal(&[header()]);
                j.extend_from_slice(
                    br#"{"kind":"dispatch","seq":1,"call":1,"at_ms":1,"extra":true}"#,
                );
                j.push(b'\n');
                j
            }),
            ("duplicate known field", {
                let mut j = journal(&[header()]);
                j.extend_from_slice(br#"{"kind":"dispatch","seq":1,"call":1,"at_ms":1,"seq":1}"#);
                j.push(b'\n');
                j
            }),
            ("trailing data", {
                let mut j = journal(&[header()]);
                j.extend_from_slice(br#"{"kind":"dispatch","seq":1,"call":1,"at_ms":1} x"#);
                j.push(b'\n');
                j
            }),
            ("trailing whitespace", {
                let mut j = journal(&[header()]);
                j.extend_from_slice(br#"{"kind":"dispatch","seq":1,"call":1,"at_ms":1} "#);
                j.push(b'\n');
                j
            }),
            ("unknown kind", {
                let mut j = journal(&[header()]);
                j.extend_from_slice(br#"{"kind":"reconcile","seq":1}"#);
                j.push(b'\n');
                j
            }),
            ("seal with a wrong digest", {
                let mut j = journal(&[header()]);
                j.extend(
                    Record::Seal {
                        seq: 1,
                        at_ms: 1,
                        last_seq: 0,
                        digest: "00".repeat(32),
                        spend_lines: 0,
                        spend_digest: sha256_hex(b""),
                        storage_failures: 0,
                    }
                    .encode(),
                );
                j
            }),
            ("seal binding the wrong seq", {
                let j = journal(&[header()]);
                let mut s = sealed(j, b"", 0);
                // Rewrite last_seq inside the seal line, keeping the digest right.
                let text = String::from_utf8(s.clone())
                    .unwrap()
                    .replace("\"last_seq\":0", "\"last_seq\":5");
                s = text.into_bytes();
                s
            }),
        ];
        for (name, j) in cases {
            match replay(&j, 4096) {
                Err(LedgerError::InvalidJournal { line, offset, why }) => {
                    assert!(line >= 1, "{name}: {why}");
                    assert!(offset as usize <= j.len(), "{name}");
                }
                other => panic!("{name}: {other:?}"),
            }
        }
        // A duplicate field is caught on the raw line, where a generic Value parse would keep the
        // last one.
        let dup = br#"{"kind":"dispatch","seq":1,"call":1,"at_ms":1,"seq":7}"#;
        assert!(serde_json::from_slice::<Value>(dup).is_ok());
        assert!(parse_record(dup).unwrap_err().contains("duplicate"));
        // Over the record bound.
        let mut j = journal(&[header()]);
        let big = Record::Reserve {
            seq: 1,
            call: 1,
            agent: "a".repeat(5000),
            request: "r".into(),
            route: "/v1/responses".into(),
            model: "m".into(),
            tokens: 1,
            est_in: 1,
            max_out: 1,
            at_ms: 1,
        };
        j.extend(big.encode());
        assert!(matches!(replay(&j, 4096), Err(LedgerError::InvalidJournal { line: 2, .. })));
    }

    #[test]
    fn policy_hash_names_the_group_that_differs() {
        let p = Policy {
            format: FORMAT,
            request_policy: 1,
            mode: "openai".into(),
            upstream: "https://api.openai.com".into(),
            models: vec!["gpt-5".into()],
            caps: Caps { rpm: Some(1), tpm: None },
            max_output_tokens: 10,
            request_overhead_tokens: 512,
            media_ceiling_tokens: None,
        };
        let mut q = p.clone();
        assert_eq!(p.hash(), q.hash());
        assert_eq!(p.differs_from(&q), None);
        q.caps.rpm = Some(2);
        assert_eq!(p.differs_from(&q), Some("caps"));
        assert_ne!(p.hash(), q.hash());
        let mut q = p.clone();
        q.max_output_tokens = 2;
        assert_eq!(p.differs_from(&q), Some("token bounds"));
    }
}
