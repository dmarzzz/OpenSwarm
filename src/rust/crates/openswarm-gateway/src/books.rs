//! The books: per-agent request and token counts, outstanding calls, and rpm/tpm windows. A
//! projection of the journal (docs/RUST_ACCOUNTING.md): the ledger actor applies records to it,
//! nothing else writes it, and every number here can be rebuilt from `ledger.jsonl`. No `f64` lives
//! here.

use std::collections::{BTreeMap, VecDeque};

use serde_json::{json, Value};

/// A minute, in milliseconds of wall clock.
pub const WINDOW_MS: i64 = 60_000;

/// Why a call was refused before it was reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Rpm,
    Tpm,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Refusal::Rpm => "rpm_exceeded",
            Refusal::Tpm => "tpm_exceeded",
        }
    }
}

/// The rate limits the books enforce. `None` is no limit. Money is never one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    pub rpm: Option<u32>,
    pub tpm: Option<u64>,
}

#[derive(Debug, Default, Clone)]
pub struct AgentBook {
    pub calls: u64,
    pub open: u64,
    pub refused: u64,
    /// Settled calls the provider failed before reporting usage (`upstream_error`). Each is also
    /// one of `calls` and keeps its place in the rpm window, at zero tokens.
    pub failed: u64,
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    /// Admitted calls in the last minute: (at_ms, call, tokens: reserved until settled, then
    /// actual).
    window: VecDeque<(i64, u64, u64)>,
}

impl AgentBook {
    fn prune(&mut self, now_ms: i64) {
        while let Some(&(t, _, _)) = self.window.front() {
            if now_ms.saturating_sub(t) >= WINDOW_MS {
                self.window.pop_front();
            } else {
                break;
            }
        }
    }
}

/// Every balance of a run.
#[derive(Debug, Clone)]
pub struct Books {
    limits: Limits,
    agents: BTreeMap<String, AgentBook>,
    calls: u64,
    open: u64,
}

impl Books {
    pub fn new(limits: Limits) -> Books {
        Books { limits, agents: BTreeMap::new(), calls: 0, open: 0 }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Would a reservation of `tokens` for `agent` pass the rate limits? Prunes the agent's window.
    pub fn check(&mut self, agent: &str, tokens: u64, now_ms: i64) -> Result<(), Refusal> {
        let limits = self.limits;
        let book = self.agents.entry(agent.to_string()).or_default();
        book.prune(now_ms);
        if limits.rpm.is_some_and(|rpm| book.window.len() as u64 >= u64::from(rpm)) {
            Err(Refusal::Rpm)
        } else if limits.tpm.is_some_and(|tpm| {
            book.window.iter().map(|w| w.2).fold(0u64, u64::saturating_add).saturating_add(tokens) >
                tpm
        }) {
            Err(Refusal::Tpm)
        } else {
            Ok(())
        }
    }

    /// Apply a `reserve` record: the hold and the window entry.
    pub fn hold(&mut self, agent: &str, call: u64, tokens: u64, at_ms: i64) {
        let book = self.agents.entry(agent.to_string()).or_default();
        book.open += 1;
        book.window.push_back((at_ms, call, tokens));
        self.open += 1;
    }

    /// Undo a hold that was never made durable (a failed batch).
    pub fn revert_hold(&mut self, agent: &str, call: u64) {
        if let Some(book) = self.agents.get_mut(agent) {
            book.open = book.open.saturating_sub(1);
            book.window.retain(|w| w.1 != call);
        }
        self.open = self.open.saturating_sub(1);
    }

    /// Apply a `settle` record: release the outstanding call and record its token counts.
    pub fn settle(&mut self, agent: &str, call: u64, input: u64, output: u64, cached: u64) {
        self.calls += 1;
        self.open = self.open.saturating_sub(1);
        let book = self.agents.entry(agent.to_string()).or_default();
        book.calls += 1;
        book.open = book.open.saturating_sub(1);
        book.input = book.input.saturating_add(input);
        book.output = book.output.saturating_add(output);
        book.cached = book.cached.saturating_add(cached);
        if let Some(w) = book.window.iter_mut().find(|w| w.1 == call) {
            w.2 = input.saturating_add(output);
        }
    }

    /// Count a settled call as failed by the provider (applied after its `settle`).
    pub fn note_failed(&mut self, agent: &str) {
        self.agents.entry(agent.to_string()).or_default().failed += 1;
    }

    /// Undo a settle that never became durable: the outstanding call returns, the token counts
    /// (and a failed call's count) are removed.
    pub fn unsettle(&mut self, agent: &str, input: u64, output: u64, cached: u64, failed: bool) {
        self.calls = self.calls.saturating_sub(1);
        self.open += 1;
        let book = self.agents.entry(agent.to_string()).or_default();
        book.calls = book.calls.saturating_sub(1);
        if failed {
            book.failed = book.failed.saturating_sub(1);
        }
        book.open += 1;
        book.input = book.input.saturating_sub(input);
        book.output = book.output.saturating_sub(output);
        book.cached = book.cached.saturating_sub(cached);
    }

    /// Count a refusal that happened before reservation (auth, size, model, caps). Not journaled.
    pub fn note_refused(&mut self, agent: &str) {
        self.agents.entry(agent.to_string()).or_default().refused += 1;
    }

    pub fn calls(&self) -> u64 {
        self.calls
    }
    pub fn open(&self) -> u64 {
        self.open
    }
    pub fn agents(&self) -> &BTreeMap<String, AgentBook> {
        &self.agents
    }

    /// Per-agent request and token totals for `/status` and the development `/spend`.
    pub fn totals(&self) -> Value {
        let agents: serde_json::Map<String, Value> = self
            .agents
            .iter()
            .map(|(a, b)| {
                (
                    a.clone(),
                    json!({
                        "calls": b.calls, "open": b.open, "refused": b.refused, "failed": b.failed,
                        "input_tokens": b.input, "output_tokens": b.output, "cached_tokens": b.cached,
                    }),
                )
            })
            .collect();
        json!({
            "calls": self.calls, "open": self.open, "agents": agents,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(rpm: Option<u32>, tpm: Option<u64>) -> Limits {
        Limits { rpm, tpm }
    }

    #[test]
    fn rpm_and_tpm_windows_slide_on_wall_clock() {
        let mut b = Books::new(limits(Some(2), Some(100)));
        b.hold("a", 1, 60, 0);
        assert_eq!(b.check("a", 60, 0).unwrap_err(), Refusal::Tpm);
        b.settle("a", 1, 10, 10, 0);
        b.hold("a", 2, 60, 0);
        assert_eq!(b.check("a", 1, 0).unwrap_err(), Refusal::Rpm);
        assert!(b.check("a", 1, WINDOW_MS).is_ok());
        assert_eq!(b.open(), 1);
        b.revert_hold("a", 2);
        assert_eq!(b.open(), 0);
        assert!(b.check("a", 1, 0).is_ok(), "the reverted hold left the window");
    }
}
