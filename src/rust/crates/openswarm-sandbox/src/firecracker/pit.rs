//! Bounded PIT attribution while an exact VMM file pins the kernel VM lifetime.

use super::LifecycleControl;
use anyhow::{bail, Context, Result};
use openswarm_admission::{attribute_pit, KernelTask};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    time::Duration,
};
use tokio::sync::{Mutex, MutexGuard};

pub(super) const MAX_PROC_ENTRIES: usize = 32768;
const MAX_PROC_BYTES: u64 = 64 * 1024;
const VM_FD: &str = "anon_inode:kvm-vm";
static CREATION_QUEUE: Mutex<()> = Mutex::const_new(());

/// The file lock still serializes every process on the host. The local FIFO queue prevents
/// a newly dispatched START from repeatedly overtaking a waiter between nonblocking retries.
/// Drop the file before the queue guard so the next local owner sees the file unlocked.
pub(super) struct CreationLock<'a> {
    _file: File,
    _queue: MutexGuard<'a, ()>,
}

async fn acquire_creation_lock<'a>(
    file: File,
    queue: &'a Mutex<()>,
    control: &LifecycleControl,
    limit: Duration,
) -> Result<CreationLock<'a>> {
    let mut cancellation = control.cancellation_signal();
    let acquire = async {
        let queued = queue.lock().await;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(CreationLock { _file: file, _queue: queued }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => return Err(anyhow::anyhow!("PIT creation lock: {error}")),
            }
        }
    };
    // One original deadline covers both queues. Cancellation also removes a local waiter
    // immediately; neither a timeout nor STOP leaves a detached lock task behind.
    tokio::select! {
        biased;
        _ = cancellation.wait_for(|cancelled| *cancelled) => bail!("PIT creation lock: start cancelled"),
        result = tokio::time::timeout(limit, acquire) => {
            result.context("PIT creation lock: deadline elapsed")?
        }
    }
}

pub(super) fn read(path: impl AsRef<Path>) -> Result<String> {
    let mut value = String::new();
    File::open(path.as_ref())?.take(MAX_PROC_BYTES + 1).read_to_string(&mut value)?;
    if value.len() as u64 > MAX_PROC_BYTES {
        bail!("kernel text exceeds readback bound");
    }
    Ok(value)
}

fn parse_stat(pid: u32, text: &str, cgroup: String) -> Result<Option<KernelTask>> {
    let begin = text.find('(').context("process stat name missing")?;
    let end = text.rfind(')').context("process stat name end missing")?;
    if end <= begin {
        bail!("invalid process stat name");
    }
    let fields: Vec<_> = text[end + 1..].split_whitespace().collect();
    let flags: u64 = fields.get(6).context("process stat flags missing")?.parse()?;
    let start_time = fields.get(19).context("process stat starttime missing")?.parse()?;
    let name = &text[begin + 1..end];
    if flags & 0x00200000 == 0 || !name.starts_with("kvm-pit/") {
        return Ok(None);
    }
    Ok(Some(KernelTask { pid, start_time, name: name.into(), cgroup, kernel_thread: true }))
}

pub(super) fn task(pid: u32) -> Result<Option<KernelTask>> {
    let stat = read(format!("/proc/{pid}/stat"))?;
    // Read cgroup only for actual PIT tasks; transient unrelated processes are irrelevant.
    if parse_stat(pid, &stat, String::new())?.is_none() {
        return Ok(None);
    }
    parse_stat(pid, &stat, read(format!("/proc/{pid}/cgroup"))?.trim().into())
}

