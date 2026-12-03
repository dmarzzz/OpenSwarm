//! Strict, bounded parsers for the documented Linux counter files.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    CgroupCpu, Error, HostCpu, HostMemory, IoDevice, LeafCpuMax, MemoryStat, Pressure,
    PressureLine, ProcessIo, ProcessStat, ResourceLimit, Result, MAX_CPUS, MAX_DEVICES,
    MAX_FILE_BYTES, MAX_KEYS, MAX_LINES,
};

fn lines(text: &str) -> Result<Vec<&str>> {
    if text.len() > MAX_FILE_BYTES {
        return Err(Error::Limit("file bytes"));
    }
    if text.contains('\0') {
        return Err(Error::Malformed("NUL in counter file"));
    }
    let lines: Vec<_> = text.lines().take(MAX_LINES + 1).collect();
    if lines.len() > MAX_LINES {
        return Err(Error::Limit("file lines"));
    }
    Ok(lines)
}

fn integer(text: &str) -> Result<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Malformed("unsigned counter"));
    }
    text.parse().map_err(|_| Error::Overflow("unsigned counter"))
}

fn key(text: &str) -> Result<()> {
    if text.is_empty() ||
        text.len() > 64 ||
        !text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
    {
        return Err(Error::Malformed("counter key"));
    }
    Ok(())
}

fn required(map: &BTreeMap<String, u64>, name: &'static str) -> Result<u64> {
    map.get(name).copied().ok_or(Error::Missing(name))
}

fn pairs(text: &str, colon: bool) -> Result<BTreeMap<String, u64>> {
    let mut result = BTreeMap::new();
    for line in lines(text)? {
        let fields: Vec<_> = line.split_whitespace().take(3).collect();
        if fields.len() != 2 {
            return Err(Error::Malformed("key/value line"));
        }
        let name = if colon {
            fields[0].strip_suffix(':').ok_or(Error::Malformed("counter colon"))?
        } else {
            fields[0]
        };
        key(name)?;
        if result.insert(name.to_owned(), integer(fields[1])?).is_some() {
            return Err(Error::Malformed("duplicate counter"));
        }
        if result.len() > MAX_KEYS {
            return Err(Error::Limit("counter keys"));
        }
    }
    Ok(result)
}

pub fn scalar(text: &str) -> Result<u64> {
    lines(text)?;
    integer(text.trim())
}

/// A memory/pids leaf limit. Only literal `max` is known unlimited.
pub fn resource_limit(text: &str) -> Result<ResourceLimit> {
    lines(text)?;
    if text.trim() == "max" {
        Ok(ResourceLimit::Unlimited)
    } else {
        integer(text.trim()).map(ResourceLimit::Value)
    }
}

pub fn boot_id(text: &str) -> Result<String> {
    lines(text)?;
    let text = text.trim();
    if text.len() != 36 ||
        !text.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return Err(Error::Malformed("boot ID"));
    }
    Ok(text.to_ascii_lowercase())
}

pub fn process_stat(text: &str) -> Result<ProcessStat> {
    process_stat_bytes(text.as_bytes())
}

/// Parse stat without interpreting the process name. Linux permits non-UTF-8 bytes in comm;
/// only the PID and fields after its final ')' are text. Invalid numeric bytes still fail.
pub fn process_stat_bytes(bytes: &[u8]) -> Result<ProcessStat> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(Error::Limit("file bytes"));
    }
    if bytes.contains(&0) {
        return Err(Error::Malformed("NUL in counter file"));
    }
    if bytes.split_inclusive(|b| *b == b'\n').take(MAX_LINES + 1).count() > MAX_LINES {
        return Err(Error::Limit("file lines"));
    }
    let begin =
        bytes.windows(2).position(|b| b == b" (").ok_or(Error::Malformed("process stat comm"))?;
    // comm can contain spaces, newlines and ')' characters. Its last ')' precedes the fields.
    let end =
        bytes.iter().rposition(|b| *b == b')').ok_or(Error::Malformed("process stat comm"))?;
    if end < begin + 2 {
        return Err(Error::Malformed("process stat comm"));
    }
    let pid =
        std::str::from_utf8(&bytes[..begin]).map_err(|_| Error::Malformed("process stat PID"))?;
    let pid = integer(pid)?.try_into().map_err(|_| Error::Overflow("PID"))?;
    if pid == 0 {
        return Err(Error::Malformed("PID"));
    }
    let tail = std::str::from_utf8(&bytes[end + 1..])
        .map_err(|_| Error::Malformed("process stat fields"))?;
    let fields: Vec<_> = tail.split_whitespace().take(129).collect();
    if fields.len() < 22 {
        return Err(Error::Missing("process stat fields"));
    }
    if fields.len() > 128 {
        return Err(Error::Limit("process stat fields"));
    }
    if fields[0].len() != 1 || !fields[0].as_bytes()[0].is_ascii_alphabetic() {
        return Err(Error::Malformed("process state"));
    }
    let threads = integer(fields[17])?;
    if threads == 0 {
        return Err(Error::Malformed("process thread count"));
    }
    Ok(ProcessStat {
        pid,
        start_ticks: integer(fields[19])?,
        user_ticks: integer(fields[11])?,
        system_ticks: integer(fields[12])?,
        threads,
        virtual_bytes: integer(fields[20])?,
        rss_pages: integer(fields[21])?,
    })
}

