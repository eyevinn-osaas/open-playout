//! Process resource sampler for the monitor page: CPU and memory of this container.
//!
//! Reads cgroup v2 (`cpu.stat`, `memory.current`, `memory.max`, `cpu.max`), then cgroup v1, then
//! falls back to `/proc/self` (process CPU time and RSS). On platforms without them (macOS
//! development) the series stay empty. CPU is a percentage of one core (200 = two busy cores).

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Sampling period and history length (5 minutes).
pub const INTERVAL: Duration = Duration::from_secs(2);
const HISTORY: usize = 150;

#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
pub struct Sample {
    /// Unix seconds.
    pub t: u64,
    /// CPU use in percent of one core since the previous sample.
    pub cpu_pct: f64,
    /// Resident memory (cgroup `memory.current` or process RSS) in bytes.
    pub mem_bytes: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Limits {
    /// Memory limit in bytes, if one is set.
    pub mem_limit_bytes: Option<u64>,
    /// CPU limit in cores (cgroup `cpu.max`), if one is set.
    pub cpu_limit_cores: Option<f64>,
}

#[derive(Clone, Default)]
pub struct Sampler {
    samples: Arc<Mutex<VecDeque<Sample>>>,
    limits: Arc<Mutex<Limits>>,
}

impl Sampler {
    pub fn snapshot(&self) -> (Vec<Sample>, Limits) {
        let s = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        let l = self.limits.lock().unwrap_or_else(|e| e.into_inner());
        (s.iter().copied().collect(), l.clone())
    }

    /// Starts the background sampling task (no-op without a Tokio runtime).
    pub fn spawn(&self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let me = self.clone();
        rt.spawn(async move {
            let mut prev: Option<(Instant, f64)> = None; // (when, cpu seconds)
            let mut tick = tokio::time::interval(INTERVAL);
            loop {
                tick.tick().await;
                let (cpu_s, mem, limits) = tokio::task::spawn_blocking(read_now).await.unwrap_or((
                    None,
                    None,
                    Limits::default(),
                ));
                *me.limits.lock().unwrap_or_else(|e| e.into_inner()) = limits;
                let now = Instant::now();
                if let (Some(cpu_s), Some(mem)) = (cpu_s, mem) {
                    if let Some((t0, c0)) = prev {
                        let dt = now.duration_since(t0).as_secs_f64();
                        if dt > 0.0 {
                            let cpu_pct = ((cpu_s - c0) / dt * 100.0).max(0.0);
                            let t = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            let mut q = me.samples.lock().unwrap_or_else(|e| e.into_inner());
                            q.push_back(Sample {
                                t,
                                cpu_pct: (cpu_pct * 10.0).round() / 10.0,
                                mem_bytes: mem,
                            });
                            while q.len() > HISTORY {
                                q.pop_front();
                            }
                        }
                    }
                    prev = Some((now, cpu_s));
                }
            }
        });
    }
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// `usage_usec <n>` from a cgroup v2 `cpu.stat`, in seconds.
pub(crate) fn parse_cpu_stat_usage(s: &str) -> Option<f64> {
    s.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|us| us as f64 / 1e6)
}

/// A cgroup number that may be `max` (= no limit).
pub(crate) fn parse_limit(s: &str) -> Option<u64> {
    let v = s.trim();
    if v == "max" {
        return None;
    }
    // cgroup v1 reports "no limit" as a huge number (about 2^63).
    v.parse::<u64>().ok().filter(|n| *n < (1u64 << 60))
}

/// `cpu.max` = `<quota|max> <period>`; cores = quota / period.
pub(crate) fn parse_cpu_max(s: &str) -> Option<f64> {
    let mut it = s.split_whitespace();
    let quota = it.next()?;
    let period: f64 = it.next()?.parse().ok()?;
    if quota == "max" || period <= 0.0 {
        return None;
    }
    Some(quota.parse::<f64>().ok()? / period)
}

/// `VmRSS:   12345 kB` of `/proc/self/status`, in bytes.
pub(crate) fn parse_vm_rss(s: &str) -> Option<u64> {
    s.lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse::<u64>().ok())
        .map(|kb| kb * 1024)
}

/// utime + stime (clock ticks, fields 14 and 15) of `/proc/self/stat`, in seconds.
pub(crate) fn parse_proc_stat_cpu(s: &str, ticks_per_s: f64) -> Option<f64> {
    // The command name (field 2) is in parentheses and may contain spaces.
    let rest = s.rsplit_once(')')?.1;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let (u, k) = (
        f.get(11)?.parse::<f64>().ok()?,
        f.get(12)?.parse::<f64>().ok()?,
    );
    Some((u + k) / ticks_per_s)
}

/// (cpu seconds, memory bytes, limits) right now.
fn read_now() -> (Option<f64>, Option<u64>, Limits) {
    let mut limits = Limits::default();
    // cgroup v2
    if let (Some(cpu), Some(mem)) = (
        read("/sys/fs/cgroup/cpu.stat").and_then(|s| parse_cpu_stat_usage(&s)),
        read("/sys/fs/cgroup/memory.current").and_then(|s| s.trim().parse::<u64>().ok()),
    ) {
        limits.mem_limit_bytes = read("/sys/fs/cgroup/memory.max").and_then(|s| parse_limit(&s));
        limits.cpu_limit_cores = read("/sys/fs/cgroup/cpu.max").and_then(|s| parse_cpu_max(&s));
        return (Some(cpu), Some(mem), limits);
    }
    // cgroup v1
    if let (Some(cpu_ns), Some(mem)) = (
        read("/sys/fs/cgroup/cpuacct/cpuacct.usage").and_then(|s| s.trim().parse::<f64>().ok()),
        read("/sys/fs/cgroup/memory/memory.usage_in_bytes")
            .and_then(|s| s.trim().parse::<u64>().ok()),
    ) {
        limits.mem_limit_bytes =
            read("/sys/fs/cgroup/memory/memory.limit_in_bytes").and_then(|s| parse_limit(&s));
        return (Some(cpu_ns / 1e9), Some(mem), limits);
    }
    // process only
    // SAFETY: sysconf has no preconditions.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let cpu = read("/proc/self/stat").and_then(|s| parse_proc_stat_cpu(&s, ticks.max(1.0)));
    let mem = read("/proc/self/status").and_then(|s| parse_vm_rss(&s));
    (cpu, mem, limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cgroup_and_proc_files() {
        assert_eq!(
            parse_cpu_stat_usage("usage_usec 2500000\nuser_usec 1\n"),
            Some(2.5)
        );
        assert_eq!(parse_cpu_stat_usage("user_usec 1\n"), None);
        assert_eq!(parse_limit("max\n"), None);
        assert_eq!(parse_limit("1073741824\n"), Some(1 << 30));
        assert_eq!(parse_limit("9223372036854771712"), None);
        assert_eq!(parse_cpu_max("200000 100000\n"), Some(2.0));
        assert_eq!(parse_cpu_max("max 100000"), None);
        assert_eq!(
            parse_vm_rss("Name:\tx\nVmRSS:\t   2048 kB\n"),
            Some(2048 * 1024)
        );
        // utime=300 stime=100 at 100 Hz = 4 s; the name contains a space and a parenthesis
        let stat = "1 (a b) c) S 0 0 0 0 0 0 0 0 0 0 300 100 0 0 20 0 1 0 5 6 7";
        assert_eq!(parse_proc_stat_cpu(stat, 100.0), Some(4.0));
    }
}
