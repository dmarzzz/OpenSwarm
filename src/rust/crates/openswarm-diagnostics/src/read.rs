//! Synchronous reads of explicit entities. Call outside service/request hot paths.
//!
//! Roots must be trusted kernel mounts or caller-owned fixture trees. These path operations are
//! not an adversarial filesystem boundary. Reads are byte/record bounded, not hard-deadline I/O.

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

use crate::{
    parse, CgroupIdentity, CgroupSample, Clock, Error, HostSample, InterfaceIdentity,
    InterfaceSample, KernelUnits, Measured, ProcessIdentity, ProcessSample, Result, Window,
    MAX_FILE_BYTES,
};

/// Explicit mounts. Network counters use sysfs's class/net directory and proc's self/ns/net.
#[derive(Debug, Clone)]
pub struct Roots {
    pub proc: PathBuf,
    pub cgroup: PathBuf,
    pub sys_class_net: PathBuf,
}

pub struct Reader {
    roots: Roots,
    units: KernelUnits,
    clock: Clock,
}

impl Reader {
    /// Linux acquisition with verified units and locally observed kernel clock identity.
    /// The proc root must expose the same boot as the executing kernel.
    pub fn linux(roots: Roots, units: KernelUnits) -> Result<Self> {
        if !cfg!(target_os = "linux") {
            return Err(Error::UnsupportedPlatform);
        }
        let mut reader = Self::fixture_roots(roots, units)?;
        reader.clock = Clock::linux_monotonic()?;
        reader.boot()?;
        Ok(reader)
    }

    /// Explicit parser/acquisition fixtures. This constructor establishes no live-kernel evidence.
    pub fn fixture_roots(roots: Roots, units: KernelUnits) -> Result<Self> {
        if !cfg!(unix) {
            return Err(Error::UnsupportedPlatform);
        }
        for root in [&roots.proc, &roots.cgroup, &roots.sys_class_net] {
            if !root.is_absolute() || root.as_os_str().len() > 4096 {
                return Err(Error::Malformed("absolute trusted root"));
            }
        }
        Ok(Self { roots, units, clock: Clock::new() })
    }

    fn window(&self, start_ns: u64) -> Result<Window> {
        Window::new(self.clock.clone(), start_ns, self.clock.now_ns()?)
    }

    fn measured<T>(
        &self,
        path: &Path,
        source: &'static str,
        parser: fn(&str) -> Result<T>,
    ) -> Result<Measured<T>> {
        self.measured_bytes(path, source, |bytes| {
            parser(std::str::from_utf8(bytes).map_err(|_| Error::Malformed(source))?)
        })
    }

