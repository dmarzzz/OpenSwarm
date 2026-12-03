//! Independent owned cancellation and kernel teardown for a retained launch.

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Mutex,
    },
};

use anyhow::{bail, Context, Result};

use crate::sys;

/// Prepared before dispatch. No guest RPC or operation mutex gates cancellation.
pub struct LifecycleControl {
    /// First cancellation cause: 0 live, 1 requested STOP, 2 world relay fault.
    cancellation_kind: AtomicU8,
    cancellation: tokio::sync::watch::Sender<bool>,
    facts_taken: AtomicBool,
    facts_drained: AtomicBool,
    owned: Mutex<Owned>,
}

struct Owned {
    process: Option<sys::PidFd>,
    unknown_process: bool,
    cgroup: Option<(PathBuf, (u64, u64))>,
    claim: Option<PathBuf>,
    unknown_claim: bool,
}

impl Default for LifecycleControl {
    fn default() -> Self {
        Self {
            cancellation_kind: AtomicU8::new(0),
            cancellation: tokio::sync::watch::channel(false).0,
            facts_taken: AtomicBool::new(false),
            facts_drained: AtomicBool::new(false),
            owned: Mutex::new(Owned {
                process: None,
                unknown_process: false,
                cgroup: None,
                claim: None,
                unknown_claim: false,
            }),
        }
    }
}

impl LifecycleControl {
    /// Whether cancellation has won; this value never returns to false.
    pub fn cancelled(&self) -> bool {
        self.cancellation_kind.load(Ordering::Acquire) != 0
    }

