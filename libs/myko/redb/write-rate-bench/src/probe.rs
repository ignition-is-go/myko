//! What the operating system saw: CPU, memory, and traffic on the data disk.

use std::{fs, path::Path, time::Duration};

use crate::BenchError;

/// `/proc/diskstats` counters for the partition or disk that holds the data.
#[derive(Clone, Copy, Default)]
pub struct Disk {
    pub read_bytes: u64,
    pub written_bytes: u64,
    pub writes: u64,
    pub flushes: u64,
}

impl Disk {
    pub fn read(device: &str) -> Result<Self, BenchError> {
        let text = fs::read_to_string("/proc/diskstats")?;
        let fields = text
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>())
            .find(|fields| fields.get(2) == Some(&device))
            .ok_or_else(|| format!("no disk named {device}"))?;
        let field = |index: usize| -> Result<u64, BenchError> {
            Ok(fields.get(index).ok_or("short diskstats line")?.parse()?)
        };
        Ok(Self {
            read_bytes: field(5)? * 512,
            written_bytes: field(9)? * 512,
            writes: field(7)?,
            flushes: field(18)?,
        })
    }

    pub fn since(self, before: Self) -> Self {
        Self {
            read_bytes: self.read_bytes - before.read_bytes,
            written_bytes: self.written_bytes - before.written_bytes,
            writes: self.writes - before.writes,
            flushes: self.flushes - before.flushes,
        }
    }
}

pub fn cpu() -> Result<Duration, BenchError> {
    let stat = fs::read_to_string("/proc/self/stat")?;
    let fields: Vec<&str> = stat
        .rsplit(')')
        .next()
        .ok_or("no stat fields")?
        .split_whitespace()
        .collect();
    let ticks = fields[11].parse::<u64>()? + fields[12].parse::<u64>()?;
    Ok(Duration::from_millis(ticks * 10))
}

fn labeled(path: &str, label: &str) -> Result<u64, BenchError> {
    let text = fs::read_to_string(path)?;
    let line = text
        .lines()
        .find(|line| line.starts_with(label))
        .ok_or_else(|| format!("no {label} in {path}"))?;
    Ok(line.split_whitespace().nth(1).ok_or("no value")?.parse()?)
}

pub fn peak_memory_mib() -> Result<u64, BenchError> {
    Ok(labeled("/proc/self/status", "VmHWM:")? / 1024)
}

pub fn written_by_this_process() -> Result<u64, BenchError> {
    labeled("/proc/self/io", "write_bytes:")
}

pub fn file_bytes(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |metadata| metadata.len())
}

/// Compilers running anywhere on the machine, which compete for CPU and disk.
pub fn compilers() -> usize {
    fs::read_dir("/proc").map_or(0, |entries| {
        entries
            .flatten()
            .filter_map(|entry| fs::read_to_string(entry.path().join("comm")).ok())
            .filter(|name| matches!(name.trim(), "rustc" | "ld.lld" | "mold" | "cc1plus"))
            .count()
    })
}