    fn measured_bytes<T>(
        &self,
        path: &Path,
        source: &'static str,
        parser: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<Measured<T>> {
        let start = self.clock.now_ns()?;
        let bytes = bounded_read(path, source)?;
        // Record the read end before parsing; parsing cost belongs to the enclosing sample window.
        let window = self.window(start)?;
        let value = parser(&bytes)?;
        Ok(Measured { window, value })
    }

    fn boot(&self) -> Result<String> {
        let boot = self
            .measured(
                &self.roots.proc.join("sys/kernel/random/boot_id"),
                "boot_id",
                parse::boot_id,
            )?
            .value;
        if self.clock.kernel_domain().is_some_and(|domain| domain.boot_id() != boot) {
            return Err(Error::IdentityChanged("clock boot"));
        }
        Ok(boot)
    }

    fn check_boot(&self, expected: &str) -> Result<()> {
        if self.boot()? != expected {
            return Err(Error::IdentityChanged("boot"));
        }
        Ok(())
    }

    pub fn process(&self, pid: u32) -> Result<ProcessSample> {
        if pid == 0 {
            return Err(Error::Malformed("PID"));
        }
        let start = self.clock.now_ns()?;
        let boot_id = self.boot()?;
        let path = self.roots.proc.join(pid.to_string());
        // Keeping the directory open prevents inode reuse while fields are read by pathname.
        let directory = File::open(&path).map_err(|e| io_error("process directory", e))?;
        let object = file_identity(&directory, "process directory")?;
        let stat =
            self.measured_bytes(&path.join("stat"), "process stat", parse::process_stat_bytes)?;
        if stat.value.pid != pid {
            return Err(Error::IdentityChanged("process PID"));
        }
        let io = self.measured(&path.join("io"), "process IO", parse::process_io);
        let after =
            self.measured_bytes(&path.join("stat"), "process stat", parse::process_stat_bytes)?;
        if (after.value.pid, after.value.start_ticks) != (pid, stat.value.start_ticks) ||
            path_identity(&path, "process directory")? != object
        {
            return Err(Error::IdentityChanged("process"));
        }
        self.check_boot(&boot_id)?;
        let rss_bytes = self.units.pages_to_bytes(stat.value.rss_pages)?;
        let identity = ProcessIdentity {
            boot_id,
            pid,
            start_ticks: stat.value.start_ticks,
            proc_device: object.0,
            proc_inode: object.1,
        };
        Ok(ProcessSample {
            identity,
            window: self.window(start)?,
            units: self.units,
            stat,
            rss_bytes,
            io,
        })
    }

    /// An empty relative path selects the mount root. No parent or symlink-root discovery occurs.
    pub fn cgroup(&self, relative: &Path) -> Result<CgroupSample> {
        let relative_text = relative.to_str().ok_or(Error::Malformed("cgroup path"))?;
        if relative_text.len() > 4096 ||
            relative.components().any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(Error::Malformed("relative cgroup path"));
        }
        let start = self.clock.now_ns()?;
        let boot_id = self.boot()?;
        let path = self.roots.cgroup.join(relative);
        let directory = File::open(&path).map_err(|e| io_error("cgroup directory", e))?;
        let object = file_identity(&directory, "cgroup directory")?;
        let cpu = self.measured(&path.join("cpu.stat"), "cpu.stat", parse::cgroup_cpu);
        let leaf_cpu_max = self.measured(&path.join("cpu.max"), "cpu.max", parse::leaf_cpu_max);
        let effective_cpuset = self.measured(
            &path.join("cpuset.cpus.effective"),
            "cpuset.cpus.effective",
            parse::effective_cpuset,
        );
        let memory_current_bytes =
            self.measured(&path.join("memory.current"), "memory.current", parse::scalar);
        let memory_peak_bytes =
            self.measured(&path.join("memory.peak"), "memory.peak", parse::scalar);
        let leaf_memory_max_bytes =
            self.measured(&path.join("memory.max"), "memory.max", parse::resource_limit);
        let leaf_memory_high_bytes =
            self.measured(&path.join("memory.high"), "memory.high", parse::resource_limit);
        let pids_current = self.measured(&path.join("pids.current"), "pids.current", parse::scalar);
        let leaf_pids_max =
            self.measured(&path.join("pids.max"), "pids.max", parse::resource_limit);
        let memory_stat =
            self.measured(&path.join("memory.stat"), "memory.stat", parse::memory_stat);
        let cpu_pressure =
            self.measured(&path.join("cpu.pressure"), "cpu.pressure", parse::pressure);
        let memory_pressure =
            self.measured(&path.join("memory.pressure"), "memory.pressure", parse::pressure);
        let io_pressure = self.measured(&path.join("io.pressure"), "io.pressure", parse::pressure);
        let io = self.measured(&path.join("io.stat"), "io.stat", parse::cgroup_io);
        if path_identity(&path, "cgroup directory")? != object {
            return Err(Error::IdentityChanged("cgroup"));
        }
        self.check_boot(&boot_id)?;
        let identity = CgroupIdentity {
            boot_id,
            path: relative_text.to_owned(),
            device: object.0,
            inode: object.1,
        };
        Ok(CgroupSample {
            identity,
            window: self.window(start)?,
            cpu,
            leaf_cpu_max,
            effective_cpuset,
            memory_current_bytes,
            memory_peak_bytes,
            leaf_memory_max_bytes,
            leaf_memory_high_bytes,
            pids_current,
            leaf_pids_max,
            memory_stat,
            cpu_pressure,
            memory_pressure,
            io_pressure,
            io,
        })
    }