pub(super) fn snapshot() -> Result<BTreeSet<KernelTask>> {
    let mut out = BTreeSet::new();
    for (index, entry) in std::fs::read_dir("/proc")?.enumerate() {
        if index >= MAX_PROC_ENTRIES {
            bail!("process discovery bound exceeded");
        }
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        match task(pid) {
            Ok(Some(task)) => {
                out.insert(task);
            }
            Ok(None) => {}
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(out)
}

/// Shared with the legacy pinned provider. The file remains held across baseline/spawn/placement.
pub(super) async fn creation_lock(control: &LifecycleControl) -> Result<CreationLock<'static>> {
    let parent = std::fs::symlink_metadata("/run")?;
    if !parent.is_dir() || parent.uid() != 0 || parent.mode() & 0o022 != 0 {
        bail!("untrusted PIT lock parent");
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open("/run/openswarm-kvm-pit.lock")?;
    let metadata = file.metadata()?;
    if !metadata.is_file() ||
        metadata.uid() != 0 ||
        metadata.nlink() != 1 ||
        metadata.mode() & 0o777 != 0o600
    {
        bail!("untrusted PIT creation lock");
    }
    acquire_creation_lock(file, &CREATION_QUEUE, control, Duration::from_secs(10)).await
}

/// The one KVM VM descriptor among a VMM's `(fd name, link)` pairs. A descriptor the VMM closed
/// between the listing and the readlink (NotFound) is skipped: it is not the VM's, which stays open
/// for the VM's life. Firecracker opens and closes descriptors while it boots, so the bare readlink
/// failed a 50-agent START with a pathless "No such file or directory" (map50f, map50h).
fn vm_descriptor(
    entries: impl IntoIterator<Item = (String, std::io::Result<std::path::PathBuf>)>,
) -> Result<Option<i32>> {
    let mut target = None;
    for (name, link) in entries {
        let link = match link {
            Ok(link) => link,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("readlink fd {name}")),
        };
        if link == Path::new(VM_FD) {
            if target.is_some() {
                bail!("ambiguous KVM VM descriptors");
            }
            target = Some(name.parse()?);
        }
    }
    Ok(target)
}

fn pin(pid: u32, nofile: u64, control: &LifecycleControl) -> Result<OwnedFd> {
    let dir = format!("/proc/{pid}/fd");
    let mut entries = Vec::new();
    for (index, entry) in std::fs::read_dir(&dir).with_context(|| dir.clone())?.enumerate() {
        if index as u64 >= nofile || index >= 4096 {
            bail!("VMM descriptor discovery bound exceeded");
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| dir.clone()),
        };
        entries.push((
            entry.file_name().to_string_lossy().into_owned(),
            std::fs::read_link(entry.path()),
        ));
    }
    let target = vm_descriptor(entries)?;
    let pin = control.pin_vm(target.context("owned VMM has no KVM VM descriptor")?)?;
    if std::fs::read_link(format!("/proc/self/fd/{}", pin.as_raw_fd()))? != Path::new(VM_FD) {
        bail!("duplicate does not pin the kernel VM");
    }
    Ok(pin)
}

pub(super) fn place(
    before: &BTreeSet<KernelTask>,
    pid: u32,
    nofile: u64,
    cgroup: &Path,
    control: &LifecycleControl,
) -> Result<KernelTask> {
    // Even cancellation cannot destroy/reuse the PIT while this temporary VM fd is alive.
    let pin = pin(pid, nofile, control)?;
    let chosen = attribute_pit(before, &snapshot()?)?.task;
    if task(chosen.pid)?.as_ref() != Some(&chosen) {
        bail!("PIT identity changed before placement");
    }
    let mut destination = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(cgroup.join("cgroup.procs"))?;
    destination.write_all(chosen.pid.to_string().as_bytes())?;
    let actual = task(chosen.pid)?.context("PIT disappeared while VM pin held")?;
    let expected = format!("0::/{}", cgroup.strip_prefix("/sys/fs/cgroup")?.display());
    if actual.pid != chosen.pid ||
        actual.start_time != chosen.start_time ||
        actual.name != chosen.name ||
        actual.cgroup != expected
    {
        bail!("PIT placement readback mismatch");
    }
    drop(pin);
    // The caller retains only identity, never a descriptor prolonging VM life after publication.
    if control.cancelled() || control.process_exited()? {
        bail!("VMM cancelled during PIT placement");
    }
    if task(actual.pid)?.as_ref() != Some(&actual) {
        bail!("PIT changed after placement pin close");
    }
    Ok(actual)
}