pub fn process_io(text: &str) -> Result<ProcessIo> {
    let map = pairs(text, true)?;
    Ok(ProcessIo {
        read_chars: required(&map, "rchar")?,
        write_chars: required(&map, "wchar")?,
        read_calls: required(&map, "syscr")?,
        write_calls: required(&map, "syscw")?,
        read_bytes: required(&map, "read_bytes")?,
        write_bytes: required(&map, "write_bytes")?,
        cancelled_write_bytes: required(&map, "cancelled_write_bytes")?,
    })
}

pub fn cgroup_cpu(text: &str) -> Result<CgroupCpu> {
    let map = pairs(text, false)?;
    let optional =
        ["nr_periods", "nr_throttled", "throttled_usec"].map(|name| map.get(name).copied());
    if optional.iter().any(Option::is_some) && optional.iter().any(Option::is_none) {
        return Err(Error::Missing("complete throttle counters"));
    }
    Ok(CgroupCpu {
        usage_us: required(&map, "usage_usec")?,
        user_us: required(&map, "user_usec")?,
        system_us: required(&map, "system_usec")?,
        periods: optional[0],
        throttled_periods: optional[1],
        throttled_us: optional[2],
    })
}

pub fn leaf_cpu_max(text: &str) -> Result<LeafCpuMax> {
    lines(text)?;
    let fields: Vec<_> = text.split_whitespace().take(3).collect();
    if fields.len() != 2 {
        return Err(Error::Malformed("cpu.max"));
    }
    let quota_us = if fields[0] == "max" { None } else { Some(integer(fields[0])?) };
    let period_us = integer(fields[1])?;
    if quota_us == Some(0) || period_us == 0 {
        return Err(Error::Malformed("cpu.max zero"));
    }
    Ok(LeafCpuMax { quota_us, period_us })
}

pub fn effective_cpuset(text: &str) -> Result<Vec<u32>> {
    lines(text)?;
    let text = text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut cpus = BTreeSet::new();
    for range in text.split(',') {
        let (start, end) = match range.split_once('-') {
            Some((start, end)) => (integer(start)?, integer(end)?),
            None => {
                let cpu = integer(range)?;
                (cpu, cpu)
            }
        };
        if end < start {
            return Err(Error::Malformed("reversed cpuset range"));
        }
        if end >= MAX_CPUS as u64 {
            return Err(Error::Limit("CPU identifier"));
        }
        for cpu in start..=end {
            if !cpus.insert(cpu as u32) {
                return Err(Error::Malformed("overlapping cpuset"));
            }
        }
    }
    Ok(cpus.into_iter().collect())
}

fn percent(text: &str) -> Result<f64> {
    let Some((whole, fraction)) = text.split_once('.') else {
        return Err(Error::Malformed("PSI percent"));
    };
    if fraction.len() != 2 {
        return Err(Error::Malformed("PSI percent precision"));
    }
    let fraction = integer(fraction)?;
    let hundredths = integer(whole)?
        .checked_mul(100)
        .and_then(|value| value.checked_add(fraction))
        .ok_or(Error::Overflow("PSI percent"))?;
    if hundredths > 10_000 {
        return Err(Error::Malformed("PSI percent range"));
    }
    Ok(hundredths as f64 / 100.0)
}

pub fn pressure(text: &str) -> Result<Pressure> {
    let mut some = None;
    let mut full = None;
    for line in lines(text)? {
        let fields: Vec<_> = line.split_whitespace().take(6).collect();
        if fields.len() != 5 {
            return Err(Error::Malformed("PSI fields"));
        }
        let mut values = BTreeMap::new();
        for field in &fields[1..] {
            let (key, value) = field.split_once('=').ok_or(Error::Malformed("PSI field"))?;
            if !["avg10", "avg60", "avg300", "total"].contains(&key) ||
                values.insert(key, value).is_some()
            {
                return Err(Error::Malformed("PSI key"));
            }
        }
        let get = |key| values.get(key).copied().ok_or(Error::Missing("PSI field"));
        let value = PressureLine {
            avg10_percent: percent(get("avg10")?)?,
            avg60_percent: percent(get("avg60")?)?,
            avg300_percent: percent(get("avg300")?)?,
            total_us: integer(get("total")?)?,
        };
        let slot = match fields[0] {
            "some" => &mut some,
            "full" => &mut full,
            _ => return Err(Error::Malformed("PSI scope")),
        };
        if slot.replace(value).is_some() {
            return Err(Error::Malformed("duplicate PSI scope"));
        }
    }
    Ok(Pressure { some: some.ok_or(Error::Missing("PSI some"))?, full })
}