    pub fn host(&self) -> Result<HostSample> {
        let start = self.clock.now_ns()?;
        let boot_id = self.boot()?;
        let cpu = self.measured(&self.roots.proc.join("stat"), "host stat", parse::host_cpu);
        let memory = self.measured(&self.roots.proc.join("meminfo"), "meminfo", parse::host_memory);
        let cpu_pressure = self.measured(
            &self.roots.proc.join("pressure/cpu"),
            "host CPU pressure",
            parse::pressure,
        );
        let memory_pressure = self.measured(
            &self.roots.proc.join("pressure/memory"),
            "host memory pressure",
            parse::pressure,
        );
        let io_pressure = self.measured(
            &self.roots.proc.join("pressure/io"),
            "host IO pressure",
            parse::pressure,
        );
        self.check_boot(&boot_id)?;
        Ok(HostSample {
            boot_id,
            window: self.window(start)?,
            units: self.units,
            cpu,
            memory,
            cpu_pressure,
            memory_pressure,
            io_pressure,
        })
    }

    /// Read one selected interface. Selection and exclusion of loopback/tunnels are caller-owned.
    pub fn interface(&self, name: &str) -> Result<InterfaceSample> {
        if name.is_empty() ||
            name.len() > 15 ||
            name == "." ||
            name == ".." ||
            !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(Error::Malformed("interface name"));
        }
        let start = self.clock.now_ns()?;
        let boot_id = self.boot()?;
        let namespace = self.network_namespace()?;
        let path = self.roots.sys_class_net.join(name);
        let directory = File::open(&path).map_err(|e| io_error("interface directory", e))?;
        let object = file_identity(&directory, "interface directory")?;
        let index = self.interface_index(&path)?;
        let rx_bytes =
            self.measured(&path.join("statistics/rx_bytes"), "interface RX", parse::scalar);
        let tx_bytes =
            self.measured(&path.join("statistics/tx_bytes"), "interface TX", parse::scalar);
        if index != self.interface_index(&path)? ||
            namespace != self.network_namespace()? ||
            path_identity(&path, "interface directory")? != object
        {
            return Err(Error::IdentityChanged("interface"));
        }
        self.check_boot(&boot_id)?;
        let identity = InterfaceIdentity {
            boot_id,
            name: name.to_owned(),
            ifindex: index,
            network_namespace: namespace,
            device: object.0,
            inode: object.1,
        };
        Ok(InterfaceSample { identity, window: self.window(start)?, rx_bytes, tx_bytes })
    }

    fn interface_index(&self, path: &Path) -> Result<u32> {
        let value = self.measured(&path.join("ifindex"), "ifindex", parse::scalar)?.value;
        if value == 0 {
            return Err(Error::Malformed("ifindex"));
        }
        value.try_into().map_err(|_| Error::Overflow("ifindex"))
    }

    fn network_namespace(&self) -> Result<String> {
        let value = fs::read_link(self.roots.proc.join("self/ns/net"))
            .map_err(|e| io_error("network namespace", e))?;
        let value = value.to_str().ok_or(Error::Malformed("network namespace"))?;
        if value.len() > 64 {
            return Err(Error::Limit("network namespace"));
        }
        let number = value
            .strip_prefix("net:[")
            .and_then(|v| v.strip_suffix(']'))
            .ok_or(Error::Malformed("network namespace"))?;
        if parse::scalar(number)? == 0 {
            return Err(Error::Malformed("network namespace"));
        }
        Ok(value.to_owned())
    }
}

fn io_error(source: &'static str, error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        Error::Missing(source)
    } else {
        Error::Io { source, kind: error.kind() }
    }
}

fn bounded_read(path: &Path, source: &'static str) -> Result<Vec<u8>> {
    let file = File::open(path).map_err(|e| io_error(source, e))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io_error(source, e))?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(Error::Limit(source));
    }
    Ok(bytes)
}

fn file_identity(file: &File, source: &'static str) -> Result<(u64, u64)> {
    identity(file.metadata().map_err(|e| io_error(source, e))?)
}

fn path_identity(path: &Path, source: &'static str) -> Result<(u64, u64)> {
    identity(fs::metadata(path).map_err(|e| io_error(source, e))?)
}

fn identity(metadata: fs::Metadata) -> Result<(u64, u64)> {
    if !metadata.is_dir() {
        return Err(Error::Malformed("entity directory"));
    }
    #[cfg(unix)]
    {
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        Err(Error::UnsupportedPlatform)
    }
}
