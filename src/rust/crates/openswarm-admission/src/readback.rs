//! Readback validation: what the helper reads after start and after stop, checked against the
//! admitted plan. An unknown value refuses; the planner never infers success from silence. The
//! checks take only the plan, so they are the same in the development and production profiles:
//! a missing primitive (no cgroup v2 controller, an absent or unwritable limit file, no
//! `/proc/<pid>/limits`) is a refusal everywhere.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    error::{AdmissionError, ReadbackField, Residue},
    pit::KernelTask,
    plan::{AdmittedPlan, CgroupLimits},
};

/// Which recipe a guest was started from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestRole {
    /// An agent guest.
    Agent,
    /// A live or replay world guest.
    World,
}

/// An observation that may be unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    /// Read back and absent.
    Absent,
    /// Read back and present.
    Present,
    /// Could not be read.
    Unknown,
}

/// `Seccomp:` from `/proc/<pid>/task/*/status`, the weakest state over every VMM thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Seccomp {
    /// `0`.
    Disabled,
    /// `1`.
    Strict,
    /// `2`: a filter is installed.
    Filter,
}

impl Seccomp {
    /// The stable name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Strict => "strict",
            Self::Filter => "filter",
        }
    }
}

/// The jail cgroup's files after start. `None` means the helper could not read the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CgroupReadback {
    /// `cgroup.controllers` of the jail's cgroup.
    pub controllers: Option<BTreeSet<String>>,
    /// The VMM's `/proc/<pid>/cgroup` line.
    pub path: Option<String>,
    /// `cpu.max`.
    pub cpu_max: Option<String>,
    /// `memory.max`.
    pub memory_max: Option<String>,
    /// `memory.swap.max`.
    pub memory_swap_max: Option<String>,
    /// `memory.oom.group`.
    pub memory_oom_group: Option<String>,
    /// `pids.max`.
    pub pids_max: Option<String>,
    /// `cgroup.procs`.
    pub procs: Option<Vec<u32>>,
}

/// The VMM after start: `vm.json`'s `machine-config`, `/proc/<pid>/limits` and seccomp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct VmmReadback {
    /// The VMM's pid.
    pub pid: u32,
    /// `vcpu_count`.
    pub vcpu_count: Option<u32>,
    /// `mem_size_mib`.
    pub mem_size_mib: Option<u64>,
    /// `smt`.
    pub smt: Option<bool>,
    /// `Max open files` hard limit from `/proc/<pid>/limits`.
    pub nofile: Option<u64>,
    /// The weakest `Seccomp:` state over every thread.
    pub seccomp: Option<Seccomp>,
}

/// The identified PIT helper after placement: the one new `kvm-pit/` kernel task
/// [`crate::attribute_pit`] returned, now read back from `/proc/<pid>/stat` and
/// `/proc/<pid>/cgroup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct PitReadback {
    /// Its pid.
    pub pid: u32,
    /// `starttime` from `/proc/<pid>/stat`; must match the identified task's.
    pub start_time: u64,
    /// Its `/proc/<pid>/cgroup` line; must be the jail's.
    pub cgroup: Option<String>,
}

/// Everything read back after start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct StartReadback {
    /// The cgroup.
    pub cgroup: CgroupReadback,
    /// The VMM.
    pub vmm: VmmReadback,
    /// The identified PIT helper, when the profile placed one.
    pub pit: Option<PitReadback>,
}

fn known<T>(value: Option<T>, field: ReadbackField) -> Result<T, AdmissionError> {
    value.ok_or(AdmissionError::ReadbackIncomplete { field })
}

fn same(field: ReadbackField, expected: String, actual: String) -> Result<(), AdmissionError> {
    if expected == actual {
        Ok(())
    } else {
        Err(AdmissionError::ReadbackMismatch { field, expected, actual })
    }
}

/// The limits the plan fixed for a role.
pub fn limits_for(plan: &AdmittedPlan, role: GuestRole) -> &CgroupLimits {
    match role {
        GuestRole::Agent => &plan.agent_limits,
        GuestRole::World => &plan.world_limits,
    }
}

fn pit_text(pid: u32, start_time: u64) -> String {
    format!("pid {pid} starttime {start_time}")
}