pub(super) fn gone(expected: &KernelTask) -> Result<bool> {
    match task(expected.pid) {
        Ok(Some(actual)) => Ok(actual.pid != expected.pid ||
            actual.start_time != expected.start_time ||
            actual.name != expected.name),
        Ok(None) => Ok(true),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::{poll_fn, Future},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        task::Poll,
    };

    struct LockFixture(PathBuf);

    impl LockFixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "osw-pit-lock-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            File::create_new(&path).unwrap();
            Self(path)
        }

        fn open(&self) -> File {
            std::fs::OpenOptions::new().read(true).write(true).open(&self.0).unwrap()
        }
    }

    impl Drop for LockFixture {
        fn drop(&mut self) {
            let _removed = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test]
    async fn later_starts_cannot_overtake_a_queued_creation_lock() {
        let fixture = LockFixture::new();
        let queue = Mutex::new(());
        let control = LifecycleControl::default();
        let limit = Duration::from_secs(1);
        let first = acquire_creation_lock(fixture.open(), &queue, &control, limit).await.unwrap();
        let next = acquire_creation_lock(fixture.open(), &queue, &control, limit);
        tokio::pin!(next);
        // Polling to Pending registers the waiter without relying on scheduler sleeps.
        poll_fn(|cx| {
            assert!(next.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(first);
        let later = acquire_creation_lock(fixture.open(), &queue, &control, limit);
        tokio::pin!(later);
        poll_fn(|cx| {
            assert!(later.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let second = next.await.unwrap();
        assert!(matches!(fixture.open().try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(second);
        let third = later.await.unwrap();
        assert!(matches!(fixture.open().try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(third);
        fixture.open().try_lock().unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_queued_start_leaves_the_current_owner_and_releases_its_place() {
        let fixture = LockFixture::new();
        let queue = Mutex::new(());
        let owner = LifecycleControl::default();
        let cancelled = LifecycleControl::default();
        let limit = Duration::from_secs(1);
        let first = acquire_creation_lock(fixture.open(), &queue, &owner, limit).await.unwrap();
        let next = acquire_creation_lock(fixture.open(), &queue, &cancelled, limit);
        tokio::pin!(next);
        poll_fn(|cx| {
            assert!(next.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        cancelled.interrupt().unwrap();
        assert_eq!(next.await.err().unwrap().to_string(), "PIT creation lock: start cancelled");
        assert!(matches!(fixture.open().try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(first);
        let _next = acquire_creation_lock(fixture.open(), &queue, &owner, limit).await.unwrap();
    }

    #[tokio::test]
    async fn an_external_file_owner_remains_exclusive_and_waits_still_expire() {
        let fixture = LockFixture::new();
        let queue = Mutex::new(());
        let control = LifecycleControl::default();
        let external = fixture.open();
        external.try_lock().unwrap();
        let result =
            acquire_creation_lock(fixture.open(), &queue, &control, Duration::from_millis(30))
                .await;
        assert_eq!(result.err().unwrap().to_string(), "PIT creation lock: deadline elapsed");
        assert!(queue.try_lock().is_ok(), "the timeout leaves no queued lock task");
        assert!(matches!(fixture.open().try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(external);
        let _next = acquire_creation_lock(fixture.open(), &queue, &control, Duration::from_secs(1))
            .await
            .unwrap();
    }

    /// A descriptor closed between the listing and the readlink is skipped, not fatal; the VM's is
    /// found; two are ambiguous; any other readlink error names its descriptor.
    #[test]
    fn a_vanished_descriptor_is_skipped_and_the_vm_fd_found() {
        use std::io::{Error, ErrorKind};
        let vm = || Ok(std::path::PathBuf::from(super::VM_FD));
        let gone = || Err(Error::from(ErrorKind::NotFound));
        let entries =
            vec![("3".to_string(), gone()), ("7".to_string(), vm()), ("9".into(), gone())];
        assert_eq!(super::vm_descriptor(entries).unwrap(), Some(7));
        assert!(
            super::vm_descriptor(vec![("7".to_string(), vm()), ("8".to_string(), vm())]).is_err()
        );
        let denied = vec![("5".to_string(), Err(Error::from(ErrorKind::PermissionDenied)))];
        assert!(
            format!("{:#}", super::vm_descriptor(denied).unwrap_err()).contains("readlink fd 5")
        );
    }

    use super::*;
    #[test]
    fn stat_identity_and_kernel_flag_are_required() {
        let tail = "S 0 0 0 0 0 2097152 0 0 0 0 0 0 0 0 0 0 0 0 123 0";
        let k = parse_stat(42, &format!("42 (kvm-pit/8) {tail}"), "0::/".into()).unwrap().unwrap();
        assert_eq!(k.start_time, 123);
        assert!(parse_stat(42, &format!("42 (sleep) {tail}"), "0::/".into()).unwrap().is_none());
        assert!(parse_stat(42, "42 (kvm-pit/8) S", "0::/".into()).is_err());
    }
}
