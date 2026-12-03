//! Fixed, optional provider startup progress. No callbacks, queues, tasks or I/O.
//!
//! These process-local `Instant` intervals are diagnostics, not aligned CLOCK_MONOTONIC
//! timestamps or cleanup authority. A caller retains the value across a failed/dropped future.
//! Unentered stages are absent; an interrupted stage is explicitly incomplete.

use std::time::{Duration, Instant};

/// Provider stages. Restore has one opaque tail; detailed restore/template coverage is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Stage {
    /// Local validation and host/artifact preparation before the provider semaphore.
    Preflight,
    /// Actual provider semaphore acquisition only.
    PermitWait,
    /// Claim identity and construct the owned sandbox.
    Claim,
    /// Create the network namespace.
    Namespace,
    /// Create the jail and verify/bind artifacts.
    Assets,
    /// Configuration, relay and command preparation (includes restore staging when applicable).
    ConfigRelay,
    /// Host-wide PIT lock acquisition, including path/file validation and lock waiting.
    PitAcquire,
    /// PIT baseline, jailer spawn and child/task ownership.
    Spawn,
    /// Cold/template VMM confinement readback.
    Verify,
    /// Restore API wait/load/resume/readback/bind; intentionally not split into cold stages.
    Restore,
    /// Failure teardown, separate from the first failed stage.
    Cleanup,
}

/// One host-observed interval relative to a caller-supplied, same-process origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interval {
    /// Interval start offset.
    pub offset: Duration,
    /// Elapsed time, including a partial failing stage.
    pub elapsed: Duration,
    /// The stage returned successfully. False also represents a dropped/in-flight stage.
    pub complete: bool,
}

/// Provider path actually entered. Template preparation outside START is not observed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// Cold boot stage hooks.
    Cold,
    /// Common stages and opaque restore tail only.
    RestorePartial,
    /// Common template launch stages only, not template creation/sealing as a whole.
    TemplatePartial,
}

/// Diagnostic teardown disposition, never independent reclamation proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cleanup {
    /// Teardown was not entered in this observed call.
    NotEntered,
    /// Teardown was entered; no terminal result was observed.
    Incomplete,
    /// Teardown returned its successful readback.
    ReturnedComplete,
    /// Teardown returned an error or an incomplete readback.
    Failed,
}

/// Fixed-size snapshot. All intervals share the origin passed to [`Progress::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    /// None means this provider's observed API was not entered.
    pub coverage: Option<Coverage>,
    /// Failure cleanup, independent of the startup result.
    pub cleanup: Cleanup,
    stages: [Option<Interval>; 11],
}

impl Snapshot {
    /// An entered stage, including its partial interval on failure or cancellation.
    pub fn interval(&self, stage: Stage) -> Option<Interval> {
        self.stages[stage as usize]
    }
}

/// Caller-owned fixed progress; no cloneable producer or mutable external callback.
/// A value belongs to exactly one provider attempt. Reuse is not supported.
pub struct Progress {
    origin: Instant,
    active: Option<(Stage, Instant)>,
    snapshot: Snapshot,
}

impl Progress {
    /// Create dormant progress with an existing same-process origin no later than this call.
    pub fn new(origin: Instant) -> Self {
        Self {
            origin,
            active: None,
            snapshot: Snapshot { coverage: None, cleanup: Cleanup::NotEntered, stages: [None; 11] },
        }
    }

    /// Snapshot without completing an active stage. Missing stages are never zero-filled.
    pub fn snapshot(&self) -> Snapshot {
        let mut snapshot = self.snapshot;
        if let Some((stage, start)) = self.active {
            snapshot.stages[stage as usize] = Some(Interval {
                offset: start.duration_since(self.origin),
                elapsed: start.elapsed(),
                complete: false,
            });
        }
        snapshot
    }

    pub(crate) fn enter(&mut self, stage: Stage) {
        self.end(true);
        self.active = Some((stage, Instant::now()));
    }

    pub(crate) fn end(&mut self, complete: bool) {
        if let Some((stage, start)) = self.active.take() {
            self.snapshot.stages[stage as usize] = Some(Interval {
                offset: start.duration_since(self.origin),
                elapsed: start.elapsed(),
                complete,
            });
        }
    }

    pub(crate) fn coverage(&mut self, coverage: Coverage) {
        self.snapshot.coverage = Some(coverage);
    }

    pub(crate) fn cleanup(&mut self, result: Cleanup) {
        self.snapshot.cleanup = result;
    }
}

pub(crate) fn enter(progress: &mut Option<&mut Progress>, stage: Stage) {
    if let Some(progress) = progress {
        progress.enter(stage);
    }
}

/// Production-used exact semaphore boundary; dropping this wait retains partial progress.
pub(crate) async fn permit<'a>(
    semaphore: &'a tokio::sync::Semaphore,
    progress: &mut Option<&mut Progress>,
) -> Result<tokio::sync::SemaphorePermit<'a>, tokio::sync::AcquireError> {
    enter(progress, Stage::PermitWait);
    let result = semaphore.acquire().await;
    if let Some(progress) = progress {
        progress.end(result.is_ok());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn real_permit_wait_retains_partial_and_failed_acquisition() {
        let semaphore = tokio::sync::Semaphore::new(0);
        let mut progress = Progress::new(Instant::now());
        {
            let mut observed = Some(&mut progress);
            let waiting = permit(&semaphore, &mut observed);
            tokio::pin!(waiting);
            tokio::select! {
                biased;
                _ = &mut waiting => panic!("zero permits admitted"),
                _ = tokio::task::yield_now() => {}
            }
        }
        let partial = progress.snapshot().interval(Stage::PermitWait).unwrap();
        assert!(!partial.complete);
        assert!(progress.snapshot().interval(Stage::Claim).is_none());
        let mut failed = Progress::new(Instant::now());
        semaphore.close();
        assert!(permit(&semaphore, &mut Some(&mut failed)).await.is_err());
        assert!(!failed.snapshot().interval(Stage::PermitWait).unwrap().complete);
    }

    #[tokio::test]
    async fn successful_permit_and_failure_cleanup_do_not_overwrite_first_stage() {
        let semaphore = tokio::sync::Semaphore::new(1);
        let mut progress = Progress::new(Instant::now());
        let permit = permit(&semaphore, &mut Some(&mut progress)).await.unwrap();
        assert!(progress.snapshot().interval(Stage::PermitWait).unwrap().complete);
        drop(permit);
        progress.enter(Stage::Claim);
        progress.end(false);
        progress.enter(Stage::Cleanup);
        progress.cleanup(Cleanup::Incomplete);
        let snapshot = progress.snapshot();
        assert!(!snapshot.interval(Stage::Claim).unwrap().complete);
        assert!(!snapshot.interval(Stage::Cleanup).unwrap().complete);
        progress.end(true);
        progress.cleanup(Cleanup::ReturnedComplete);
        assert!(!progress.snapshot().interval(Stage::Claim).unwrap().complete);
    }
}
