//! The gateway's ledger, as a run's completion needs it: the typed seam between this crate and the
//! gateway (C3), which owns `ledger::verify`, its `Summary` and the on-disk schema. Nothing here
//! reads a ledger file or assumes field names: the gateway crate implements [`LedgerSource`] (or
//! serialises a [`LedgerSummary`]) and the Witness obtains the finalisation from the gateway's
//! admin endpoint or a file grant, never from controller-supplied JSON. A run whose spec disables
//! model access (no gateway, every agent scripted) needs no ledger and records that as
//! evidence (`mode: no-model-calls`, `calls: 0`, checked against `spend.jsonl`); any configured
//! gateway, `mock` included, must reconcile or the run does not complete.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{error::RecordError, files};

/// What the gateway's `ledger::verify` answers at its stop. Field names and types are what this
/// reader needs; C3 matches them (ADR `src/docs/RUST_RECORDING.md` §7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LedgerSummary {
    /// Every admitted call settled (no reservation in flight) and the books closed.
    pub complete: bool,
    /// Every settled call has known usage: no unknown and no uncertain settlement.
    pub reconciled: bool,
    /// Model calls admitted.
    pub calls: u64,
    /// Reservations still held at the stop (must be 0).
    pub held_reservations: u64,
    /// Settlements with unknown provider usage, each charged at its reservation (reported).
    pub unknown_settlements: u64,
    /// Calls with an uncertain outcome after interruption (must be 0).
    pub uncertain_settlements: u64,
    /// Legacy compatibility counter; no monetary caps exist (must be 0).
    pub budget_violations: u64,
    /// Usage-log writes or fsyncs that failed (must be 0).
    pub storage_failures: u64,
}

impl LedgerSummary {
    /// Why this summary does not let a run complete, if it does not.
    pub fn refusal(&self) -> Option<String> {
        let mut bad = Vec::new();
        if !self.complete {
            bad.push("not complete".to_string());
        }
        // Unknown settlements are reported, not refused: each was charged at its reservation.
        // `reconciled` must agree with them.
        if self.reconciled != (self.unknown_settlements == 0) {
            bad.push("reconciled disagrees with unknownSettlements".to_string());
        }
        for (k, v) in [
            ("heldReservations", self.held_reservations),
            ("uncertainSettlements", self.uncertain_settlements),
            ("budgetViolations", self.budget_violations),
            ("storageFailures", self.storage_failures),
        ] {
            if v != 0 {
                bad.push(format!("{k} = {v}"));
            }
        }
        if bad.is_empty() {
            None
        } else {
            Some(bad.join(", "))
        }
    }
}

/// Where a run's ledger summary comes from: the gateway crate implements this over its admin
/// endpoint or file grant.
pub trait LedgerSource {
    /// The gateway's final summary for `run`, or why it cannot be had.
    fn summary(&self, run: &Path) -> Result<LedgerSummary, RecordError>;
}

/// Whether the frozen spec gave the run model access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAccess {
    /// No gateway in the spec and every agent scripted: no model call can have happened.
    Disabled,
    /// A gateway was configured (`mock` included): its ledger must reconcile.
    Configured,
}

/// The gateway's reconciliation, as the manifest records it, and whether it lets the run complete.
#[derive(Debug)]
pub struct Ledger {
    /// The `ledger` block of the manifest.
    pub block: Value,
    /// `Ok` when every requirement is met; the refusal otherwise.
    pub verdict: Result<(), RecordError>,
}

fn incomplete(why: impl Into<String>) -> RecordError {
    RecordError::Incomplete { what: "ledger", why: why.into() }
}

