use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// Linux reports process CPU time in USER_HZ ticks, which the kernel ABI fixes
/// at 100 per second for user space.
const USER_HZ: f64 = 100.0;

/// One read of the process counters. Every field is `None` where the platform
/// has no `/proc` or a file could not be read.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct ProcessSample {
    pub rss_bytes: Option<u64>,
    pub peak_rss_bytes: Option<u64>,
    pub cpu_seconds: Option<f64>,
    pub threads: Option<u64>,
    pub open_fds: Option<u64>,
}

impl ProcessSample {
    pub fn read() -> Self {
        let status = std::fs::read_to_string("/proc/self/status").ok();
        let stat = std::fs::read_to_string("/proc/self/stat").ok();
        let open_fds = std::fs::read_dir("/proc/self/fd")
            .ok()
            .map(|entries| entries.count() as u64);
        Self {
            rss_bytes: status
                .as_deref()
                .and_then(|text| status_kib(text, "VmRSS:")),
            peak_rss_bytes: status
                .as_deref()
                .and_then(|text| status_kib(text, "VmHWM:")),
            cpu_seconds: stat.as_deref().and_then(cpu_seconds_from_stat),
            threads: status
                .as_deref()
                .and_then(|text| status_value(text, "Threads:")),
            open_fds,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeSample {
    pub workers: Option<usize>,
    pub alive_tasks: Option<usize>,
    pub global_queue_depth: Option<usize>,
}

impl RuntimeSample {
    pub fn read() -> Self {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let metrics = handle.metrics();
                Self {
                    workers: Some(metrics.num_workers()),
                    alive_tasks: Some(metrics.num_alive_tasks()),
                    global_queue_depth: Some(metrics.global_queue_depth()),
                }
            }
            Err(_) => Self::default(),
        }
    }
}

fn status_value(status: &str, key: &str) -> Option<u64> {
    let line = status.lines().find(|line| line.starts_with(key))?;
    line[key.len()..].split_whitespace().next()?.parse().ok()
}

fn status_kib(status: &str, key: &str) -> Option<u64> {
    status_value(status, key).map(|kib| kib * 1024)
}

/// utime and stime are fields 14 and 15 of /proc/self/stat. The command name
/// in field 2 can hold spaces, so the count starts after its closing paren.
fn cpu_seconds_from_stat(stat: &str) -> Option<f64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) as f64 / USER_HZ)
}

pub(super) fn render_gauges(out: &mut String, uptime: Duration) {
    let process = ProcessSample::read();
    let runtime = RuntimeSample::read();
    let mut gauge = |name: &str, kind: &str, help: &str, value: Option<f64>| {
        if let Some(value) = value {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            let _ = writeln!(out, "{name} {value}");
        }
    };
    gauge(
        "marquee_process_uptime_seconds",
        "gauge",
        "Seconds since profiling started.",
        Some(uptime.as_secs_f64()),
    );
    gauge(
        "marquee_process_resident_memory_bytes",
        "gauge",
        "Resident set size.",
        process.rss_bytes.map(|value| value as f64),
    );
    gauge(
        "marquee_process_resident_memory_peak_bytes",
        "gauge",
        "Peak resident set size since start.",
        process.peak_rss_bytes.map(|value| value as f64),
    );
    gauge(
        "marquee_process_cpu_seconds_total",
        "counter",
        "User and system CPU time.",
        process.cpu_seconds,
    );
    gauge(
        "marquee_process_threads",
        "gauge",
        "Operating system threads, including Tokio blocking threads.",
        process.threads.map(|value| value as f64),
    );
    gauge(
        "marquee_process_open_fds",
        "gauge",
        "Open file descriptors.",
        process.open_fds.map(|value| value as f64),
    );
    gauge(
        "marquee_tokio_workers",
        "gauge",
        "Tokio worker threads.",
        runtime.workers.map(|value| value as f64),
    );
    gauge(
        "marquee_tokio_alive_tasks",
        "gauge",
        "Tokio tasks that are spawned and not yet finished.",
        runtime.alive_tasks.map(|value| value as f64),
    );
    gauge(
        "marquee_tokio_global_queue_depth",
        "gauge",
        "Tasks waiting in the Tokio global queue.",
        runtime.global_queue_depth.map(|value| value as f64),
    );
}

/// Log one resource line every `every`, with CPU use over the interval.
pub fn spawn_resource_log(every: Duration) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last: Option<(Instant, f64)> = None;
        loop {
            ticker.tick().await;
            let process = ProcessSample::read();
            let runtime = RuntimeSample::read();
            let now = Instant::now();
            let cpu_percent = match (last, process.cpu_seconds) {
                (Some((then, before)), Some(cpu)) => {
                    let wall = now.duration_since(then).as_secs_f64();
                    (wall > 0.0).then(|| ((cpu - before) / wall * 100.0 * 10.0).round() / 10.0)
                }
                _ => None,
            };
            if let Some(cpu) = process.cpu_seconds {
                last = Some((now, cpu));
            }
            tracing::info!(
                rss_bytes = process.rss_bytes,
                peak_rss_bytes = process.peak_rss_bytes,
                cpu_seconds = process.cpu_seconds,
                cpu_percent,
                threads = process.threads,
                open_fds = process.open_fds,
                tokio_alive_tasks = runtime.alive_tasks,
                tokio_global_queue = runtime.global_queue_depth,
                "profiling resource sample"
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_fields_are_read_in_bytes() {
        let status = "Name:\tmarquee\nVmHWM:\t    4096 kB\nVmRSS:\t    2048 kB\nThreads:\t9\n";
        assert_eq!(status_kib(status, "VmRSS:"), Some(2048 * 1024));
        assert_eq!(status_kib(status, "VmHWM:"), Some(4096 * 1024));
        assert_eq!(status_value(status, "Threads:"), Some(9));
        assert_eq!(status_value(status, "VmSwap:"), None);
    }

    #[test]
    fn cpu_time_skips_a_command_name_with_spaces() {
        let stat = "42 (marquee (x) y) S 1 42 42 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 9 0";
        assert_eq!(cpu_seconds_from_stat(stat), Some(3.0));
        assert_eq!(cpu_seconds_from_stat("garbage"), None);
    }

    #[tokio::test]
    async fn gauges_render_inside_a_runtime() {
        let mut out = String::new();
        render_gauges(&mut out, Duration::from_secs(3));
        assert!(out.contains("marquee_process_uptime_seconds 3\n"));
        assert!(out.contains("marquee_tokio_alive_tasks "));
        if cfg!(target_os = "linux") {
            assert!(out.contains("marquee_process_resident_memory_bytes "));
            assert!(out.contains("marquee_process_open_fds "));
        }
    }
}
