//! Lightweight, dependency-free system resource sampler for the server process.
//!
//! The sampler reports how much CPU and memory the running server process uses.
//! CPU is normalised to the whole machine (0-100% across all logical cores) and
//! memory is the process working set / resident set plus the machine's total
//! physical memory. Readings are only taken when the UI polls the snapshot, so
//! there is no background timer and no extra wakeups.

use std::time::Instant;

/// Latest resource usage reading for the server process.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ResourceUsage {
    /// Process CPU use as a percentage of total machine capacity (0-100).
    pub cpu_percent: f32,
    /// Resident / working-set memory of this process in bytes.
    pub memory_bytes: u64,
    /// Total physical memory of the machine in bytes (0 if unknown).
    pub memory_total_bytes: u64,
}

impl ResourceUsage {
    /// Process memory as a percentage of total physical memory (0-100).
    pub fn memory_percent(&self) -> f32 {
        if self.memory_total_bytes == 0 {
            return 0.0;
        }
        ((self.memory_bytes as f64 / self.memory_total_bytes as f64) * 100.0) as f32
    }
}

/// Stateful sampler: keeps the previous CPU reading so deltas can be computed.
#[derive(Debug, Default)]
pub struct UsageSampler {
    last: Option<(Instant, u64)>,
}

impl UsageSampler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take a fresh reading. The first call reports 0% CPU (no previous sample).
    pub fn sample(&mut self) -> ResourceUsage {
        let now = Instant::now();
        let cpu_time_ns = platform::process_cpu_time_ns();
        let cpus = std::thread::available_parallelism()
            .map(|count| count.get() as f64)
            .unwrap_or(1.0)
            .max(1.0);

        let mut cpu_percent = 0.0f32;
        if let Some((previous_at, previous_ns)) = self.last {
            let elapsed = now.duration_since(previous_at).as_secs_f64();
            if elapsed >= 0.05 && cpu_time_ns >= previous_ns {
                cpu_percent =
                    cpu_percent_between(previous_ns, cpu_time_ns, elapsed, cpus);
            }
        }
        self.last = Some((now, cpu_time_ns));

        let (memory_bytes, memory_total_bytes) = platform::memory_info();
        ResourceUsage {
            cpu_percent,
            memory_bytes,
            memory_total_bytes,
        }
    }
}

/// CPU percentage from two process CPU-time readings (in nanoseconds) over an
/// interval measured in seconds, relative to `cpus` logical cores.
fn cpu_percent_between(previous_ns: u64, current_ns: u64, elapsed_secs: f64, cpus: f64) -> f32 {
    if elapsed_secs <= 0.0 || cpus <= 0.0 || current_ns < previous_ns {
        return 0.0;
    }
    let cpu_secs = (current_ns - previous_ns) as f64 / 1_000_000_000.0;
    let percent = (cpu_secs / (elapsed_secs * cpus)) * 100.0;
    percent.clamp(0.0, 100.0) as f32
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    impl FileTime {
        fn to_u64(&self) -> u64 {
            ((self.high as u64) << 32) | self.low as u64
        }
    }

    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(
            process: *mut c_void,
            creation_time: *mut FileTime,
            exit_time: *mut FileTime,
            kernel_time: *mut FileTime,
            user_time: *mut FileTime,
        ) -> i32;
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    /// Process kernel + user time in nanoseconds (Windows FILETIME is 100 ns).
    pub fn process_cpu_time_ns() -> u64 {
        unsafe {
            let mut creation = FileTime::default();
            let mut exit = FileTime::default();
            let mut kernel = FileTime::default();
            let mut user = FileTime::default();
            let ok = GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            );
            if ok == 0 {
                return 0;
            }
            kernel
                .to_u64()
                .saturating_add(user.to_u64())
                .saturating_mul(100)
        }
    }

    /// `(process working set bytes, total physical memory bytes)`.
    pub fn memory_info() -> (u64, u64) {
        unsafe {
            let mut counters: ProcessMemoryCounters = std::mem::zeroed();
            counters.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
            let process_bytes = if K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut counters,
                counters.cb,
            ) != 0
            {
                counters.working_set_size as u64
            } else {
                0
            };

            let mut status: MemoryStatusEx = std::mem::zeroed();
            status.length = std::mem::size_of::<MemoryStatusEx>() as u32;
            let total_bytes = if GlobalMemoryStatusEx(&mut status) != 0 {
                status.total_phys
            } else {
                0
            };
            (process_bytes, total_bytes)
        }
    }
}

#[cfg(not(windows))]
mod platform {
    // Linux / Android: read the process's own /proc entries. USER_HZ is 100 on
    // Linux and Android, so one tick is 10 ms (10,000,000 ns).
    const NANOS_PER_TICK: u64 = 10_000_000;

    pub fn process_cpu_time_ns() -> u64 {
        let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
            return 0;
        };
        // Field 2 (`comm`) may contain spaces or parentheses; skip past the
        // final ')' so the remaining fields line up: state is field 3, so
        // utime (field 14) is index 11 and stime (field 15) is index 12.
        let Some(close) = stat.rfind(')') else {
            return 0;
        };
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        let utime = fields
            .get(11)
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        let stime = fields
            .get(12)
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        utime
            .saturating_add(stime)
            .saturating_mul(NANOS_PER_TICK)
    }

    /// `(process resident set bytes, total physical memory bytes)`.
    pub fn memory_info() -> (u64, u64) {
        let process_bytes = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status.lines().find_map(|line| {
                    let rest = line.strip_prefix("VmRSS:")?;
                    let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                    Some(kb.saturating_mul(1024))
                })
            })
            .unwrap_or(0);

        let total_bytes = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|info| {
                info.lines().find_map(|line| {
                    let rest = line.strip_prefix("MemTotal:")?;
                    let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                    Some(kb.saturating_mul(1024))
                })
            })
            .unwrap_or(0);

        (process_bytes, total_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_percent_uses_delta_over_elapsed_and_cores() {
        // 0.5 s of CPU used during 1 s on one core -> 50%.
        assert!((cpu_percent_between(0, 500_000_000, 1.0, 1.0) - 50.0).abs() < 0.01);
        // Same work spread across four cores -> 12.5% of the machine.
        assert!((cpu_percent_between(0, 500_000_000, 1.0, 4.0) - 12.5).abs() < 0.01);
        // Saturated machine is clamped to 100%.
        assert_eq!(cpu_percent_between(0, 4_000_000_000, 1.0, 1.0), 100.0);
        // Bad inputs are safe.
        assert_eq!(cpu_percent_between(500, 100, 1.0, 1.0), 0.0);
        assert_eq!(cpu_percent_between(0, 100, 0.0, 1.0), 0.0);
    }

    #[test]
    fn sampler_reports_plausible_values() {
        let mut sampler = UsageSampler::new();
        let usage = sampler.sample();
        assert!((0.0..=100.0).contains(&usage.cpu_percent));
        assert!((0.0..=100.0).contains(&usage.memory_percent()));
        if usage.memory_total_bytes > 0 {
            assert!(usage.memory_bytes <= usage.memory_total_bytes);
        }
    }
}
