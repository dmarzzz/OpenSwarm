//! Build [`HostFacts`] from the text of the kernel files, as provided by the caller.
//!
//! Nothing here opens a file. The helper reads `/proc` and `/sys` and passes the text; a text
//! that was not provided is a missing fact, a text that does not parse is an inconsistent fact.
//! Every text is bounded at 64 KiB.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    error::{AdmissionError, Fact},
    host::{
        AncestorLimits, CpuMax, HostFacts, HostProfile, Limit, MitigationMode, MitigationState,
        PhysicalAttestation, SiblingReservation, Smt, Topology,
    },
};

/// The most text accepted for one file.
pub const MAX_TEXT: usize = 64 << 10;

/// One ancestor cgroup's limit files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AncestorText<'a> {
    /// Its path (`/firecracker`).
    pub path: &'a str,
    /// `cpu.max`.
    pub cpu_max: Option<&'a str>,
    /// `memory.max`.
    pub memory_max: Option<&'a str>,
    /// `pids.max`.
    pub pids_max: Option<&'a str>,
}

/// The texts and the facts no kernel file carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcSources<'a> {
    /// `/proc/cpuinfo`.
    pub cpuinfo: Option<&'a str>,
    /// `/sys/devices/system/cpu/smt/control`.
    pub smt_control: Option<&'a str>,
    /// `/sys/devices/system/cpu/online`.
    pub online: Option<&'a str>,
    /// The guests' parent's `cpuset.cpus.effective`.
    pub cpuset_effective: Option<&'a str>,
    /// Every ancestor, root's child first.
    pub ancestors: Option<Vec<AncestorText<'a>>>,
    /// CPU promised to unrelated siblings.
    pub sibling_cpu_reservations: Option<Vec<SiblingReservation>>,
    /// `/proc/meminfo`.
    pub meminfo: Option<&'a str>,
    /// `statvfs` of the run root: free bytes.
    pub run_root_free_bytes: Option<u64>,
    /// `/proc/sys/fs/nr_open`.
    pub nr_open: Option<&'a str>,
    /// `/proc/sys/fs/file-max`.
    pub file_max: Option<&'a str>,
    /// `/proc/sys/kernel/pid_max`.
    pub pid_max: Option<&'a str>,
    /// `/proc/sys/kernel/threads-max`.
    pub threads_max: Option<&'a str>,
    /// `/proc/loadavg` (its fourth field is `running/total`).
    pub loadavg: Option<&'a str>,
    /// `/proc/sys/kernel/osrelease`.
    pub osrelease: Option<&'a str>,
    /// `/sys/devices/system/cpu/vulnerabilities/*`, by file name.
    pub vulnerabilities: Option<BTreeMap<String, String>>,
    /// Topology provenance (the operator's record).
    pub topology: Option<Topology>,
    /// The gate.
    pub mitigation_mode: Option<MitigationMode>,
    /// The operator's attestations.
    pub physical_attested: Option<BTreeSet<PhysicalAttestation>>,
}

fn bad(fact: Fact, detail: &str) -> AdmissionError {
    AdmissionError::InconsistentFact { fact, detail: detail.to_string() }
}

fn bounded(fact: Fact, text: Option<&str>) -> Result<Option<&str>, AdmissionError> {
    match text {
        Some(t) if t.len() > MAX_TEXT => Err(bad(fact, "text exceeds 64 KiB")),
        other => Ok(other),
    }
}

fn integer(fact: Fact, text: &str) -> Result<u64, AdmissionError> {
    text.trim().parse().map_err(|_| bad(fact, "not an unsigned integer"))
}

fn limit(fact: Fact, text: &str) -> Result<Limit, AdmissionError> {
    let t = text.trim();
    if t == "max" {
        Ok(Limit::Max)
    } else {
        integer(fact, t).map(Limit::Value)
    }
}

/// `max 100000` or `50000 100000`.
fn cpu_max(text: &str) -> Result<CpuMax, AdmissionError> {
    let mut words = text.split_whitespace();
    let (Some(q), Some(p), None) = (words.next(), words.next(), words.next()) else {
        return Err(bad(Fact::Ancestors, "cpu.max is not two words"));
    };
    Ok(CpuMax { quota: limit(Fact::Ancestors, q)?, period_us: integer(Fact::Ancestors, p)? })
}