    pub(super) fn cancellation(&self) -> tokio::sync::watch::Receiver<bool> {
        self.cancellation.subscribe()
    }
    /// Owned root adapter observes cancellation independently of the guest facts stream.
    pub fn cancellation_signal(&self) -> tokio::sync::watch::Receiver<bool> {
        self.cancellation.subscribe()
    }
    /// A world relay lifetime violation is irreversible, even after guest Survivors.
    pub fn relay_fault(&self) -> bool {
        self.cancellation_kind.load(Ordering::Acquire) == 2
    }
    pub(super) fn fail_world_relay(&self) {
        // Publish the cause before waking observers. A connection accepted after STOP
        // cannot replace the already-linearized normal cancellation cause.
        if self
            .cancellation_kind
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _interrupted = self.interrupt();
        }
    }
    pub(super) fn facts_exported(&self) {
        self.facts_taken.store(true, Ordering::Release);
    }
    /// Only the retained adapter calls this after joining the consumer and its owned reader.
    pub fn facts_drained(&self) {
        self.facts_drained.store(true, Ordering::Release);
    }
    pub(super) fn may_release_claim(&self) -> bool {
        !self.facts_taken.load(Ordering::Acquire) || self.facts_drained.load(Ordering::Acquire)
    }

    /// A short-lived kernel VM pin for PIT placement. It is never retained after START.
    pub(super) fn pin_vm(&self, target: i32) -> Result<std::os::fd::OwnedFd> {
        let owned = self.owned.lock().map_err(|_| anyhow::anyhow!("ownership poisoned"))?;
        if self.cancelled() || owned.unknown_process {
            bail!("cannot pin an unowned or cancelled VM");
        }
        Ok(owned.process.as_ref().context("no owned VMM")?.duplicate(target)?)
    }

    /// Linearize child creation/identity publication against cancellation.
    pub(super) fn spawn(
        &self,
        command: &mut tokio::process::Command,
    ) -> Result<tokio::process::Child> {
        let mut owned =
            self.owned.lock().map_err(|_| anyhow::anyhow!("launch ownership poisoned"))?;
        if self.cancelled() {
            bail!("owned launch cancelled before spawn");
        }
        let mut child = command.spawn()?;
        owned.unknown_process = true;
        let pid = child.id().context("jailer has no process identity")?;
        match sys::PidFd::open(pid) {
            Ok(reference) => {
                owned.process = Some(reference);
                owned.unknown_process = false;
            }
            Err(error) => {
                let _kill = child.start_kill();
                return Err(error.into());
            }
        }
        Ok(child)
    }

    pub(super) fn begin_claim(&self) -> Result<()> {
        self.owned.lock().map_err(|_| anyhow::anyhow!("ownership poisoned"))?.unknown_claim = true;
        Ok(())
    }

    pub(super) fn register_claim(&self, path: PathBuf) -> Result<()> {
        let mut owned = self.owned.lock().map_err(|_| anyhow::anyhow!("ownership poisoned"))?;
        owned.claim = Some(path);
        owned.unknown_claim = false;
        Ok(())
    }

    /// Read-only UID absence proof; never a PID selection or kill authority.
    pub fn uid_processes_gone(&self) -> Result<bool> {
        let owned = self.owned.lock().map_err(|_| anyhow::anyhow!("ownership poisoned"))?;
        if owned.unknown_claim {
            return Ok(false);
        }
        let Some(path) = &owned.claim else {
            return Ok(true);
        };
        let uid: u32 = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("UID claim filename")?
            .parse()?;
        drop(owned);
        for (index, entry) in std::fs::read_dir("/proc")?.enumerate() {
            if index >= super::pit::MAX_PROC_ENTRIES {
                bail!("UID absence discovery bound exceeded");
            }
            let entry = entry?;
            if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
                continue;
            }
            let text = match super::pit::read(entry.path().join("status")) {
                Ok(text) => text,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
                {
                    continue
                }
                Err(error) => return Err(error),
            };
            let fields = text
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .context("process UID readback missing")?;
            let ids = fields.split_whitespace().map(str::parse).collect::<Result<Vec<u32>, _>>()?;
            if ids.len() != 4 {
                bail!("process UID readback malformed");
            }
            if ids.contains(&uid) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The recorded claim must be absent; metadata errors do not mean absence.
    pub fn claim_released(&self) -> Result<bool> {
        let owned = self.owned.lock().map_err(|_| anyhow::anyhow!("ownership poisoned"))?;
        match &owned.claim {
            None => Ok(!owned.unknown_claim),
            Some(path) => match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
                Ok(_) => Ok(false),
                Err(error) => Err(error.into()),
            },
        }
    }

    pub(super) fn register_cgroup(&self, path: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir() || metadata.uid() != 0 {
            bail!("owned cgroup has wrong type/owner");
        }
        let mut owned =
            self.owned.lock().map_err(|_| anyhow::anyhow!("launch ownership poisoned"))?;
        let identity = (metadata.dev(), metadata.ino());
        if let Some((existing, pinned)) = &owned.cgroup &&
            (existing != path || *pinned != identity)
        {
            bail!("owned cgroup identity cannot change");
        }
        owned.cgroup = Some((path.to_path_buf(), identity));
        drop(owned);
        if self.cancelled() {
            self.interrupt()?;
        }
        Ok(())
    }

    /// Persist cancellation, kill the exact pidfd and owned cgroup, independent of guest I/O.
    pub fn interrupt(&self) -> Result<()> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let _cause =
            self.cancellation_kind.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
        self.cancellation.send_replace(true);
        let owned = self.owned.lock().map_err(|_| anyhow::anyhow!("launch ownership poisoned"))?;
        let mut failed = Vec::new();
        if let Some(process) = &owned.process &&
            let Err(error) = process.signal(sys::SIGKILL)
        {
            failed.push(error.to_string());
        }
        if let Some((path, identity)) = &owned.cgroup {
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if (metadata.dev(), metadata.ino()) == *identity => {
                    use std::io::Write;
                    match std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                        .open(path.join("cgroup.kill"))
                    {
                        Ok(mut file) => {
                            if let Err(error) = file.write_all(b"1") {
                                failed.push(error.to_string());
                            }
                        }
                        Err(error) => failed.push(error.to_string()),
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => failed.push("owned cgroup identity changed".into()),
            }
        }
        if !failed.is_empty() {
            bail!("owned emergency kill failed: {}", failed.join("; "));
        }
        Ok(())
    }

    /// Independent pidfd death readback; absence before spawn is known, not guessed.
    pub fn process_exited(&self) -> Result<bool> {
        let owned = self.owned.lock().map_err(|_| anyhow::anyhow!("launch ownership poisoned"))?;
        if owned.unknown_process {
            return Ok(false);
        }
        owned.process.as_ref().map_or(Ok(true), |process| process.exited().map_err(Into::into))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "Linux root only, dedicated worker; starts only a bounded sleep fixture"]
    async fn native_pidfd_cancellation_is_independent_and_cannot_respawn() {
        assert_eq!(sys::euid(), 0);
        let control = LifecycleControl::default();
        let mut command = tokio::process::Command::new("/usr/bin/sleep");
        command.arg("30").env_clear().kill_on_drop(true);
        let mut child = control.spawn(&mut command).unwrap();
        assert!(!control.process_exited().unwrap());
        control.interrupt().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(control.process_exited().unwrap());
        assert!(control.cancelled());
        assert!(control.spawn(&mut command).is_err());
        control.interrupt().unwrap();
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn cancellation_cause_is_published_before_wake_and_cannot_be_replaced() {
        let fault = LifecycleControl::default();
        let signal = fault.cancellation_signal();
        fault.fail_world_relay();
        assert!(*signal.borrow());
        assert!(fault.relay_fault());
        fault.interrupt().unwrap();
        assert!(fault.relay_fault());
        let stopped = LifecycleControl::default();
        stopped.interrupt().unwrap();
        stopped.fail_world_relay();
        assert!(stopped.cancelled());
        assert!(!stopped.relay_fault(), "a queued connection after STOP cannot change its cause");
    }

    #[test]
    fn cancellation_wakes_facts_and_release_requires_joined_reader() {
        let control = LifecycleControl::default();
        let signal = control.cancellation();
        control.facts_exported();
        assert!(!control.may_release_claim());
        control.interrupt().unwrap();
        assert!(*signal.borrow());
        assert!(!control.may_release_claim());
        control.facts_drained();
        assert!(control.may_release_claim());
    }

    #[test]
    fn uncertain_claim_publication_never_becomes_an_absence_proof() {
        let control = LifecycleControl::default();
        assert!(control.claim_released().unwrap());
        control.begin_claim().unwrap();
        assert!(!control.claim_released().unwrap());
        assert!(!control.uid_processes_gone().unwrap());
    }
}
