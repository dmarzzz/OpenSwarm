//! Bounded resource reads from trusted Linux kernel mounts or explicit parser fixtures.
//!
//! This library neither discovers entities nor starts a sampler. Callers own census, permissions,
//! cadence, blocking-work isolation and coverage. Missing counters and changed identities never
//! become zero. Host/guest, parent/child and process/thread memory are not additive.

use std::{collections::BTreeMap, fmt, io};

mod clock;
pub mod interval;
pub mod parse;
pub mod producer;
pub mod read;

pub use clock::{Clock, ClockOrigin, LinuxClockDomain};

/// Maximum bytes in any supplied file; readers stop after one additional byte.
pub const MAX_FILE_BYTES: usize = 262_144;
/// Maximum nonempty lines in a kernel file.
pub const MAX_LINES: usize = 4096;
/// Maximum counters in one key/value record.
pub const MAX_KEYS: usize = 256;
/// Maximum block devices in one cgroup sample.
pub const MAX_DEVICES: usize = 128;
/// Maximum CPU identifiers accepted in an effective cpuset.
pub const MAX_CPUS: usize = 65_536;

/// No error variant contains file bodies or process command lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Missing(&'static str),
    Io { source: &'static str, kind: io::ErrorKind },
    Malformed(&'static str),
    Limit(&'static str),
    Overflow(&'static str),
    IdentityChanged(&'static str),
    CounterReset(&'static str),
    ClockDomain,
    ClockOrder,
    UnsupportedPlatform,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Counter observation occurred within this inclusive interval, not at an exact instant.
#[derive(Debug, Clone)]
pub struct Window {
    pub clock: Clock,
    pub start_ns: u64,
    pub end_ns: u64,
}

impl Window {
    pub fn new(clock: Clock, start_ns: u64, end_ns: u64) -> Result<Self> {
        if end_ns < start_ns {
            return Err(Error::ClockOrder);
        }
        Ok(Self { clock, start_ns, end_ns })
    }
}

/// A value and the window of its individual kernel-file read.
#[derive(Debug, Clone)]
pub struct Measured<T> {
    pub window: Window,
    pub value: T,
}

/// Values verified by the caller on the machine being measured, e.g. with getconf.
/// Construction checks representation only, not that this machine uses these units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelUnits {
    ticks_per_second: u64,
    page_bytes: u64,
}

impl KernelUnits {
    pub fn from_verified(ticks_per_second: u64, page_bytes: u64) -> Result<Self> {
        if ticks_per_second == 0 ||
            ticks_per_second > 1_000_000_000 ||
            page_bytes == 0 ||
            !page_bytes.is_power_of_two()
        {
            return Err(Error::Malformed("verified kernel units"));
        }
        Ok(Self { ticks_per_second, page_bytes })
    }
    pub fn ticks_per_second(self) -> u64 {
        self.ticks_per_second
    }
    pub fn page_bytes(self) -> u64 {
        self.page_bytes
    }
    pub fn ticks_to_ns(self, ticks: u64) -> Result<u64> {
        (u128::from(ticks) * 1_000_000_000 / u128::from(self.ticks_per_second))
            .try_into()
            .map_err(|_| Error::Overflow("CPU nanoseconds"))
    }
    pub fn pages_to_bytes(self, pages: u64) -> Result<u64> {
        pages.checked_mul(self.page_bytes).ok_or(Error::Overflow("RSS bytes"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub boot_id: String,
    pub pid: u32,
    pub start_ticks: u64,
    pub proc_device: u64,
    pub proc_inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupIdentity {
    pub boot_id: String,
    /// Relative path under the explicitly selected cgroup mount.
    pub path: String,
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceIdentity {
    pub boot_id: String,
    pub name: String,
    pub ifindex: u32,
    pub network_namespace: String,
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessStat {
    pub pid: u32,
    pub start_ticks: u64,
    pub user_ticks: u64,
    pub system_ticks: u64,
    pub threads: u64,
    pub virtual_bytes: u64,
    /// Kernel RSS is asynchronous and approximate; never independent thread RSS.
    pub rss_pages: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIo {
    pub read_chars: u64,
    pub write_chars: u64,
    pub read_calls: u64,
    pub write_calls: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    /// Separate cancellation accounting; never subtract it from write_bytes here.
    pub cancelled_write_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupCpu {
    pub usage_us: u64,
    pub user_us: u64,
    pub system_us: u64,
    /// None means this controller did not expose this counter, not zero throttling.
    pub periods: Option<u64>,
    pub throttled_periods: Option<u64>,
    pub throttled_us: Option<u64>,
}

/// This leaf's cpu.max only. Ancestor quotas can impose a stricter effective limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafCpuMax {
    /// None represents the literal kernel value `max`, not an unknown value.
    pub quota_us: Option<u64>,
    pub period_us: u64,
}

/// A leaf controller limit. Unavailable files are errors, never `Unlimited`.
/// Units belong to the field: bytes for memory limits, task count for pids.max.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceLimit {
    Unlimited,
    Value(u64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PressureLine {
    pub avg10_percent: f64,
    pub avg60_percent: f64,
    pub avg300_percent: f64,
    pub total_us: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pressure {
    pub some: PressureLine,
    /// Older host CPU PSI may omit full; that omission is retained.
    pub full: Option<PressureLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryStat {
    pub anon_bytes: u64,
    pub file_bytes: u64,
    /// Named kernel counters retain their kernel-defined units; they are not all bytes.
    pub counters: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoDevice {
    pub major: u32,
    pub minor: u32,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub read_ios: u64,
    pub write_ios: u64,
    pub discard_bytes: Option<u64>,
    pub discard_ios: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCpu {
    pub user_ticks: u64,
    pub nice_ticks: u64,
    pub system_ticks: u64,
    pub idle_ticks: u64,
    pub iowait_ticks: u64,
    pub irq_ticks: u64,
    pub softirq_ticks: u64,
    pub steal_ticks: u64,
    /// Already included in user/nice. Never added again to CPU usage.
    pub guest_ticks: u64,
    pub guest_nice_ticks: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostMemory {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub available_bytes: u64,
    pub buffers_bytes: u64,
    pub cached_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ProcessSample {
    pub identity: ProcessIdentity,
    pub window: Window,
    pub units: KernelUnits,
    pub stat: Measured<ProcessStat>,
    pub rss_bytes: u64,
    pub io: Result<Measured<ProcessIo>>,
}

#[derive(Debug, Clone)]
pub struct CgroupSample {
    pub identity: CgroupIdentity,
    pub window: Window,
    pub cpu: Result<Measured<CgroupCpu>>,
    pub leaf_cpu_max: Result<Measured<LeafCpuMax>>,
    pub effective_cpuset: Result<Measured<Vec<u32>>>,
    pub memory_current_bytes: Result<Measured<u64>>,
    pub memory_peak_bytes: Result<Measured<u64>>,
    /// This leaf's limits only, not effective ancestor constraints.
    pub leaf_memory_max_bytes: Result<Measured<ResourceLimit>>,
    pub leaf_memory_high_bytes: Result<Measured<ResourceLimit>>,
    /// Kernel task count, including threads, not process count.
    pub pids_current: Result<Measured<u64>>,
    pub leaf_pids_max: Result<Measured<ResourceLimit>>,
    pub memory_stat: Result<Measured<MemoryStat>>,
    pub cpu_pressure: Result<Measured<Pressure>>,
    pub memory_pressure: Result<Measured<Pressure>>,
    pub io_pressure: Result<Measured<Pressure>>,
    pub io: Result<Measured<Vec<IoDevice>>>,
}

#[derive(Debug, Clone)]
pub struct HostSample {
    pub boot_id: String,
    pub window: Window,
    pub units: KernelUnits,
    pub cpu: Result<Measured<HostCpu>>,
    pub memory: Result<Measured<HostMemory>>,
    pub cpu_pressure: Result<Measured<Pressure>>,
    pub memory_pressure: Result<Measured<Pressure>>,
    pub io_pressure: Result<Measured<Pressure>>,
}

/// One caller-selected interface. No inference that it is external or dedicated to a run.
#[derive(Debug, Clone)]
pub struct InterfaceSample {
    pub identity: InterfaceIdentity,
    pub window: Window,
    pub rx_bytes: Result<Measured<u64>>,
    pub tx_bytes: Result<Measured<u64>>,
}
