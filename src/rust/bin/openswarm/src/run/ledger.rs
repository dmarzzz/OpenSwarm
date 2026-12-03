//! Completion evidence from the development gateway after its process has stopped.
//!
//! The gateway owns the journal format and verifies its durable seal. Native composition uses
//! the registered gateway admin endpoint instead of this same-UID development adapter.

use std::path::Path;

use openswarm_gateway::{
    ledger::finalized,
    safeopen::{current_uid, Owner},
};
use openswarm_record::{
    ledger::{LedgerSource, LedgerSummary},
    RecordError,
};

pub(super) struct DevelopmentLedger;

fn incomplete(why: impl ToString) -> RecordError {
    RecordError::Incomplete { what: "ledger", why: why.to_string() }
}

impl LedgerSource for DevelopmentLedger {
    fn summary(&self, run: &Path) -> Result<LedgerSummary, RecordError> {
        let run_name = super::run_name(run);
        if run_name.is_empty() {
            return Err(incomplete("the run directory has no run name"));
        }
        let summary = finalized(run, Owner::RootOrUid(current_uid())).map_err(incomplete)?;
        if summary.run != run_name {
            return Err(incomplete("the sealed gateway journal belongs to a different run"));
        }
        let wire = summary.wire();
        Ok(LedgerSummary {
            complete: wire.complete,
            reconciled: wire.reconciled,
            calls: wire.calls,
            held_reservations: wire.held_reservations,
            unknown_settlements: wire.unknown_settlements,
            uncertain_settlements: wire.uncertain_settlements,
            budget_violations: wire.budget_violations,
            storage_failures: wire.storage_failures,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use openswarm_gateway::{Config, Faults, Gateway};

    use super::*;

    struct Run(PathBuf);

    impl Run {
        fn new() -> Self {
            Self(openswarm_gateway::testdir::new("completion"))
        }
    }

    impl Drop for Run {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn completion_requires_the_gateway_seal_and_reconciled_report() {
        let run = Run::new();
        let gateway = Gateway::open(
            Config::from_json(r#"{"mode":"mock"}"#).unwrap(),
            b"development-test-secret".to_vec(),
            &run.0,
            &super::super::run_name(&run.0),
            Faults::default(),
        )
        .unwrap();
        assert!(DevelopmentLedger.summary(&run.0).is_err(), "a live ledger has no closure");
        gateway.shutdown().await.unwrap();
        let summary = DevelopmentLedger.summary(&run.0).unwrap();
        assert_eq!(summary.calls, 0);
        assert_eq!(summary.refusal(), None);
        std::fs::write(run.0.join("spend.jsonl"), b"broken\n").unwrap();
        assert!(DevelopmentLedger.summary(&run.0).is_err(), "a corrupted report is never skipped");
    }

    #[tokio::test]
    async fn a_sealed_ledger_for_another_run_cannot_complete_this_run() {
        let run = Run::new();
        let gateway = Gateway::open(
            Config::from_json(r#"{"mode":"mock"}"#).unwrap(),
            b"development-test-secret".to_vec(),
            &run.0,
            "different-run",
            Faults::default(),
        )
        .unwrap();
        gateway.shutdown().await.unwrap();
        let error = DevelopmentLedger.summary(&run.0).unwrap_err();
        assert!(error.to_string().contains("different run"), "{error}");
    }

    #[test]
    fn an_unnamed_run_is_refused_before_opening_a_ledger() {
        let error = DevelopmentLedger.summary(Path::new("/")).unwrap_err();
        assert!(error.to_string().contains("no run name"), "{error}");
    }
}