/// A CPU list such as `0-31` or `0-3,8,10-11`: how many CPUs it names.
fn cpu_list(fact: Fact, text: &str) -> Result<u32, AdmissionError> {
    let mut count: u32 = 0;
    for part in text.trim().split(',').filter(|p| !p.is_empty()) {
        let n = match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (integer(fact, a)?, integer(fact, b)?);
                if b < a {
                    return Err(bad(fact, "descending CPU range"));
                }
                b - a + 1
            }
            None => {
                integer(fact, part)?;
                1
            }
        };
        count = u32::try_from(n)
            .ok()
            .and_then(|n| count.checked_add(n))
            .ok_or_else(|| bad(fact, "CPU list too long"))?;
    }
    if count == 0 {
        return Err(bad(fact, "empty CPU list"));
    }
    Ok(count)
}

/// Distinct `(physical id, core id)` pairs; `None` when the kernel shows no core topology.
fn physical_cores(text: &str) -> Result<Option<u32>, AdmissionError> {
    let mut cores = BTreeSet::new();
    let (mut physical, mut core) = (None, None);
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            if line.trim().is_empty() {
                if let (Some(p), Some(c)) = (physical.take(), core.take()) {
                    cores.insert((p, c));
                }
                physical = None;
                core = None;
            }
            continue;
        };
        match key.trim() {
            "physical id" => physical = Some(integer(Fact::PhysicalCores, value)?),
            "core id" => core = Some(integer(Fact::PhysicalCores, value)?),
            _ => {}
        }
    }
    if let (Some(p), Some(c)) = (physical, core) {
        cores.insert((p, c));
    }
    if cores.is_empty() {
        return Ok(None);
    }
    u32::try_from(cores.len()).map(Some).map_err(|_| bad(Fact::PhysicalCores, "too many cores"))
}

fn smt(text: &str) -> Result<Smt, AdmissionError> {
    match text.trim() {
        "on" => Ok(Smt::Enabled),
        "off" | "forceoff" => Ok(Smt::Disabled),
        "notsupported" | "notimplemented" => Ok(Smt::NotSupported),
        _ => Err(bad(Fact::Smt, "unknown smt/control value")),
    }
}

fn mem_total(text: &str) -> Result<Option<u64>, AdmissionError> {
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("MemTotal:") else { continue };
        let mut words = rest.split_whitespace();
        let (Some(value), Some("kB"), None) = (words.next(), words.next(), words.next()) else {
            return Err(bad(Fact::MemTotal, "MemTotal is not `<n> kB`"));
        };
        return integer(Fact::MemTotal, value)?
            .checked_mul(1024)
            .map(Some)
            .ok_or_else(|| bad(Fact::MemTotal, "MemTotal overflows bytes"));
    }
    Ok(None)
}

fn tasks_in_use(text: &str) -> Result<u64, AdmissionError> {
    let Some(field) = text.split_whitespace().nth(3) else {
        return Err(bad(Fact::TasksInUse, "loadavg has no fourth field"));
    };
    let Some((_, total)) = field.split_once('/') else {
        return Err(bad(Fact::TasksInUse, "loadavg fourth field is not running/total"));
    };
    integer(Fact::TasksInUse, total)
}

/// Parse every provided text into facts. Missing texts stay `None`.
pub fn parse_sources(s: &ProcSources<'_>) -> Result<HostFacts, AdmissionError> {
    let mut facts = HostFacts::default();
    if let Some(t) = bounded(Fact::PhysicalCores, s.cpuinfo)? {
        facts.physical_cores = physical_cores(t)?;
        facts.online_cpus = Some(cpu_count(t)?);
    }
    if let Some(t) = bounded(Fact::Smt, s.smt_control)? {
        facts.smt = Some(smt(t)?);
    }
    if let Some(t) = bounded(Fact::OnlineCpus, s.online)? {
        facts.online_cpus = Some(cpu_list(Fact::OnlineCpus, t)?);
    }
    if let Some(t) = bounded(Fact::CpusetEffectiveCpus, s.cpuset_effective)? {
        facts.cpuset_effective_cpus = Some(cpu_list(Fact::CpusetEffectiveCpus, t)?);
    }
    if let Some(ancestors) = &s.ancestors {
        let mut parsed = Vec::with_capacity(ancestors.len());
        for a in ancestors {
            let (Some(c), Some(m), Some(p)) = (
                bounded(Fact::Ancestors, a.cpu_max)?,
                bounded(Fact::Ancestors, a.memory_max)?,
                bounded(Fact::Ancestors, a.pids_max)?,
            ) else {
                return Err(AdmissionError::MissingFact { fact: Fact::Ancestors });
            };
            parsed.push(AncestorLimits {
                path: a.path.to_string(),
                cpu_max: cpu_max(c)?,
                memory_max: limit(Fact::Ancestors, m)?,
                pids_max: limit(Fact::Ancestors, p)?,
            });
        }
        facts.ancestors = Some(parsed);
    }
    facts.sibling_cpu_reservations = s.sibling_cpu_reservations.clone();
    if let Some(t) = bounded(Fact::MemTotal, s.meminfo)? {
        facts.mem_total_bytes = mem_total(t)?;
    }
    facts.run_root_free_bytes = s.run_root_free_bytes;
    if let Some(t) = bounded(Fact::NrOpen, s.nr_open)? {
        facts.nr_open = Some(integer(Fact::NrOpen, t)?);
    }
    if let Some(t) = bounded(Fact::FileMax, s.file_max)? {
        facts.file_max = Some(integer(Fact::FileMax, t)?);
    }
    if let Some(t) = bounded(Fact::PidMax, s.pid_max)? {
        facts.pid_max = Some(integer(Fact::PidMax, t)?);
    }
    if let Some(t) = bounded(Fact::ThreadsMax, s.threads_max)? {
        facts.threads_max = Some(integer(Fact::ThreadsMax, t)?);
    }
    if let Some(t) = bounded(Fact::TasksInUse, s.loadavg)? {
        facts.tasks_in_use = Some(tasks_in_use(t)?);
    }
    if let Some(t) = bounded(Fact::KernelRelease, s.osrelease)? {
        facts.kernel_release = Some(t.trim().to_string());
    }
    facts.topology = s.topology;
    if let (Some(mode), Some(vulnerabilities), Some(attested)) =
        (s.mitigation_mode, &s.vulnerabilities, &s.physical_attested)
    {
        facts.mitigation = Some(MitigationState {
            mode,
            kernel_vulnerabilities: vulnerabilities.clone(),
            physical_attested: attested.clone(),
        });
    }
    Ok(facts)
}

