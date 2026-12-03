//! Root readbacks retained before lifecycle START success.

use anyhow::{bail, Result};
use openswarm_admission::{KernelTask, StartReadback};
use serde::{Deserialize, Serialize};

/// Receipt sizing uses at most 256 threads, each with fixed numeric fields.
pub const MAX_THREADS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadReadback {
    pub tid: u32,
    pub uids: [u32; 4],
    pub gids: [u32; 4],
    pub effective_capabilities: u64,
    pub seccomp: u8,
    pub seccomp_filters: u32,
}

/// Full independent observations; the coordinator receives only its bound digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupReadback {
    pub protocol: String,
    pub admitted: StartReadback,
    pub jailed_uid: u32,
    pub threads: Vec<ThreadReadback>,
    pub root_device: u64,
    pub root_inode: u64,
    pub network_namespace_device: u64,
    pub network_namespace_inode: u64,
    pub mount_namespace_inode: u64,
    pub pit: KernelTask,
    pub placement_pin_closed: bool,
    pub no_network_device: bool,
    pub readonly_root_bytes: u64,
    pub console_cap_bytes: u64,
}

impl StartupReadback {
    /// Bounded structural evidence; the C8 validator separately checks its exact admitted values.
    pub fn validate_shape(&self) -> Result<()> {
        if self.protocol != "openswarm.lifecycle.startup.v1" ||
            self.threads.is_empty() ||
            self.threads.len() > MAX_THREADS ||
            !self.placement_pin_closed ||
            !self.no_network_device ||
            self.pit.name.len() > 64 ||
            self.pit.cgroup.len() > 128
        {
            bail!("incomplete or excessive startup evidence");
        }
        let cgroup = &self.admitted.cgroup;
        for text in [
            &cgroup.path,
            &cgroup.cpu_max,
            &cgroup.memory_max,
            &cgroup.memory_swap_max,
            &cgroup.memory_oom_group,
            &cgroup.pids_max,
        ] {
            if text.as_ref().is_none_or(|text| text.len() > 128) {
                bail!("missing or excessive cgroup readback text");
            }
        }
        if cgroup.procs.as_ref().is_none_or(|procs| procs.len() > 2) ||
            cgroup.controllers.as_ref().is_none_or(|controllers| {
                controllers.len() > 16 || controllers.iter().any(|controller| controller.len() > 32)
            })
        {
            bail!("excessive or missing cgroup member/controller evidence");
        }
        if self.admitted.pit.as_ref().is_none_or(|pit| {
            pit.pid != self.pit.pid ||
                pit.start_time != self.pit.start_time ||
                pit.cgroup.as_ref() != Some(&self.pit.cgroup)
        }) {
            bail!("PIT evidence identity mismatch");
        }
        if self.jailed_uid < super::UID_BASE ||
            self.threads.len() < self.admitted.vmm.vcpu_count.unwrap_or(u32::MAX) as usize + 1
        {
            bail!("missing jailed identity or VMM threads");
        }
        let mut tids = std::collections::BTreeSet::new();
        for thread in &self.threads {
            if !tids.insert(thread.tid) {
                bail!("duplicate VMM thread evidence");
            }
            if thread.uids != [self.jailed_uid; 4] ||
                thread.gids != [self.jailed_uid; 4] ||
                thread.effective_capabilities != 0 ||
                thread.seccomp != 2 ||
                thread.seccomp_filters == 0
            {
                bail!("VMM thread confinement mismatch");
            }
        }
        if !tids.contains(&self.admitted.vmm.pid) {
            bail!("VMM main thread missing");
        }
        Ok(())
    }
}
