//! Explicit clock origins. Kernel identity is observed locally, not supplied as a label.

use std::{sync::Arc, time::Instant};

#[cfg(target_os = "linux")]
use std::{
    fs::{self, File},
    io::Read,
    os::unix::fs::MetadataExt,
};

use crate::{Error, Result};

#[cfg(target_os = "linux")]
mod sys;

/// A clock with a retained origin. `new`/`default` create private fixture clocks;
/// [`Self::linux_monotonic`] observes the kernel clock and its domain instead.
/// No constructor accepts an externally asserted kernel identity.
#[derive(Debug, Clone)]
pub struct Clock(Arc<Source>);

#[derive(Debug)]
enum Source {
    Private(Instant),
    #[cfg(target_os = "linux")]
    Linux {
        domain: LinuxClockDomain,
        _namespace: File,
    },
}

/// Origin of numeric timestamps, distinct from their nanosecond representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockOrigin {
    PrivateInstant,
    LinuxMonotonic,
}

/// Locally observed boot and time-namespace identity. The namespace handle stays
/// open in the owning clock, preventing inode reuse while samples retain it.
/// Equal labels from arbitrary external data do not establish clock alignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxClockDomain {
    boot_id: String,
    namespace_device: u64,
    namespace_inode: u64,
}

impl LinuxClockDomain {
    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    pub fn namespace_device(&self) -> u64 {
        self.namespace_device
    }

    pub fn namespace_inode(&self) -> u64 {
        self.namespace_inode
    }
}

impl Clock {
    /// Private elapsed time, useful for fixtures. Only clones share this origin.
    pub fn new() -> Self {
        Self(Arc::new(Source::Private(Instant::now())))
    }

    /// Linux CLOCK_MONOTONIC nanoseconds, bound to the current boot/time namespace.
    /// Requires a trusted, mounted `/proc` with `thread-self/ns/time` (Linux 5.6+,
    /// CONFIG_TIME_NS). Missing identity refuses acquisition; there is no fallback.
    /// This is synchronous identity I/O, not a request-hot-path timestamp API.
    pub fn linux_monotonic() -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let namespace =
                File::open(TIME_NAMESPACE).map_err(|e| io_error("clock time namespace", e))?;
            let metadata = namespace.metadata().map_err(|e| io_error("clock time namespace", e))?;
            let domain = LinuxClockDomain {
                boot_id: boot_id()?,
                namespace_device: metadata.dev(),
                namespace_inode: metadata.ino(),
            };
            let clock = Self(Arc::new(Source::Linux { domain, _namespace: namespace }));
            clock.now_ns()?;
            Ok(clock)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(Error::UnsupportedPlatform)
        }
    }

    pub fn origin(&self) -> ClockOrigin {
        match self.0.as_ref() {
            Source::Private(_) => ClockOrigin::PrivateInstant,
            #[cfg(target_os = "linux")]
            Source::Linux { .. } => ClockOrigin::LinuxMonotonic,
        }
    }

    pub fn kernel_domain(&self) -> Option<&LinuxClockDomain> {
        match self.0.as_ref() {
            Source::Private(_) => None,
            #[cfg(target_os = "linux")]
            Source::Linux { domain, .. } => Some(domain),
        }
    }

    /// Read this origin. Kernel reads verify the calling thread's time namespace
    /// before and after clock_gettime; a moved clock cannot silently change origin.
    /// Boot cannot change during a live process; Readers also verify their proc root.
    pub fn now_ns(&self) -> Result<u64> {
        match self.0.as_ref() {
            Source::Private(origin) => {
                origin.elapsed().as_nanos().try_into().map_err(|_| Error::Overflow("clock"))
            }
            #[cfg(target_os = "linux")]
            Source::Linux { domain, .. } => {
                check_namespace(domain)?;
                let value = sys::monotonic_ns()?;
                check_namespace(domain)?;
                Ok(value)
            }
        }
    }

    /// Distinct private clocks never compare. Kernel clocks compare only when
    /// their locally observed boot and pinned time namespace match.
    pub fn same_domain(&self, other: &Self) -> bool {
        match (self.kernel_domain(), other.kernel_domain()) {
            (Some(left), Some(right)) => left == right,
            (None, None) => Arc::ptr_eq(&self.0, &other.0),
            _ => false,
        }
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "linux")]
const TIME_NAMESPACE: &str = "/proc/thread-self/ns/time";