/// `processor` lines in `/proc/cpuinfo`; overridden by `/sys/devices/system/cpu/online` when
/// provided.
fn cpu_count(text: &str) -> Result<u32, AdmissionError> {
    let n = text
        .lines()
        .filter(|l| l.split_once(':').is_some_and(|(k, _)| k.trim() == "processor"))
        .count();
    u32::try_from(n).map_err(|_| bad(Fact::OnlineCpus, "too many processors"))
}

impl HostProfile {
    /// Parse the provided texts and verify them. Nothing is read from the live system.
    ///
    /// ```
    /// use std::collections::{BTreeMap, BTreeSet};
    ///
    /// use openswarm_admission::{
    ///     proc::{AncestorText, ProcSources},
    ///     AdmissionError, Fact, HostProfile, MitigationMode, Topology,
    /// };
    ///
    /// let cpuinfo = "processor\t: 0\nphysical id\t: 0\ncore id\t: 0\n\n\
    ///                processor\t: 1\nphysical id\t: 0\ncore id\t: 0\n\n";
    /// let sources = ProcSources {
    ///     cpuinfo: Some(cpuinfo),
    ///     smt_control: Some("on\n"),
    ///     online: Some("0-1\n"),
    ///     cpuset_effective: Some("0-1\n"),
    ///     ancestors: Some(vec![AncestorText {
    ///         path: "/firecracker",
    ///         cpu_max: Some("max 100000\n"),
    ///         memory_max: Some("max\n"),
    ///         pids_max: Some("max\n"),
    ///     }]),
    ///     sibling_cpu_reservations: Some(vec![]),
    ///     meminfo: Some("MemTotal:       16384000 kB\nMemFree:  1 kB\n"),
    ///     run_root_free_bytes: Some(1 << 30),
    ///     nr_open: Some("1048576\n"),
    ///     file_max: Some("8388608\n"),
    ///     pid_max: Some("4194304\n"),
    ///     threads_max: Some("100000\n"),
    ///     loadavg: Some("0.10 0.20 0.30 2/1200 4242\n"),
    ///     osrelease: Some("6.8.0-142-generic\n"),
    ///     vulnerabilities: Some(BTreeMap::from([("spectre_v2".into(), "Mitigation: x".into())])),
    ///     topology: Some(Topology::GuestVisible),
    ///     mitigation_mode: Some(MitigationMode::Development),
    ///     physical_attested: Some(BTreeSet::new()),
    /// };
    /// let host = HostProfile::from_proc(&sources).unwrap();
    /// assert_eq!((host.physical_cores, host.online_cpus, host.tasks_in_use), (1, 2, 1200));
    /// assert_eq!(host.mem_total_bytes, 16384000 * 1024);
    ///
    /// let missing = ProcSources { meminfo: None, ..sources };
    /// assert_eq!(
    ///     HostProfile::from_proc(&missing).unwrap_err(),
    ///     AdmissionError::MissingFact { fact: Fact::MemTotal }
    /// );
    /// ```
    pub fn from_proc(sources: &ProcSources<'_>) -> Result<Self, AdmissionError> {
        Self::from_facts(parse_sources(sources)?)
    }
}
