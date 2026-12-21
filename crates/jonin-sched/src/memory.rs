use std::env;
use std::time::{Duration, Instant};

use crate::scheduler::{Bucket, MemoryPressure};
use crate::weights::{HEAVY_CUTOFF_MS, MEDIUM_CUTOFF_MS};

pub const HEAVY_RSS_BYTES: u64 = 512 * 1024 * 1024;
pub const MEDIUM_RSS_BYTES: u64 = 128 * 1024 * 1024;
pub const DEFAULT_YELLOW_PCT: u32 = 80;
pub const DEFAULT_RED_PCT: u32 = 92;
pub const DEFAULT_YELLOW_AVAIL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const DEFAULT_RED_AVAIL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemMemory {
    pub used_pct: u32,
    pub total_bytes: u64,
    pub avail_bytes: u64,
}

/// Classify an edge into a memory bucket from prior peak RSS or duration fallback.
pub fn bucket_for_edge(peak_rss_bytes: u64, prev_elapsed_ms: i64) -> Bucket {
    if peak_rss_bytes >= HEAVY_RSS_BYTES || prev_elapsed_ms >= HEAVY_CUTOFF_MS {
        Bucket::Heavy
    } else if peak_rss_bytes >= MEDIUM_RSS_BYTES || prev_elapsed_ms >= MEDIUM_CUTOFF_MS {
        Bucket::Medium
    } else {
        Bucket::Light
    }
}

pub fn classify_pressure(
    mem: SystemMemory,
    yellow_pct: u32,
    yellow_avail_bytes: u64,
    red_pct: u32,
    red_avail_bytes: u64,
) -> MemoryPressure {
    if mem.used_pct >= red_pct && mem.avail_bytes < red_avail_bytes {
        MemoryPressure::Red
    } else if mem.used_pct >= yellow_pct && mem.avail_bytes < yellow_avail_bytes {
        MemoryPressure::Yellow
    } else {
        MemoryPressure::Green
    }
}

/// Rate limited OS memory pressure sampler for the scheduler loop.
pub struct MemoryMonitor {
    yellow_pct: u32,
    yellow_avail_bytes: u64,
    red_pct: u32,
    red_avail_bytes: u64,
    override_pressure: Option<MemoryPressure>,
    last_sample: Option<Instant>,
    cached: MemoryPressure,
}

impl Default for MemoryMonitor {
    fn default() -> Self {
        Self::new(
            DEFAULT_YELLOW_PCT,
            DEFAULT_YELLOW_AVAIL_BYTES,
            DEFAULT_RED_PCT,
            DEFAULT_RED_AVAIL_BYTES,
        )
    }
}

impl MemoryMonitor {
    pub fn new(
        yellow_pct: u32,
        yellow_avail_bytes: u64,
        red_pct: u32,
        red_avail_bytes: u64,
    ) -> Self {
        let override_pressure = env::var("JONIN_MEMORY_PRESSURE").ok().and_then(|v| {
            match v.to_ascii_lowercase().as_str() {
                "green" => Some(MemoryPressure::Green),
                "yellow" => Some(MemoryPressure::Yellow),
                "red" => Some(MemoryPressure::Red),
                _ => None,
            }
        });
        Self {
            yellow_pct,
            yellow_avail_bytes,
            red_pct,
            red_avail_bytes,
            override_pressure,
            last_sample: None,
            cached: override_pressure.unwrap_or(MemoryPressure::Green),
        }
    }

    pub fn sample(&mut self) -> MemoryPressure {
        if let Some(forced) = self.override_pressure {
            return forced;
        }
        let now = Instant::now();
        if let Some(prev) = self.last_sample {
            if now.duration_since(prev) < SAMPLE_INTERVAL {
                return self.cached;
            }
        }
        self.last_sample = Some(now);
        if let Some(mem) = sample_system_memory() {
            self.cached = classify_pressure(
                mem,
                self.yellow_pct,
                self.yellow_avail_bytes,
                self.red_pct,
                self.red_avail_bytes,
            );
        }
        self.cached
    }
}

#[cfg(windows)]
pub fn sample_system_memory() -> Option<SystemMemory> {
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }

    extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }

    let mut status = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        ..MemoryStatusEx::default()
    };
    // SAFETY: `status` is initialized with its exact byte length in `dw_length`.
    let ok = unsafe { GlobalMemoryStatusEx(&raw mut status) };
    (ok != 0).then_some(SystemMemory {
        used_pct: status.dw_memory_load,
        total_bytes: status.ull_total_phys,
        avail_bytes: status.ull_avail_phys,
    })
}

#[cfg(target_os = "linux")]
pub fn sample_system_memory() -> Option<SystemMemory> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut total_kib = 0u64;
    let mut avail_kib = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest.split_whitespace().next()?.parse().ok()?;
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kib = rest.split_whitespace().next()?.parse().ok()?;
        }
    }
    if total_kib == 0 {
        return None;
    }
    let used_kib = total_kib.saturating_sub(avail_kib);
    let used_pct = ((used_kib * 100) / total_kib) as u32;
    Some(SystemMemory {
        used_pct,
        total_bytes: total_kib * 1024,
        avail_bytes: avail_kib * 1024,
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn sample_system_memory() -> Option<SystemMemory> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_pressure_thresholds_and_buckets() {
        let gib = 1024 * 1024 * 1024;
        let classify = |used_pct, avail_gib| {
            classify_pressure(
                SystemMemory {
                    used_pct,
                    total_bytes: 64 * gib,
                    avail_bytes: avail_gib * gib,
                },
                DEFAULT_YELLOW_PCT,
                DEFAULT_YELLOW_AVAIL_BYTES,
                DEFAULT_RED_PCT,
                DEFAULT_RED_AVAIL_BYTES,
            )
        };
        assert_eq!(classify(40, 38), MemoryPressure::Green);
        // High percentage with plenty of free RAM stays Green on large hosts.
        assert_eq!(classify(85, 10), MemoryPressure::Green);
        assert_eq!(classify(DEFAULT_YELLOW_PCT, 4), MemoryPressure::Yellow);
        assert_eq!(classify(DEFAULT_RED_PCT, 4), MemoryPressure::Yellow);
        assert_eq!(classify(DEFAULT_RED_PCT, 1), MemoryPressure::Red);
        assert_eq!(bucket_for_edge(HEAVY_RSS_BYTES, 100), Bucket::Heavy);
        assert_eq!(bucket_for_edge(0, HEAVY_CUTOFF_MS), Bucket::Heavy);
        assert_eq!(bucket_for_edge(MEDIUM_RSS_BYTES, 100), Bucket::Medium);
        assert_eq!(bucket_for_edge(0, 50), Bucket::Light);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn sample_system_memory_returns_nonzero_totals() {
        let mem = sample_system_memory().expect("system memory");
        assert!(mem.total_bytes > 0);
        assert!(mem.used_pct <= 100);
    }
}
