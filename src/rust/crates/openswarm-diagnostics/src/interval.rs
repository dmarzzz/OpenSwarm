//! Identity-checked rates without aggregation across resource ownership boundaries.

use std::collections::BTreeSet;

use crate::{
    CgroupSample, Error, HostSample, InterfaceSample, Measured, ProcessSample, Result, Window,
};

/// Midpoint estimate and the interval implied by two counter-read windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed {
    pub estimate_ns: u64,
    pub minimum_ns: u64,
    pub maximum_ns: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CounterRate {
    pub delta: u64,
    pub elapsed: Elapsed,
    pub units_per_second: f64,
    pub lower_units_per_second: f64,
    pub upper_units_per_second: f64,
}

/// CPU time / elapsed time, in cores used. Not a percent of a quota or host CPU count.
#[derive(Debug, Clone, PartialEq)]
pub struct CpuRate {
    pub cpu_ns: u64,
    pub elapsed: Elapsed,
    pub cores: f64,
    /// Bounds cover read-window uncertainty only, not counter quantization.
    pub lower_cores: f64,
    pub upper_cores: f64,
    pub counter_quantum_ns: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IoRates {
    pub read_bytes: CounterRate,
    pub write_bytes: CounterRate,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeviceRates {
    pub major: u32,
    pub minor: u32,
    pub bytes: IoRates,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InterfaceRates {
    pub rx_bytes: CounterRate,
    pub tx_bytes: CounterRate,
}

pub fn elapsed(before: &Window, after: &Window) -> Result<Elapsed> {
    if !before.clock.same_domain(&after.clock) {
        return Err(Error::ClockDomain);
    }
    if before.end_ns < before.start_ns ||
        after.end_ns < after.start_ns ||
        after.start_ns <= before.end_ns
    {
        return Err(Error::ClockOrder);
    }
    let midpoint = |w: &Window| w.start_ns + (w.end_ns - w.start_ns) / 2;
    Ok(Elapsed {
        estimate_ns: midpoint(after) - midpoint(before),
        minimum_ns: after.start_ns - before.end_ns,
        maximum_ns: after.end_ns - before.start_ns,
    })
}

fn delta(before: u64, after: u64, counter: &'static str) -> Result<u64> {
    after.checked_sub(before).ok_or(Error::CounterReset(counter))
}

fn sum(values: &[u64]) -> Result<u64> {
    values.iter().try_fold(0_u64, |total, value| {
        total.checked_add(*value).ok_or(Error::Overflow("counter delta sum"))
    })
}

fn rate(value: u64, before: &Window, after: &Window) -> Result<CounterRate> {
    let elapsed = elapsed(before, after)?;
    let per_second = |ns| value as f64 / ns as f64 * 1e9;
    Ok(CounterRate {
        delta: value,
        elapsed,
        units_per_second: per_second(elapsed.estimate_ns),
        lower_units_per_second: per_second(elapsed.maximum_ns),
        upper_units_per_second: per_second(elapsed.minimum_ns),
    })
}

fn cpu(value_ns: u64, quantum_ns: u64, before: &Window, after: &Window) -> Result<CpuRate> {
    let elapsed = elapsed(before, after)?;
    Ok(CpuRate {
        cpu_ns: value_ns,
        elapsed,
        cores: value_ns as f64 / elapsed.estimate_ns as f64,
        lower_cores: value_ns as f64 / elapsed.maximum_ns as f64,
        upper_cores: value_ns as f64 / elapsed.minimum_ns as f64,
        counter_quantum_ns: quantum_ns,
    })
}

fn observed<T>(value: &Result<Measured<T>>) -> Result<&Measured<T>> {
    value.as_ref().map_err(Clone::clone)
}

fn process_identity(before: &ProcessSample, after: &ProcessSample) -> Result<()> {
    if before.identity != after.identity || before.units != after.units {
        return Err(Error::IdentityChanged("process or kernel units"));
    }
    Ok(())
}

pub fn process_cpu(before: &ProcessSample, after: &ProcessSample) -> Result<CpuRate> {
    process_identity(before, after)?;
    let old = &before.stat;
    let new = &after.stat;
    let ticks = sum(&[
        delta(old.value.user_ticks, new.value.user_ticks, "process user")?,
        delta(old.value.system_ticks, new.value.system_ticks, "process system")?,
    ])?;
    let quantum = 1_000_000_000_u64.div_ceil(before.units.ticks_per_second());
    cpu(before.units.ticks_to_ns(ticks)?, quantum, &old.window, &new.window)
}

pub fn process_io(before: &ProcessSample, after: &ProcessSample) -> Result<IoRates> {
    process_identity(before, after)?;
    let (old, new) = (observed(&before.io)?, observed(&after.io)?);
    Ok(IoRates {
        read_bytes: rate(
            delta(old.value.read_bytes, new.value.read_bytes, "process read bytes")?,
            &old.window,
            &new.window,
        )?,
        write_bytes: rate(
            delta(old.value.write_bytes, new.value.write_bytes, "process write bytes")?,
            &old.window,
            &new.window,
        )?,
    })
}

fn cgroup_identity(before: &CgroupSample, after: &CgroupSample) -> Result<()> {
    if before.identity != after.identity {
        return Err(Error::IdentityChanged("cgroup"));
    }
    Ok(())
}

pub fn cgroup_cpu(before: &CgroupSample, after: &CgroupSample) -> Result<CpuRate> {
    cgroup_identity(before, after)?;
    let (old, new) = (observed(&before.cpu)?, observed(&after.cpu)?);
    // A rising aggregate must not hide a reset in its constituent counters.
    delta(old.value.user_us, new.value.user_us, "cgroup user")?;
    delta(old.value.system_us, new.value.system_us, "cgroup system")?;
    let ns = delta(old.value.usage_us, new.value.usage_us, "cgroup usage")?
        .checked_mul(1000)
        .ok_or(Error::Overflow("cgroup CPU nanoseconds"))?;
    cpu(ns, 1000, &old.window, &new.window)
}

/// Cumulative throttled microseconds per elapsed second. Not a quota-normalized percent.
pub fn cgroup_throttled(before: &CgroupSample, after: &CgroupSample) -> Result<CounterRate> {
    cgroup_identity(before, after)?;
    let (old, new) = (observed(&before.cpu)?, observed(&after.cpu)?);
    let old_value = old.value.throttled_us.ok_or(Error::Missing("throttled_usec"))?;
    let new_value = new.value.throttled_us.ok_or(Error::Missing("throttled_usec"))?;
    rate(delta(old_value, new_value, "throttled_usec")?, &old.window, &new.window)
}

/// Device additions/removals refuse a delta; an unseen starting counter is not zero.
pub fn cgroup_io(before: &CgroupSample, after: &CgroupSample) -> Result<Vec<DeviceRates>> {
    cgroup_identity(before, after)?;
    let (old, new) = (observed(&before.io)?, observed(&after.io)?);
    elapsed(&old.window, &new.window)?;
    let keys = |values: &[crate::IoDevice]| -> Result<BTreeSet<_>> {
        let keys: BTreeSet<_> = values.iter().map(|d| (d.major, d.minor)).collect();
        if keys.len() != values.len() {
            return Err(Error::Malformed("duplicate IO device"));
        }
        Ok(keys)
    };
    if keys(&old.value)? != keys(&new.value)? {
        return Err(Error::IdentityChanged("IO device set"));
    }
    old.value
        .iter()
        .map(|a| {
            let b = new
                .value
                .iter()
                .find(|b| (a.major, a.minor) == (b.major, b.minor))
                .ok_or(Error::Missing("IO device"))?;
            Ok(DeviceRates {
                major: a.major,
                minor: a.minor,
                bytes: IoRates {
                    read_bytes: rate(
                        delta(a.read_bytes, b.read_bytes, "cgroup read bytes")?,
                        &old.window,
                        &new.window,
                    )?,
                    write_bytes: rate(
                        delta(a.write_bytes, b.write_bytes, "cgroup write bytes")?,
                        &old.window,
                        &new.window,
                    )?,
                },
            })
        })
        .collect()
}

/// Busy CPU excludes idle, iowait and steal. Guest time is already in user/nice.
/// Kernel iowait may regress; it is retained raw and is not used in this busy-time rate.
pub fn host_cpu(before: &HostSample, after: &HostSample) -> Result<CpuRate> {
    if before.boot_id != after.boot_id || before.units != after.units {
        return Err(Error::IdentityChanged("host or kernel units"));
    }
    let (old, new) = (observed(&before.cpu)?, observed(&after.cpu)?);
    let a = &old.value;
    let b = &new.value;
    let ticks = sum(&[
        delta(a.user_ticks, b.user_ticks, "host user")?,
        delta(a.nice_ticks, b.nice_ticks, "host nice")?,
        delta(a.system_ticks, b.system_ticks, "host system")?,
        delta(a.irq_ticks, b.irq_ticks, "host irq")?,
        delta(a.softirq_ticks, b.softirq_ticks, "host softirq")?,
    ])?;
    cpu(
        before.units.ticks_to_ns(ticks)?,
        1_000_000_000_u64.div_ceil(before.units.ticks_per_second()),
        &old.window,
        &new.window,
    )
}

pub fn interface_bytes(
    before: &InterfaceSample,
    after: &InterfaceSample,
) -> Result<InterfaceRates> {
    if before.identity != after.identity {
        return Err(Error::IdentityChanged("interface"));
    }
    let (rx_old, rx_new) = (observed(&before.rx_bytes)?, observed(&after.rx_bytes)?);
    let (tx_old, tx_new) = (observed(&before.tx_bytes)?, observed(&after.tx_bytes)?);
    Ok(InterfaceRates {
        rx_bytes: rate(
            delta(rx_old.value, rx_new.value, "interface RX")?,
            &rx_old.window,
            &rx_new.window,
        )?,
        tx_bytes: rate(
            delta(tx_old.value, tx_new.value, "interface TX")?,
            &tx_old.window,
            &tx_new.window,
        )?,
    })
}
