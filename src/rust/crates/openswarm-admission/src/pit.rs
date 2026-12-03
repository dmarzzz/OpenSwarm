//! PIT helper attribution: exactly one new root-cgroup `kvm-pit/` kernel thread, or refuse.
//!
//! Ports `_unique_new` and the root-cgroup check of the legacy `timer_primitives.py` and
//! `timer_accounting.py`. The only value that can instruct a cgroup move is a returned
//! [`PitPlacement`]; on every refusal there is none, so nothing is moved.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::error::AdmissionError;

/// The root cgroup as `/proc/<pid>/cgroup` shows it.
pub const ROOT_CGROUP: &str = "0::/";
/// The kernel's PIT worker name prefix.
pub const PIT_NAME_PREFIX: &str = "kvm-pit/";

/// A kernel task as observed in `/proc`. Identity is pid plus start time: a reused pid is a
/// different task.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct KernelTask {
    /// Its pid.
    pub pid: u32,
    /// `starttime` from `/proc/<pid>/stat`.
    pub start_time: u64,
    /// Its `comm`.
    pub name: String,
    /// Its `/proc/<pid>/cgroup` line.
    pub cgroup: String,
    /// `PF_KTHREAD` set.
    pub kernel_thread: bool,
}

/// The one task to place in the guest's cgroup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PitPlacement {
    /// The task.
    pub task: KernelTask,
}

/// Exactly one new root-cgroup `kvm-pit/` kernel thread between the snapshots.
///
/// ```
/// use std::collections::BTreeSet;
///
/// use openswarm_admission::{attribute_pit, AdmissionError, KernelTask};
///
/// let task = |pid| KernelTask {
///     pid,
///     start_time: 100,
///     name: "kvm-pit/1".into(),
///     cgroup: "0::/".into(),
///     kernel_thread: true,
/// };
/// let before = BTreeSet::from([task(10)]);
/// let one = BTreeSet::from([task(10), task(11)]);
/// let two = BTreeSet::from([task(10), task(11), task(12)]);
///
/// assert_eq!(attribute_pit(&before, &one).unwrap().task.pid, 11);
/// assert_eq!(
///     attribute_pit(&before, &two).unwrap_err(),
///     AdmissionError::PitAmbiguous { candidates: 2 }
/// );
/// assert_eq!(attribute_pit(&before, &before).unwrap_err(), AdmissionError::PitMissing);
/// ```
pub fn attribute_pit(
    before: &BTreeSet<KernelTask>,
    after: &BTreeSet<KernelTask>,
) -> Result<PitPlacement, AdmissionError> {
    let mut candidates = after.difference(before);
    let Some(task) = candidates.next() else { return Err(AdmissionError::PitMissing) };
    let rest = candidates.count();
    if rest > 0 {
        return Err(AdmissionError::PitAmbiguous { candidates: rest + 1 });
    }
    if !task.kernel_thread || !task.name.starts_with(PIT_NAME_PREFIX) || task.cgroup != ROOT_CGROUP
    {
        return Err(AdmissionError::PitNotRootKernelTask { pid: task.pid });
    }
    Ok(PitPlacement { task: task.clone() })
}
