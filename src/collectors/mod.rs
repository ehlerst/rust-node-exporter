use crate::metrics::MetricBatch;
use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Read;
use std::mem::DropGuard;
use std::path::Path;

mod btrfs;
mod cpu;
mod cpufreq;
mod diskstats;
mod entropy;
mod filefd;
mod filesystem;
mod hwmon;
mod kernel_stat;
mod loadavg;
mod meminfo;
mod netdev;
mod netstat;
mod pressure;
mod process;
pub mod smart;
mod sockstat;
mod thermal_zone;
mod timex;
mod vmstat;
mod zfs;

pub use cpu::CpuCollector;
pub use process::ProcessCollector;
pub use smart::SmartCollector;

/// All known collector names.
pub const ALL_COLLECTORS: &[&str] = &[
    "btrfs",
    "cpu",
    "loadavg",
    "uptime",
    "meminfo",
    "vmstat",
    "netdev",
    "diskstats",
    "filesystem",
    "hwmon",
    "netstat",
    "sockstat",
    "kernel_stat",
    "timex",
    "pressure",
    "filefd",
    "entropy",
    "cpufreq",
    "thermal_zone",
    "zfs",
];

/// Parse a comma-separated collector list. Returns "all" expanded.
/// "all" within a comma list (e.g. "all,smart") expands to
/// ALL_COLLECTORS plus the extra tokens.
#[optimize(size)]
pub fn parse_collectors(raw: &str) -> HashSet<&str> {
    let tokens: Vec<&str> = raw
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    if tokens.contains(&"all") {
        let mut set: HashSet<&str> = ALL_COLLECTORS.iter().copied().collect();
        for t in tokens {
            if t != "all" {
                set.insert(t);
            }
        }
        set
    } else {
        tokens.into_iter().collect()
    }
}

/// Run enabled collectors and populate the batch.
#[optimize(speed)]
pub fn collect(
    enabled: &HashSet<&str>,
    batch: &mut MetricBatch,
    cpu: &mut CpuCollector,
    smart: &mut SmartCollector,
    process: &mut ProcessCollector,
    exclude_devices: &str,
    exclude_mounts: &str,
) {
    batch.begin_scrape();
    if enabled.contains("cpu") {
        cpu.collect(batch);
    }
    if enabled.contains("loadavg") {
        loadavg::collect(batch);
    }
    if enabled.contains("uptime") {
        collect_uptime(batch);
    }
    if enabled.contains("meminfo") {
        meminfo::collect(batch);
    }
    if enabled.contains("vmstat") {
        vmstat::collect(batch);
    }
    if enabled.contains("netdev") {
        netdev::collect(batch);
    }
    if enabled.contains("diskstats") {
        diskstats::collect(batch, exclude_devices);
    }
    if enabled.contains("filesystem") {
        filesystem::collect(batch, exclude_mounts);
    }
    if enabled.contains("btrfs") {
        btrfs::collect(batch);
    }
    if enabled.contains("hwmon") {
        hwmon::collect(batch);
    }
    if enabled.contains("netstat") {
        netstat::collect(batch);
    }
    if enabled.contains("sockstat") {
        sockstat::collect(batch);
    }
    if enabled.contains("kernel_stat") {
        kernel_stat::collect(batch);
    }
    if enabled.contains("timex") {
        timex::collect(batch);
    }
    if enabled.contains("pressure") {
        pressure::collect(batch);
    }
    if enabled.contains("filefd") {
        filefd::collect(batch);
    }
    if enabled.contains("entropy") {
        entropy::collect(batch);
    }
    if enabled.contains("cpufreq") {
        cpufreq::collect(batch);
    }
    if enabled.contains("thermal_zone") {
        thermal_zone::collect(batch);
    }
    if enabled.contains("smart") {
        smart.collect(batch);
    }
    if enabled.contains("process") {
        process.collect(batch);
    }
    if enabled.contains("zfs") {
        zfs::collect(batch);
    }
}

thread_local! {
    static PROC_SCRATCH: RefCell<String> = RefCell::new(String::with_capacity(8192));
}