/// The ledger for `run`. With model access disabled, the evidence is `spend.jsonl` holding no call
/// (a missing file counts as none). With a gateway configured, `source` must answer a summary that
/// completes and reconciles; no source wired is a failure, never a fallback.
pub fn ledger(run: &Path, access: ModelAccess, source: Option<&dyn LedgerSource>) -> Ledger {
    match access {
        ModelAccess::Disabled => {
            let spend = run.join(files::SPEND);
            let calls = if crate::safe::exists(&spend) {
                let mut budget = crate::safe::Budget::new(crate::safe::MAX_EVIDENCE_BYTES);
                match crate::safe::read(&spend, crate::safe::MAX_EVIDENCE_BYTES, &mut budget) {
                    Ok(raw) => {
                        match crate::strict::lines(files::SPEND, &raw, crate::replay::INPUT_LIMIT) {
                            Ok(lines) => lines.len() as u64,
                            Err(e) => {
                                return Ledger {
                                    block: json!({"mode": "no-model-calls", "reconciled": false}),
                                    verdict: Err(e),
                                };
                            }
                        }
                    }
                    Err(e) => {
                        return Ledger {
                            block: json!({"mode": "no-model-calls", "reconciled": false}),
                            verdict: Err(e),
                        };
                    }
                }
            } else {
                0
            };
            let block = json!({"mode": "no-model-calls", "calls": calls, "reconciled": calls == 0});
            let verdict = if calls == 0 {
                Ok(())
            } else {
                Err(incomplete(format!(
                    "{calls} model calls recorded in spend.jsonl, but the spec gave no model access"
                )))
            };
            Ledger { block, verdict }
        }
        ModelAccess::Configured => {
            let Some(source) = source else {
                return Ledger {
                    block: json!({"mode": "gateway", "status": "not reported", "reconciled": false}),
                    verdict: Err(incomplete(
                        "not reported: no ledger source is wired to the gateway (C3)",
                    )),
                };
            };
            match source.summary(run) {
                Ok(s) => {
                    let mut block = json!(s);
                    block["mode"] = json!("gateway");
                    match s.refusal() {
                        None => Ledger { block, verdict: Ok(()) },
                        Some(why) => Ledger { block, verdict: Err(incomplete(why)) },
                    }
                }
                Err(e) => Ledger {
                    block: json!({"mode": "gateway", "status": "unreadable", "reconciled": false}),
                    verdict: Err(e),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Result<LedgerSummary, String>);

    impl LedgerSource for Fixed {
        fn summary(&self, _: &Path) -> Result<LedgerSummary, RecordError> {
            self.0.clone().map_err(|why| RecordError::Incomplete { what: "ledger", why })
        }
    }

    fn clean() -> LedgerSummary {
        LedgerSummary {
            complete: true,
            reconciled: true,
            calls: 3,
            held_reservations: 0,
            unknown_settlements: 0,
            uncertain_settlements: 0,
            budget_violations: 0,
            storage_failures: 0,
        }
    }

    #[test]
    fn disabled_model_access_is_evidence_not_a_fallback() {
        let d = std::env::temp_dir().join(format!("osr-ledger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let l = ledger(&d, ModelAccess::Disabled, None);
        assert!(l.verdict.is_ok());
        assert_eq!(l.block, json!({"mode": "no-model-calls", "calls": 0, "reconciled": true}));
        std::fs::write(d.join("spend.jsonl"), "{\"usd\":0.1}\n{\"usd\":0.2}\n").unwrap();
        let l = ledger(&d, ModelAccess::Disabled, None);
        assert_eq!(l.block["calls"], 2);
        assert!(l.verdict.unwrap_err().to_string().contains("2 model calls recorded"));
        // A torn nonempty tail is missing evidence, not zero model calls.
        std::fs::write(d.join("spend.jsonl"), "{\"usd\":0.1}").unwrap();
        let l = ledger(&d, ModelAccess::Disabled, None);
        assert!(l.verdict.unwrap_err().to_string().contains("truncated"));
        assert_eq!(l.block["reconciled"], false);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_configured_gateway_needs_a_complete_reconciled_summary() {
        let d = Path::new("/nonexistent-run");
        let l = ledger(d, ModelAccess::Configured, None);
        assert!(
            matches!(&l.verdict, Err(RecordError::Incomplete { what: "ledger", .. })),
            "{:?}",
            l.verdict
        );
        assert_eq!(l.block["status"], "not reported");
        let l = ledger(d, ModelAccess::Configured, Some(&Fixed(Ok(clean()))));
        assert!(l.verdict.is_ok(), "{:?}", l.verdict);
        assert_eq!(
            (l.block["mode"].as_str(), l.block["calls"].as_u64()),
            (Some("gateway"), Some(3))
        );
        let mut s = clean();
        s.held_reservations = 1;
        s.complete = false;
        let l = ledger(d, ModelAccess::Configured, Some(&Fixed(Ok(s))));
        let why = l.verdict.unwrap_err().to_string();
        assert!(why.contains("not complete") && why.contains("heldReservations = 1"), "{why}");
        let l = ledger(
            d,
            ModelAccess::Configured,
            Some(&Fixed(Err("admin endpoint unreachable".into()))),
        );
        assert_eq!(l.block["status"], "unreadable");
        assert!(l.verdict.unwrap_err().to_string().contains("unreachable"));
        // the schema is exact: an unknown field or a missing one is not a summary
        assert!(serde_json::from_value::<LedgerSummary>(json!({"complete": true})).is_err());
        let mut v = json!(clean());
        v["extra"] = json!(1);
        assert!(serde_json::from_value::<LedgerSummary>(v).is_err());
    }
}