pub fn memory_stat(text: &str) -> Result<MemoryStat> {
    let counters = pairs(text, false)?;
    Ok(MemoryStat {
        anon_bytes: required(&counters, "anon")?,
        file_bytes: required(&counters, "file")?,
        counters,
    })
}

pub fn cgroup_io(text: &str) -> Result<Vec<IoDevice>> {
    let mut result = BTreeMap::new();
    for line in lines(text)? {
        let mut fields = line.split_whitespace();
        let device = fields.next().ok_or(Error::Malformed("IO device"))?;
        let (major, minor) = device.split_once(':').ok_or(Error::Malformed("IO device"))?;
        let major: u32 = integer(major)?.try_into().map_err(|_| Error::Overflow("IO major"))?;
        let minor: u32 = integer(minor)?.try_into().map_err(|_| Error::Overflow("IO minor"))?;
        let mut map = BTreeMap::new();
        for field in fields {
            let (name, value) = field.split_once('=').ok_or(Error::Malformed("IO counter"))?;
            key(name)?;
            if map.insert(name.to_owned(), integer(value)?).is_some() {
                return Err(Error::Malformed("duplicate IO counter"));
            }
            if map.len() > MAX_KEYS {
                return Err(Error::Limit("IO keys"));
            }
        }
        let value = IoDevice {
            major,
            minor,
            read_bytes: required(&map, "rbytes")?,
            write_bytes: required(&map, "wbytes")?,
            read_ios: required(&map, "rios")?,
            write_ios: required(&map, "wios")?,
            discard_bytes: map.get("dbytes").copied(),
            discard_ios: map.get("dios").copied(),
        };
        if result.insert((major, minor), value).is_some() {
            return Err(Error::Malformed("duplicate IO device"));
        }
        if result.len() > MAX_DEVICES {
            return Err(Error::Limit("IO devices"));
        }
    }
    Ok(result.into_values().collect())
}

pub fn host_cpu(text: &str) -> Result<HostCpu> {
    let mut aggregate = None;
    for line in lines(text)? {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("cpu") {
            continue;
        }
        if aggregate.is_some() {
            return Err(Error::Malformed("duplicate aggregate CPU"));
        }
        let fields: Vec<_> = fields.take(11).collect();
        if fields.len() != 10 {
            return Err(Error::Malformed("aggregate CPU fields"));
        }
        let values: Vec<_> = fields.into_iter().map(integer).collect::<Result<_>>()?;
        aggregate = Some(HostCpu {
            user_ticks: values[0],
            nice_ticks: values[1],
            system_ticks: values[2],
            idle_ticks: values[3],
            iowait_ticks: values[4],
            irq_ticks: values[5],
            softirq_ticks: values[6],
            steal_ticks: values[7],
            guest_ticks: values[8],
            guest_nice_ticks: values[9],
        });
    }
    aggregate.ok_or(Error::Missing("aggregate CPU"))
}

pub fn host_memory(text: &str) -> Result<HostMemory> {
    let mut counters = BTreeMap::new();
    for line in lines(text)? {
        let fields: Vec<_> = line.split_whitespace().take(4).collect();
        if !(2..=3).contains(&fields.len()) {
            return Err(Error::Malformed("meminfo fields"));
        }
        let name = fields[0].strip_suffix(':').ok_or(Error::Malformed("meminfo key"))?;
        // meminfo includes Active(anon), Inactive(file), etc.; cgroup key syntax is narrower.
        if let Some((base, category)) = name.split_once('(') {
            key(base)?;
            key(category.strip_suffix(')').ok_or(Error::Malformed("meminfo category"))?)?;
        } else {
            key(name)?;
        }
        let raw = integer(fields[1])?;
        // Linux's historical kB spelling means 1024 bytes. Unitless hugepage counts stay separate.
        let value = if fields.len() == 3 {
            if fields[2] != "kB" {
                return Err(Error::Malformed("meminfo unit"));
            }
            Some(raw.checked_mul(1024).ok_or(Error::Overflow("meminfo bytes"))?)
        } else {
            None
        };
        if counters.insert(name.to_owned(), value).is_some() {
            return Err(Error::Malformed("duplicate meminfo key"));
        }
        if counters.len() > MAX_KEYS {
            return Err(Error::Limit("meminfo keys"));
        }
    }
    let get = |name: &'static str| {
        counters
            .get(name)
            .copied()
            .ok_or(Error::Missing(name))?
            .ok_or(Error::Malformed("meminfo byte unit missing"))
    };
    Ok(HostMemory {
        total_bytes: get("MemTotal")?,
        free_bytes: get("MemFree")?,
        available_bytes: get("MemAvailable")?,
        buffers_bytes: get("Buffers")?,
        cached_bytes: get("Cached")?,
        swap_total_bytes: get("SwapTotal")?,
        swap_free_bytes: get("SwapFree")?,
    })
}