/// Validate a start readback against the admitted plan.
///
/// `jail_cgroup` is the exact `/proc/<pid>/cgroup` line the launcher expects for this guest
/// (`0::/firecracker/<jail id>`). `expected_pit` is the task [`crate::attribute_pit`] identified,
/// or `None` when the profile places no PIT helper. The required controllers must be enabled,
/// every limit text must equal the plan's `expected_readback`, the VMM must be in `jail_cgroup`,
/// `cgroup.procs` must be exactly `{vmm}` or exactly `{vmm, pit}` (no other pid, ever), the PIT
/// helper's pid and `starttime` must be the identified task's and it must be in `jail_cgroup`,
/// the VMM profile and `RLIMIT_NOFILE` must match, and a seccomp filter must be present when
/// the fd topology claims one. Any `None` is [`AdmissionError::ReadbackIncomplete`].
pub fn validate_start_readback(
    plan: &AdmittedPlan,
    role: GuestRole,
    jail_cgroup: &str,
    expected_pit: Option<&KernelTask>,
    rb: &StartReadback,
) -> Result<(), AdmissionError> {
    let expected = &limits_for(plan, role).expected_readback;
    let c = &rb.cgroup;
    let controllers = known(c.controllers.clone(), ReadbackField::Controllers)?;
    if let Some(missing) = expected.controllers.iter().find(|r| !controllers.contains(*r)) {
        return Err(AdmissionError::ReadbackMismatch {
            field: ReadbackField::Controllers,
            expected: format!("contains {missing}"),
            actual: controllers.into_iter().collect::<Vec<_>>().join(" "),
        });
    }
    same(
        ReadbackField::CpuMax,
        expected.cpu_max.clone(),
        known(c.cpu_max.clone(), ReadbackField::CpuMax)?,
    )?;
    same(
        ReadbackField::MemoryMax,
        expected.memory_max.clone(),
        known(c.memory_max.clone(), ReadbackField::MemoryMax)?,
    )?;
    same(
        ReadbackField::MemorySwapMax,
        expected.memory_swap_max.clone(),
        known(c.memory_swap_max.clone(), ReadbackField::MemorySwapMax)?,
    )?;
    same(
        ReadbackField::MemoryOomGroup,
        expected.memory_oom_group.clone(),
        known(c.memory_oom_group.clone(), ReadbackField::MemoryOomGroup)?,
    )?;
    same(
        ReadbackField::PidsMax,
        expected.pids_max.clone(),
        known(c.pids_max.clone(), ReadbackField::PidsMax)?,
    )?;
    if jail_cgroup == crate::pit::ROOT_CGROUP || !jail_cgroup.starts_with("0::/") {
        return Err(AdmissionError::ReadbackMismatch {
            field: ReadbackField::CgroupPath,
            expected: "a jail cgroup below the root".to_string(),
            actual: jail_cgroup.to_string(),
        });
    }
    same(
        ReadbackField::CgroupPath,
        jail_cgroup.to_string(),
        known(c.path.clone(), ReadbackField::CgroupPath)?,
    )?;

    // The jail holds exactly the VMM, plus exactly the identified PIT helper when one was placed.
    let mut members = vec![rb.vmm.pid];
    match (expected_pit, &rb.pit) {
        (Some(task), Some(pit)) => {
            if pit.pid == rb.vmm.pid || (pit.pid, pit.start_time) != (task.pid, task.start_time) {
                return Err(AdmissionError::ReadbackMismatch {
                    field: ReadbackField::PitHelper,
                    expected: pit_text(task.pid, task.start_time),
                    actual: pit_text(pit.pid, pit.start_time),
                });
            }
            same(
                ReadbackField::PitHelperCgroup,
                jail_cgroup.to_string(),
                known(pit.cgroup.clone(), ReadbackField::PitHelperCgroup)?,
            )?;
            members.push(pit.pid);
        }
        (Some(_), None) => {
            return Err(AdmissionError::ReadbackIncomplete { field: ReadbackField::PitHelper })
        }
        (None, Some(pit)) => {
            return Err(AdmissionError::ReadbackMismatch {
                field: ReadbackField::PitHelper,
                expected: "none".to_string(),
                actual: pit_text(pit.pid, pit.start_time),
            });
        }
        (None, None) => {}
    }
    members.sort_unstable();
    let mut procs = known(c.procs.clone(), ReadbackField::CgroupProcs)?;
    procs.sort_unstable();
    if procs != members {
        return Err(AdmissionError::ReadbackMismatch {
            field: ReadbackField::CgroupProcs,
            expected: format!("{members:?}"),
            actual: format!("{procs:?}"),
        });
    }

    let vcpus = known(rb.vmm.vcpu_count, ReadbackField::VcpuCount)?;
    same(ReadbackField::VcpuCount, expected.vcpu_count.to_string(), vcpus.to_string())?;
    let mib = known(rb.vmm.mem_size_mib, ReadbackField::MemSizeMib)?;
    same(ReadbackField::MemSizeMib, expected.mem_size_mib.to_string(), mib.to_string())?;
    let smt = known(rb.vmm.smt, ReadbackField::Smt)?;
    same(ReadbackField::Smt, expected.smt.to_string(), smt.to_string())?;
    let nofile = known(rb.vmm.nofile, ReadbackField::Nofile)?;
    same(ReadbackField::Nofile, expected.nofile.to_string(), nofile.to_string())?;
    if expected.seccomp_filter_required {
        let seccomp = known(rb.vmm.seccomp, ReadbackField::Seccomp)?;
        same(
            ReadbackField::Seccomp,
            Seccomp::Filter.name().to_string(),
            seccomp.name().to_string(),
        )?;
    }
    Ok(())
}