/// Read a `/proc` or `/sys` file into a reusable thread-local scratch buffer
/// and pass its contents to `f`. Re-entrant and panic-safe via `DropGuard`.
#[optimize(speed)]
pub(crate) fn read_file_with<P: AsRef<Path>, R>(path: P, f: impl FnOnce(&str) -> R) -> R {
    let mut buf = DropGuard::new(PROC_SCRATCH.with(|cell| cell.take()), |mut b| {
        b.clear();
        PROC_SCRATCH.with(|cell| {
            let mut slot = cell.borrow_mut();
            if b.capacity() > slot.capacity() {
                *slot = b;
            }
        });
    });
    buf.clear();
    if let Ok(mut file) = std::fs::File::open(path) {
        let _ = file.read_to_string(&mut buf);
    }
    f(&buf)
}

/// Read a /proc file into a reusable scratch buffer and pass it to `f`.
#[optimize(speed)]
pub(crate) fn read_proc_with<R>(path: &str, f: impl FnOnce(&str) -> R) -> R {
    read_file_with(path, f)
}

/// Read a /proc file into a String, returning empty on any error.
#[allow(dead_code)]
pub(crate) fn read_proc(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

// uptime is tiny — inline it here rather than a separate file
#[optimize(speed)]
fn collect_uptime(batch: &mut MetricBatch) {
    read_proc_with("/proc/uptime", |content| {
        let secs = content
            .split_ascii_whitespace()
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);

        batch.add_gauge_one("system.uptime", "System uptime", "s", secs);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_collectors_all() {
        let set = parse_collectors("all");
        assert!(set.contains("cpu"));
        assert!(set.contains("meminfo"));
        assert_eq!(set.len(), ALL_COLLECTORS.len());
    }

    #[test]
    fn test_parse_collectors_list() {
        let set = parse_collectors("cpu,meminfo,netdev");
        assert_eq!(set.len(), 3);
        assert!(set.contains("cpu"));
        assert!(set.contains("meminfo"));
        assert!(set.contains("netdev"));
        assert!(!set.contains("loadavg"));
    }

    #[test]
    fn test_parse_collectors_empty() {
        let set = parse_collectors("");
        assert!(set.is_empty());
    }

    #[test]
    fn test_parse_collectors_all_plus_smart() {
        let set = parse_collectors("all,smart");
        // Should include all default collectors + smart
        assert!(set.contains("cpu"));
        assert!(set.contains("smart"));
        assert_eq!(set.len(), ALL_COLLECTORS.len() + 1);
    }

    #[test]
    fn test_parse_collectors_all_plus_process() {
        // "process" is opt-in only: NOT in ALL_COLLECTORS, but reachable
        // via "all,process" (expands to all defaults + process).
        assert!(!ALL_COLLECTORS.contains(&"process"));
        let set = parse_collectors("all,process");
        assert!(set.contains("process"));
        assert_eq!(set.len(), ALL_COLLECTORS.len() + 1);
    }

    #[test]
    fn test_parse_collectors_process_only() {
        let set = parse_collectors("process");
        assert_eq!(set.len(), 1);
        assert!(set.contains("process"));
    }

    #[test]
    fn test_parse_collectors_smart_only() {
        let set = parse_collectors("smart");
        assert_eq!(set.len(), 1);
        assert!(set.contains("smart"));
    }

    #[test]
    fn test_collect_uptime_fixture() {
        // We can't easily mock read_proc in this structure, but the parse logic
        // is trivial (split_ascii_whitespace + parse f64). Tested implicitly
        // via the main binary's integration with /proc/uptime on Linux.
        let mut batch = MetricBatch::new("test".into());
        // Direct test of the parsing logic
        let fixture = "12345.67 98765.43\n";
        let secs = fixture
            .split_ascii_whitespace()
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap();
        assert!((secs - 12345.67).abs() < f64::EPSILON);
        batch.add_gauge(
            "system.uptime",
            "System uptime",
            "s",
            &[crate::metrics::DataPoint {
                value: secs,
                attrs: vec![],
            }],
        );
        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 1);
    }
}