#[cfg(target_os = "linux")]
fn check_namespace(domain: &LinuxClockDomain) -> Result<()> {
    let metadata = fs::metadata(TIME_NAMESPACE).map_err(|e| io_error("clock time namespace", e))?;
    check_namespace_identity(domain, (metadata.dev(), metadata.ino()))
}

#[cfg(any(target_os = "linux", test))]
fn check_namespace_identity(domain: &LinuxClockDomain, observed: (u64, u64)) -> Result<()> {
    if observed != (domain.namespace_device, domain.namespace_inode) {
        return Err(Error::IdentityChanged("clock time namespace"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn boot_id() -> Result<String> {
    let file =
        File::open("/proc/sys/kernel/random/boot_id").map_err(|e| io_error("clock boot ID", e))?;
    let mut bytes = Vec::new();
    file.take(65).read_to_end(&mut bytes).map_err(|e| io_error("clock boot ID", e))?;
    if bytes.len() > 64 {
        return Err(Error::Limit("clock boot ID"));
    }
    crate::parse::boot_id(
        std::str::from_utf8(&bytes).map_err(|_| Error::Malformed("clock boot ID"))?,
    )
}

#[cfg(target_os = "linux")]
fn io_error(source: &'static str, error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        Error::Missing(source)
    } else {
        Error::Io { source, kind: error.kind() }
    }
}

#[cfg(any(target_os = "linux", test))]
fn timespec_ns(seconds: i128, nanoseconds: i128) -> Result<u64> {
    if seconds < 0 || !(0..1_000_000_000).contains(&nanoseconds) {
        return Err(Error::Malformed("monotonic timespec"));
    }
    seconds
        .checked_mul(1_000_000_000)
        .and_then(|v| v.checked_add(nanoseconds))
        .and_then(|v| v.try_into().ok())
        .ok_or(Error::Overflow("clock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timespec_conversion_rejects_malformed_and_overflow_without_saturation() {
        assert_eq!(timespec_ns(0, 0), Ok(0));
        assert_eq!(timespec_ns(12, 345), Ok(12_000_000_345));
        assert_eq!(timespec_ns(18_446_744_073, 709_551_615), Ok(u64::MAX));
        for (sec, ns) in [(-1, 0), (0, -1), (1, 1_000_000_000)] {
            assert_eq!(timespec_ns(sec, ns), Err(Error::Malformed("monotonic timespec")));
        }
        for (sec, ns) in [(18_446_744_073, 709_551_616), (i128::MAX, 0)] {
            assert_eq!(timespec_ns(sec, ns), Err(Error::Overflow("clock")));
        }
    }

    #[test]
    fn boot_and_namespace_are_both_required_for_domain_equality() {
        let domain = LinuxClockDomain {
            boot_id: "boot-a".to_owned(),
            namespace_device: 4,
            namespace_inode: 8,
        };
        let mut other = domain.clone();
        assert_eq!(check_namespace_identity(&domain, (4, 8)), Ok(()));
        assert_eq!(
            check_namespace_identity(&domain, (4, 9)),
            Err(Error::IdentityChanged("clock time namespace"))
        );
        assert_eq!(
            check_namespace_identity(&domain, (5, 8)),
            Err(Error::IdentityChanged("clock time namespace"))
        );
        assert_eq!(domain, other);
        other.boot_id = "boot-b".to_owned();
        assert_ne!(domain, other);
        other = domain.clone();
        other.namespace_inode += 1;
        assert_ne!(domain, other);
        other = domain.clone();
        other.namespace_device += 1;
        assert_ne!(domain, other);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn changed_namespace_identity_refuses_the_stamp_and_interval_domain() {
        let clock = Clock::linux_monotonic().unwrap();
        let Source::Linux { domain, _namespace } = clock.0.as_ref() else {
            panic!("kernel source");
        };
        let mut changed = domain.clone();
        changed.namespace_inode ^= 1;
        let changed = Clock(Arc::new(Source::Linux {
            domain: changed,
            _namespace: _namespace.try_clone().unwrap(),
        }));
        assert!(!clock.same_domain(&changed));
        assert_eq!(changed.now_ns(), Err(Error::IdentityChanged("clock time namespace")));
    }
}