/// Everything read back after stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct StopReadback {
    /// The VMM process (reaped, `kill(pid, 0)` says no such process).
    pub vmm_process: Presence,
    /// Any process of the jail's uid.
    pub uid_processes: Presence,
    /// The jail's cgroup directory.
    pub cgroup_dir: Presence,
    /// The jail directory.
    pub jail_dir: Presence,
    /// The network namespace.
    pub netns: Presence,
    /// The uid claim.
    pub uid_claim: Presence,
    /// The identified PIT helper.
    pub pit_helper: Presence,
}

impl StopReadback {
    /// Everything absent.
    pub const CLEAN: Self = Self {
        vmm_process: Presence::Absent,
        uid_processes: Presence::Absent,
        cgroup_dir: Presence::Absent,
        jail_dir: Presence::Absent,
        netns: Presence::Absent,
        uid_claim: Presence::Absent,
        pit_helper: Presence::Absent,
    };
}

/// Every owned thing must be observed absent. `Present` is [`AdmissionError::StopResidue`];
/// `Unknown` is [`AdmissionError::ReadbackIncomplete`].
///
/// ```
/// use openswarm_admission::{
///     validate_stop_readback, AdmissionError, Presence, Residue, StopReadback,
/// };
///
/// assert!(validate_stop_readback(&StopReadback::CLEAN).is_ok());
/// let leak = StopReadback { pit_helper: Presence::Present, ..StopReadback::CLEAN };
/// assert_eq!(
///     validate_stop_readback(&leak).unwrap_err(),
///     AdmissionError::StopResidue { residue: Residue::PitHelper }
/// );
/// ```
pub fn validate_stop_readback(rb: &StopReadback) -> Result<(), AdmissionError> {
    let checks = [
        (rb.vmm_process, Residue::VmmProcess, ReadbackField::VmmProcess),
        (rb.uid_processes, Residue::UidProcesses, ReadbackField::UidProcesses),
        (rb.cgroup_dir, Residue::CgroupDir, ReadbackField::CgroupDir),
        (rb.jail_dir, Residue::JailDir, ReadbackField::JailDir),
        (rb.netns, Residue::Netns, ReadbackField::Netns),
        (rb.uid_claim, Residue::UidClaim, ReadbackField::UidClaim),
        (rb.pit_helper, Residue::PitHelper, ReadbackField::PitHelper),
    ];
    for (presence, residue, field) in checks {
        match presence {
            Presence::Absent => {}
            Presence::Present => return Err(AdmissionError::StopResidue { residue }),
            Presence::Unknown => return Err(AdmissionError::ReadbackIncomplete { field }),
        }
    }
    Ok(())
}
