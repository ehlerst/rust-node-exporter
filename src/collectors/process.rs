use crate::metrics::{DataPoint, MetricBatch};
use std::collections::BTreeMap;
use std::path::Path;

/// Opt-in per-process collector (NOT in `ALL_COLLECTORS`; enable with
/// `--collectors all,process` or `--collectors process`).
///
/// Reads `/proc/<pid>/{comm,stat,status,io,fd}` and aggregates metrics into
/// process *groups* keyed by `comm` (the command name). The `pid` is
/// deliberately not emitted as an attribute: N processes sharing a `comm`
/// (e.g. worker processes) produce a single set of data points with values
/// summed across the group. Cardinality is bounded either by the wildcard
/// patterns in `--process-names` or, when that flag is empty, by the top-N
/// groups by aggregated RSS (`--process-top`).
pub struct ProcessCollector {
    patterns: Vec<String>,
    top_n: usize,
    user_hz: f64,
}

impl ProcessCollector {
    /// `patterns` is the raw `--process-names` value (comma-separated
    /// wildcard patterns matched against `comm`). Empty = top-N-by-RSS mode
    /// using `top_n` groups.
    pub fn new(patterns: &str, top_n: usize) -> Self {
        let parsed: Vec<String> = patterns
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            patterns: parsed,
            top_n,
            user_hz: clock_ticks_per_second(),
        }
    }

    /// Collect process metrics from the live `/proc`.
    pub fn collect(&mut self, batch: &mut MetricBatch) {
        collect_from(
            Path::new("/proc"),
            &self.patterns,
            self.top_n,
            self.user_hz,
            batch,
        );
    }
}

/// `sysconf(_SC_CLK_TCK)`, the clock-tick rate used by `/proc/<pid>/stat`;
/// falls back to the conventional 100 Hz when unavailable.
fn clock_ticks_per_second() -> f64 {
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz > 0 { hz as f64 } else { 100.0 }
}

/// Aggregate of one process group (all PIDs sharing a `comm`).
#[derive(Default)]
struct ProcGroup {
    name: String,
    count: u64,
    utime_ticks: u64,
    stime_ticks: u64,
    cutime_ticks: i64,
    cstime_ticks: i64,
    rss_bytes: u64,
    vsize_bytes: u64,
    swap_bytes: u64,
    threads: u64,
    read_bytes: u64,
    write_bytes: u64,
    syscr: u64,
    syscw: u64,
    fds: u64,
}

/// Collect process metrics from a procfs root directory.
///
/// `proc_root` is `/proc` in production; unit tests point it at a temporary
/// fixture tree. `patterns` are the `--process-names` wildcards; when empty,
/// the top `top_n` groups by aggregated RSS are emitted. `user_hz` converts
/// clock ticks to seconds (tests pass a known value).
pub(crate) fn collect_from(
    proc_root: &Path,
    patterns: &[String],
    top_n: usize,
    user_hz: f64,
    batch: &mut MetricBatch,
) {
    let mut groups: BTreeMap<String, ProcGroup> = BTreeMap::new();

    for pid in list_pids(proc_root) {
        let dir = proc_root.join(pid.to_string());

        let comm = match read_comm(proc_root, pid) {
            Some(c) => c,
            None => continue, // vanished or unreadable
        };
        let stat = match read_file(&dir.join("stat"))
            .and_then(|content| parse_stat(content.lines().next().unwrap_or("")))
        {
            Some(fields) => fields,
            None => continue,
        };

        let status = read_file(&dir.join("status"))
            .as_deref()
            .and_then(parse_status)
            .unwrap_or_default();

        // `/proc/<pid>/io` and `/proc/<pid>/fd` are readable only by the
        // process owner (or root). EACCES is expected for a non-root exporter;
        // such processes contribute zero to those metrics rather than error.
        let io = read_file(&dir.join("io")).as_deref().and_then(parse_io);
        let fds = count_fd_entries(&dir.join("fd"));

        let group = groups.entry(comm.clone()).or_insert_with(|| ProcGroup {
            name: comm.clone(),
            ..Default::default()
        });
        group.count += 1;
        group.utime_ticks = group.utime_ticks.saturating_add(stat.utime_ticks);
        group.stime_ticks = group.stime_ticks.saturating_add(stat.stime_ticks);
        group.cutime_ticks = group.cutime_ticks.saturating_add(stat.cutime_ticks);
        group.cstime_ticks = group.cstime_ticks.saturating_add(stat.cstime_ticks);
        group.rss_bytes = group
            .rss_bytes
            .saturating_add(status.vm_rss_kb.saturating_mul(1024));
        group.vsize_bytes = group
            .vsize_bytes
            .saturating_add(status.vm_size_kb.saturating_mul(1024));
        group.swap_bytes = group
            .swap_bytes
            .saturating_add(status.vm_swap_kb.saturating_mul(1024));
        group.threads = group.threads.saturating_add(status.threads);
        if let Some(io) = io {
            group.read_bytes = group.read_bytes.saturating_add(io.read_bytes);
            group.write_bytes = group.write_bytes.saturating_add(io.write_bytes);
            group.syscr = group.syscr.saturating_add(io.syscr);
            group.syscw = group.syscw.saturating_add(io.syscw);
        }
        if let Some(count) = fds {
            group.fds = group.fds.saturating_add(count);
        }
    }

    // Select the process groups to emit: pattern matches, or the top N
    // groups by aggregated RSS (descending; name breaks ties).
    let selected: Vec<&ProcGroup> = if patterns.is_empty() {
        let mut ranked: Vec<&ProcGroup> = groups.values().collect();
        ranked.sort_by(|a, b| {
            b.rss_bytes
                .cmp(&a.rss_bytes)
                .then_with(|| a.name.cmp(&b.name))
        });
        ranked.into_iter().take(top_n).collect()
    } else {
        groups
            .values()
            .filter(|g| match_pattern(&g.name, patterns))
            .collect()
    };

    if selected.is_empty() {
        return;
    }

    let mut cpu_points: Vec<DataPoint> = Vec::with_capacity(selected.len() * 4);
    let mut usage_points: Vec<DataPoint> = Vec::with_capacity(selected.len());
    let mut vsize_points: Vec<DataPoint> = Vec::with_capacity(selected.len());
    let mut swap_points: Vec<DataPoint> = Vec::with_capacity(selected.len());
    let mut disk_io_points: Vec<DataPoint> = Vec::with_capacity(selected.len() * 2);
    let mut disk_ops_points: Vec<DataPoint> = Vec::with_capacity(selected.len() * 2);
    let mut fd_points: Vec<DataPoint> = Vec::with_capacity(selected.len());
    let mut thread_points: Vec<DataPoint> = Vec::with_capacity(selected.len());
    let mut count_points: Vec<DataPoint> = Vec::with_capacity(selected.len());

    for group in selected {
        let name = group.name.clone();

        cpu_points.push(DataPoint {
            value: group.utime_ticks as f64 / user_hz,
            attrs: vec![("process_name", name.clone()), ("state", "user".into())],
        });
        cpu_points.push(DataPoint {
            value: group.stime_ticks as f64 / user_hz,
            attrs: vec![("process_name", name.clone()), ("state", "system".into())],
        });
        cpu_points.push(DataPoint {
            value: group.cutime_ticks as f64 / user_hz,
            attrs: vec![
                ("process_name", name.clone()),
                ("state", "user_children".into()),
            ],
        });
        cpu_points.push(DataPoint {
            value: group.cstime_ticks as f64 / user_hz,
            attrs: vec![
                ("process_name", name.clone()),
                ("state", "system_children".into()),
            ],
        });

        usage_points.push(DataPoint {
            value: group.rss_bytes as f64,
            attrs: vec![("process_name", name.clone())],
        });
        vsize_points.push(DataPoint {
            value: group.vsize_bytes as f64,
            attrs: vec![("process_name", name.clone())],
        });
        swap_points.push(DataPoint {
            value: group.swap_bytes as f64,
            attrs: vec![("process_name", name.clone())],
        });

        disk_io_points.push(DataPoint {
            value: group.read_bytes as f64,
            attrs: vec![("process_name", name.clone()), ("direction", "read".into())],
        });
        disk_io_points.push(DataPoint {
            value: group.write_bytes as f64,
            attrs: vec![
                ("process_name", name.clone()),
                ("direction", "write".into()),
            ],
        });
        disk_ops_points.push(DataPoint {
            value: group.syscr as f64,
            attrs: vec![("process_name", name.clone()), ("direction", "read".into())],
        });
        disk_ops_points.push(DataPoint {
            value: group.syscw as f64,
            attrs: vec![
                ("process_name", name.clone()),
                ("direction", "write".into()),
            ],
        });

        fd_points.push(DataPoint {
            value: group.fds as f64,
            attrs: vec![("process_name", name.clone())],
        });
        thread_points.push(DataPoint {
            value: group.threads as f64,
            attrs: vec![("process_name", name.clone())],
        });
        count_points.push(DataPoint {
            value: group.count as f64,
            attrs: vec![("process_name", name)],
        });
    }

    batch.add_counter(
        "system.process.cpu.time",
        "Process CPU time",
        "s",
        &cpu_points,
    );
    batch.add_gauge(
        "system.process.memory.usage",
        "Process resident memory usage",
        "By",
        &usage_points,
    );
    batch.add_gauge(
        "system.process.memory.virtual",
        "Process virtual memory size",
        "By",
        &vsize_points,
    );
    batch.add_gauge(
        "system.process.memory.swap",
        "Process swapped-out memory",
        "By",
        &swap_points,
    );
    batch.add_counter(
        "system.process.disk.io",
        "Process disk I/O bytes",
        "By",
        &disk_io_points,
    );
    batch.add_counter(
        "system.process.disk.operations",
        "Process disk I/O operations",
        "{ops}",
        &disk_ops_points,
    );
    batch.add_gauge(
        "system.process.open_file_descriptors",
        "Process open file descriptors",
        "{fds}",
        &fd_points,
    );
    batch.add_gauge(
        "system.process.threads",
        "Process thread count",
        "{threads}",
        &thread_points,
    );
    batch.add_gauge(
        "system.process.count",
        "Number of processes in the group",
        "{processes}",
        &count_points,
    );
}

/// Parsed CPU-time fields from `/proc/<pid>/stat` (clock ticks).
#[derive(Debug, PartialEq)]
pub(crate) struct StatFields {
    utime_ticks: u64,
    stime_ticks: u64,
    cutime_ticks: i64,
    cstime_ticks: i64,
}

/// Parse the (single) line of `/proc/<pid>/stat`.
///
/// The comm field is `(name)` where the name may contain spaces AND closing
/// parentheses, so the line is split on the LAST `)`, not the first. After
/// the closing paren the fields are whitespace-separated with `state` at
/// index 0; utime/stime/cutime/cstime sit at indices 11..=14.
pub(crate) fn parse_stat(line: &str) -> Option<StatFields> {
    let open = line.find('(')?;
    let close = line.rfind(')')?;
    if close <= open {
        return None;
    }
    let rest: Vec<&str> = line[close + 1..].split_ascii_whitespace().collect();
    let utime = rest.get(11)?.parse::<u64>().ok()?;
    let stime = rest.get(12)?.parse::<u64>().ok()?;
    let cutime = rest.get(13)?.parse::<i64>().ok()?;
    let cstime = rest.get(14)?.parse::<i64>().ok()?;
    Some(StatFields {
        utime_ticks: utime,
        stime_ticks: stime,
        cutime_ticks: cutime,
        cstime_ticks: cstime,
    })
}

/// Memory/thread fields from `/proc/<pid>/status` (values in kB).
#[derive(Debug, Default, PartialEq)]
pub(crate) struct StatusFields {
    vm_size_kb: u64,
    vm_rss_kb: u64,
    vm_swap_kb: u64,
    threads: u64,
}

/// Parse `/proc/<pid>/status` content, extracting `VmSize`, `VmRSS`,
/// `VmSwap`, and `Threads`. Unknown keys (and keys whose value is not a
/// plain number, e.g. `SigQ`) are ignored. Returns `None` when none of the
/// known keys are present.
pub(crate) fn parse_status(content: &str) -> Option<StatusFields> {
    let mut fields = StatusFields::default();
    let mut found = false;
    for line in content.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let Some(num) = value
            .split_ascii_whitespace()
            .next()
            .and_then(|v| v.parse::<u64>().ok())
        else {
            continue;
        };
        match key.trim() {
            "VmSize" => {
                fields.vm_size_kb = num;
                found = true;
            }
            "VmRSS" => {
                fields.vm_rss_kb = num;
                found = true;
            }
            "VmSwap" => {
                fields.vm_swap_kb = num;
                found = true;
            }
            "Threads" => {
                fields.threads = num;
                found = true;
            }
            _ => {}
        }
    }
    found.then_some(fields)
}

/// Disk I/O fields from `/proc/<pid>/io`.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct IoFields {
    read_bytes: u64,
    write_bytes: u64,
    syscr: u64,
    syscw: u64,
}

/// Parse `/proc/<pid>/io` content, extracting `read_bytes`, `write_bytes`,
/// `syscr`, and `syscw`. Returns `None` when none of the known keys are
/// present.
pub(crate) fn parse_io(content: &str) -> Option<IoFields> {
    let mut fields = IoFields::default();
    let mut found = false;
    for line in content.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let Some(num) = value.trim().parse::<u64>().ok() else {
            continue;
        };
        match key.trim() {
            "read_bytes" => {
                fields.read_bytes = num;
                found = true;
            }
            "write_bytes" => {
                fields.write_bytes = num;
                found = true;
            }
            "syscr" => {
                fields.syscr = num;
                found = true;
            }
            "syscw" => {
                fields.syscw = num;
                found = true;
            }
            _ => {}
        }
    }
    found.then_some(fields)
}

/// Simple glob match where `*` matches any run of characters (including
/// empty). No regex, no character classes.
pub(crate) fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut i, mut j) = (0usize, 0usize);
    let mut last_star: Option<usize> = None;
    let mut backtrack_name_pos = 0usize;

    while j < n.len() {
        if i < p.len() && p[i] == n[j] {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == '*' {
            last_star = Some(i);
            backtrack_name_pos = j;
            i += 1;
        } else if let Some(star) = last_star {
            i = star + 1;
            backtrack_name_pos += 1;
            j = backtrack_name_pos;
        } else {
            return false;
        }
    }
    while i < p.len() && p[i] == '*' {
        i += 1;
    }
    i == p.len()
}

/// True when `comm` matches any of the wildcard `patterns`.
pub(crate) fn match_pattern(comm: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| glob_match(p, comm))
}

/// List PIDs under a procfs root: directory entries whose name is purely
/// ASCII digits, sorted ascending. Non-numeric entries (`cpuinfo`, `net`,
/// `not-a-pid`, …) are ignored.
pub(crate) fn list_pids(proc_root: &Path) -> Vec<u32> {
    let entries = match std::fs::read_dir(proc_root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut pids: Vec<u32> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            name.parse::<u32>().ok()
        })
        .collect();
    pids.sort_unstable();
    pids
}

/// Read `/proc/<pid>/comm` (the command name), trimmed. `None` when the
/// file is missing, unreadable, or empty.
pub(crate) fn read_comm(proc_root: &Path, pid: u32) -> Option<String> {
    let content = std::fs::read_to_string(proc_root.join(pid.to_string()).join("comm")).ok()?;
    let trimmed = content.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Count the entries of `/proc/<pid>/fd` (open file descriptors). `None` on
/// any read error — notably EACCES when the process belongs to another user.
fn count_fd_entries(fd_dir: &Path) -> Option<u64> {
    let entries = std::fs::read_dir(fd_dir).ok()?;
    Some(entries.filter(|e| e.is_ok()).count() as u64)
}

/// Read a file into a String; `None` on any error (missing file, EACCES, …).
fn read_file(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
    use crate::proto::opentelemetry::proto::common::v1::{AnyValue, any_value};
    use crate::proto::opentelemetry::proto::metrics::v1::NumberDataPoint;
    use crate::proto::opentelemetry::proto::metrics::v1::metric::Data as MetricData;
    use crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value as PointValue;
    use std::io::Write;
    use std::path::PathBuf;

    // ------------------------------------------------------------------
    // /proc/<pid>/stat fixture lines.
    // Fields after the closing ')': state(0) ppid(1) pgrp(2) session(3)
    // tty(4) tpgid(5) flags(6) minflt(7) cminflt(8) majflt(9) cmajflt(10)
    // utime(11) stime(12) cutime(13) cstime(14) ...
    // ------------------------------------------------------------------
    const STAT_SYSTEMD: &str = "1 (systemd) S 0 1 1 0 -1 4194304 1000 0 0 0 100 200 -30 40 20 1 34567890 15880 18446744073709551615 0\n";
    const STAT_DOCKERD_1234: &str = "1234 (dockerd) S 1 1234 1234 0 -1 4194304 2000 0 0 0 500 100 0 0 5 0 34570000 45000 18446744073709551615 0\n";
    const STAT_DOCKERD_1235: &str = "1235 (dockerd) S 1 1235 1235 0 -1 4194304 1500 0 0 0 100 50 0 0 3 0 34571000 32000 18446744073709551615 0\n";
    const STAT_NGINX: &str = "5678 (nginx) S 1 5678 5678 0 -1 4194304 3000 0 0 0 300 60 0 0 8 0 34572000 12000 18446744073709551615 0\n";
    const STAT_IGNORE: &str = "9999 (ignore-me) S 1 9999 9999 0 -1 4194304 10 0 0 0 10 2 0 0 1 0 34573000 500 18446744073709551615 0\n";

    /// Build a fixture proc tree under the system temp dir:
    ///
    /// ```text
    /// 1/      systemd    (comm/stat/status/io + 4 fd entries)
    /// 1234/   dockerd    (comm/stat/status/io + 8 fd entries)
    /// 1235/   dockerd    (comm/stat/status only — io + fd simulate EACCES)
    /// 5678/   nginx      (comm/stat/status/io + 16 fd entries)
    /// 9999/   ignore-me  (comm/stat/status/io + 3 fd entries)
    /// not-a-pid/  (directory that must be ignored)
    /// cpuinfo     (plain file that must be ignored)
    /// ```
    fn fixture_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rne-process-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        fn write(root: &Path, rel: &str, content: &str) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(content.as_bytes()).unwrap();
        }

        fn fd_entries(root: &Path, pid: u32, count: usize) {
            for i in 0..count {
                let path = root.join(pid.to_string()).join("fd").join(i.to_string());
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::File::create(path).unwrap();
            }
        }

        // pid 1 — systemd (complete data)
        write(&root, "1/comm", "systemd\n");
        write(&root, "1/stat", STAT_SYSTEMD);
        write(
            &root,
            "1/status",
            "Name:\tsystemd\nVmPeak:\t  25224 kB\nVmSize:\t  24928 kB\nVmRSS:\t  15880 kB\nVmSwap:\t       0 kB\nThreads:\t1\n",
        );
        write(
            &root,
            "1/io",
            "rchar: 1111\nwchar: 2222\nsyscr: 45\nsyscw: 67\nread_bytes: 12345\nwrite_bytes: 67890\ncancelled_write_bytes: 0\n",
        );
        fd_entries(&root, 1, 4);

        // pid 1234 — dockerd (complete data)
        write(&root, "1234/comm", "dockerd\n");
        write(&root, "1234/stat", STAT_DOCKERD_1234);
        write(
            &root,
            "1234/status",
            "Name:\tdockerd\nVmSize:\t  90000 kB\nVmRSS:\t  45000 kB\nVmSwap:\t   1024 kB\nThreads:\t2\n",
        );
        write(
            &root,
            "1234/io",
            "rchar: 3333\nwchar: 4444\nsyscr: 10\nsyscw: 20\nread_bytes: 999999\nwrite_bytes: 888888\ncancelled_write_bytes: 0\n",
        );
        fd_entries(&root, 1234, 8);

        // pid 1235 — second dockerd PID; io + fd deliberately missing
        write(&root, "1235/comm", "dockerd\n");
        write(&root, "1235/stat", STAT_DOCKERD_1235);
        write(
            &root,
            "1235/status",
            "Name:\tdockerd\nVmSize:\t  64000 kB\nVmRSS:\t  32000 kB\nVmSwap:\t       0 kB\nThreads:\t3\n",
        );

        // pid 5678 — nginx
        write(&root, "5678/comm", "nginx\n");
        write(&root, "5678/stat", STAT_NGINX);
        write(
            &root,
            "5678/status",
            "Name:\tnginx\nVmSize:\t  20000 kB\nVmRSS:\t  12000 kB\nVmSwap:\t       0 kB\nThreads:\t8\n",
        );
        write(
            &root,
            "5678/io",
            "rchar: 0\nwchar: 0\nsyscr: 0\nsyscw: 0\nread_bytes: 0\nwrite_bytes: 0\ncancelled_write_bytes: 0\n",
        );
        fd_entries(&root, 5678, 16);

        // pid 9999 — ignore-me (should be filtered out by patterns)
        write(&root, "9999/comm", "ignore-me\n");
        write(&root, "9999/stat", STAT_IGNORE);
        write(
            &root,
            "9999/status",
            "Name:\tignore-me\nVmSize:\t   1000 kB\nVmRSS:\t     500 kB\nVmSwap:\t       0 kB\nThreads:\t1\n",
        );
        write(
            &root,
            "9999/io",
            "rchar: 0\nwchar: 0\nsyscr: 0\nsyscw: 0\nread_bytes: 0\nwrite_bytes: 0\ncancelled_write_bytes: 0\n",
        );
        fd_entries(&root, 9999, 3);

        // Non-PID entries that list_pids() must skip
        std::fs::create_dir_all(root.join("not-a-pid")).unwrap();
        write(&root, "cpuinfo", "junk\n");

        root
    }

    fn drop_tree(root: &Path) {
        let _ = std::fs::remove_dir_all(root);
    }

    /// Data points of the metric named `name` (gauge or sum), if present.
    fn metric_points<'a>(
        req: &'a ExportMetricsServiceRequest,
        name: &str,
    ) -> Option<&'a Vec<NumberDataPoint>> {
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        let m = metrics.iter().find(|m| m.name == name)?;
        match &m.data {
            Some(MetricData::Gauge(g)) => Some(&g.data_points),
            Some(MetricData::Sum(s)) => Some(&s.data_points),
            _ => None,
        }
    }

    fn attr_str(dp: &NumberDataPoint, key: &str) -> Option<String> {
        for kv in &dp.attributes {
            if kv.key != key {
                continue;
            }
            if let Some(AnyValue {
                value: Some(any_value::Value::StringValue(s)),
            }) = kv.value.as_ref()
            {
                return Some(s.clone());
            }
        }
        None
    }

    fn point_value(dp: &NumberDataPoint) -> f64 {
        match &dp.value {
            Some(PointValue::AsDouble(v)) => *v,
            _ => panic!("expected double data point"),
        }
    }

    /// Find a data point carrying all of `attrs` (key/value pairs).
    fn find_point<'a>(
        points: &'a [NumberDataPoint],
        attrs: &[(&str, &str)],
    ) -> Option<&'a NumberDataPoint> {
        points.iter().find(|dp| {
            attrs
                .iter()
                .all(|(k, v)| attr_str(dp, k).as_deref() == Some(*v))
        })
    }

    fn approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    // ---------------------------------------------------------------
    // parse_stat
    // ---------------------------------------------------------------

    #[test]
    fn test_parse_stat_basic() {
        let fields = parse_stat(STAT_SYSTEMD).expect("should parse");
        assert_eq!(fields.utime_ticks, 100);
        assert_eq!(fields.stime_ticks, 200);
        assert_eq!(fields.cutime_ticks, -30);
        assert_eq!(fields.cstime_ticks, 40);
    }

    #[test]
    fn test_parse_stat_with_spaces_in_comm() {
        // Comm containing spaces: fields after the LAST ')' still parse.
        let line =
            "4711 (python3.12 -m http.server) S 1 1 1 0 -1 4194304 5 0 0 0 77 88 9 10 20 1 0 0 0\n";
        let fields = parse_stat(line).expect("should parse");
        assert_eq!(fields.utime_ticks, 77);
        assert_eq!(fields.stime_ticks, 88);
        assert_eq!(fields.cutime_ticks, 9);
        assert_eq!(fields.cstime_ticks, 10);
    }

    #[test]
    fn test_parse_stat_parens_in_comm() {
        // Comm containing a ')': "foo)bar" — only the LAST ')' delimits.
        let line = "42 (foo)bar) S 0 42 42 0 -1 4194304 5 0 0 0 7 9 1 2 20 1 0 0 0\n";
        let fields = parse_stat(line).expect("should parse");
        assert_eq!(fields.utime_ticks, 7);
        assert_eq!(fields.stime_ticks, 9);
        assert_eq!(fields.cutime_ticks, 1);
        assert_eq!(fields.cstime_ticks, 2);
    }

    #[test]
    fn test_parse_stat_too_few_fields() {
        // Not enough fields after the closing paren -> None.
        assert!(parse_stat("1 (x) S 0").is_none());
        assert!(parse_stat("").is_none());
        assert!(parse_stat("no parens at all").is_none());
    }

    // ---------------------------------------------------------------
    // parse_status
    // ---------------------------------------------------------------

    #[test]
    fn test_parse_status() {
        let fixture = "\
Name:\tdockerd
Umask:\t0022
State:\tS (sleeping)
VmPeak:\t   90000 kB
VmSize:\t   90000 kB
VmRSS:\t   45000 kB
VmSwap:\t    1024 kB
VmData:\t   10000 kB
Threads:\t2
SigQ:\t0/22385
";
        let fields = parse_status(fixture).expect("should parse");
        assert_eq!(fields.vm_size_kb, 90000);
        assert_eq!(fields.vm_rss_kb, 45000);
        assert_eq!(fields.vm_swap_kb, 1024);
        assert_eq!(fields.threads, 2);
    }

    #[test]
    fn test_parse_status_kernel_thread() {
        // Kernel threads have no Vm* lines at all.
        let fixture = "Name:\tkworker/0:1\nState:\tI (idle)\nThreads:\t1\n";
        let fields = parse_status(fixture).expect("should parse");
        assert_eq!(fields.threads, 1);
        assert_eq!(fields.vm_rss_kb, 0);
        assert_eq!(fields.vm_size_kb, 0);
    }

    #[test]
    fn test_parse_status_nothing_recognized() {
        assert!(parse_status("garbage without any colon").is_none());
        assert!(parse_status("").is_none());
    }

    // ---------------------------------------------------------------
    // parse_io
    // ---------------------------------------------------------------

    #[test]
    fn test_parse_io() {
        let fixture = "\
rchar: 3333
wchar: 4444
syscr: 10
syscw: 20
read_bytes: 999999
write_bytes: 888888
cancelled_write_bytes: 0
";
        let fields = parse_io(fixture).expect("should parse");
        assert_eq!(fields.read_bytes, 999999);
        assert_eq!(fields.write_bytes, 888888);
        assert_eq!(fields.syscr, 10);
        assert_eq!(fields.syscw, 20);
    }

    #[test]
    fn test_parse_io_garbage() {
        assert!(parse_io("nothing relevant here").is_none());
    }

    // ---------------------------------------------------------------
    // glob / pattern matching
    // ---------------------------------------------------------------

    #[test]
    fn test_glob_match() {
        // Exact (no wildcard)
        assert!(glob_match("dockerd", "dockerd"));
        assert!(!glob_match("dockerd", "dockerd2"));
        assert!(!glob_match("dockerd", "docke"));
        // Trailing * = prefix match
        assert!(glob_match("systemd*", "systemd"));
        assert!(glob_match("systemd*", "systemd-logind"));
        assert!(glob_match("systemd*", "systemd-journald"));
        assert!(!glob_match("systemd*", "system"));
        assert!(glob_match("llama*", "llama-server"));
        assert!(glob_match("llama*", "llama.cpp"));
        // Leading * = suffix match
        assert!(glob_match("*nginx", "nginx"));
        assert!(glob_match("*nginx", "mynginx"));
        assert!(!glob_match("*nginx", "ngin"));
        // * in the middle matches a run (including empty)
        assert!(glob_match("llama*server", "llama-server"));
        assert!(glob_match("llama*server", "llama.cpp-server"));
        assert!(glob_match("llama*server", "llamaserver"));
        // python* matches python3 ('*' matches "3")
        assert!(glob_match("python*", "python3"));
        assert!(glob_match("python*", "python3.12"));
        assert!(!glob_match("python*", "nginx"));
        // Bare * matches everything
        assert!(glob_match("*", "anything"));
        assert!(glob_match("*", ""));
        // Multiple wildcards
        assert!(glob_match("*a*", "banana"));
        assert!(!glob_match("*x*", "banana"));
    }

    #[test]
    fn test_match_pattern() {
        let patterns: Vec<String> = vec!["systemd*".into(), "dockerd".into()];
        assert!(match_pattern("systemd-logind", &patterns));
        assert!(match_pattern("dockerd", &patterns));
        assert!(!match_pattern("nginx", &patterns));
        assert!(!match_pattern("ignore-me", &patterns));
    }

    // ---------------------------------------------------------------
    // list_pids / read_comm
    // ---------------------------------------------------------------

    #[test]
    fn test_list_pids() {
        let root = fixture_tree("listpids");
        let pids = list_pids(&root);
        drop_tree(&root);
        assert_eq!(pids, vec![1, 1234, 1235, 5678, 9999]);
    }

    #[test]
    fn test_list_pids_missing_root() {
        let missing = std::env::temp_dir().join("rne-process-missing-root-never");
        assert!(list_pids(&missing).is_empty());
    }

    #[test]
    fn test_read_comm() {
        let root = fixture_tree("readcomm");
        assert_eq!(read_comm(&root, 1), Some("systemd".to_owned()));
        assert_eq!(read_comm(&root, 1235), Some("dockerd".to_owned()));
        // No such pid directory
        assert_eq!(read_comm(&root, 424242), None);
        drop_tree(&root);
    }

    // ---------------------------------------------------------------
    // collect_from — end to end against the fixture tree
    // ---------------------------------------------------------------

    #[test]
    fn test_collect_from_missing_root() {
        let missing = std::env::temp_dir().join("rne-process-missing-never");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&missing, &[], 25, 100.0, &mut batch);
        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_collect_from_empty_proc() {
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("rne-process-empty-{pid}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &[], 25, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_collect_from_no_pattern_match() {
        let root = fixture_tree("nomatch");
        let mut batch = MetricBatch::new("test".into());
        let patterns: Vec<String> = vec!["nonexistent*".into()];
        collect_from(&root, &patterns, 25, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_collect_from_patterns() {
        // user_hz = 100 so 100 ticks == 1.0 second.
        let root = fixture_tree("patterns");
        let mut batch = MetricBatch::new("test".into());
        let patterns: Vec<String> = vec!["systemd*".into(), "dockerd".into()];
        collect_from(&root, &patterns, 25, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        // 9 metrics: cpu.time, memory.{usage,virtual,swap}, disk.{io,operations},
        // open_file_descriptors, threads, count
        assert_eq!(metrics.len(), 9);

        // Grouping + filtering: only systemd (1 PID) and dockerd (2 PIDs);
        // nginx and ignore-me must NOT be present.
        let counts = metric_points(&req, "system.process.count").unwrap();
        assert_eq!(counts.len(), 2);
        approx(
            point_value(find_point(counts, &[("process_name", "systemd")]).unwrap()),
            1.0,
        );
        approx(
            point_value(find_point(counts, &[("process_name", "dockerd")]).unwrap()),
            2.0,
        );
        assert!(find_point(counts, &[("process_name", "nginx")]).is_none());
        assert!(find_point(counts, &[("process_name", "ignore-me")]).is_none());

        // CPU time: clock ticks converted to seconds via user_hz=100.
        let cpu = metric_points(&req, "system.process.cpu.time").unwrap();
        assert_eq!(cpu.len(), 8); // 2 groups x 4 states
        approx(
            point_value(
                find_point(cpu, &[("process_name", "systemd"), ("state", "user")]).unwrap(),
            ),
            1.0, // 100 ticks
        );
        approx(
            point_value(
                find_point(cpu, &[("process_name", "systemd"), ("state", "system")]).unwrap(),
            ),
            2.0, // 200 ticks
        );
        approx(
            point_value(
                find_point(
                    cpu,
                    &[("process_name", "systemd"), ("state", "user_children")],
                )
                .unwrap(),
            ),
            -0.3, // -30 ticks (children time can be negative)
        );
        approx(
            point_value(
                find_point(
                    cpu,
                    &[("process_name", "systemd"), ("state", "system_children")],
                )
                .unwrap(),
            ),
            0.4, // 40 ticks
        );
        // dockerd aggregates its two PIDs: (500+100) user, (100+50) system ticks
        approx(
            point_value(
                find_point(cpu, &[("process_name", "dockerd"), ("state", "user")]).unwrap(),
            ),
            6.0,
        );
        approx(
            point_value(
                find_point(cpu, &[("process_name", "dockerd"), ("state", "system")]).unwrap(),
            ),
            1.5,
        );

        // Memory: VmRSS in kB converted to bytes (x1024), summed across PIDs.
        let usage = metric_points(&req, "system.process.memory.usage").unwrap();
        approx(
            point_value(find_point(usage, &[("process_name", "systemd")]).unwrap()),
            15_880f64 * 1024.0,
        );
        approx(
            point_value(find_point(usage, &[("process_name", "dockerd")]).unwrap()),
            (45_000 + 32_000) as f64 * 1024.0,
        );
        let vsize = metric_points(&req, "system.process.memory.virtual").unwrap();
        approx(
            point_value(find_point(vsize, &[("process_name", "dockerd")]).unwrap()),
            (90_000 + 64_000) as f64 * 1024.0,
        );
        let swap = metric_points(&req, "system.process.memory.swap").unwrap();
        approx(
            point_value(find_point(swap, &[("process_name", "dockerd")]).unwrap()),
            1024.0 * 1024.0,
        );

        // Disk I/O: pid 1235's io file is missing (EACCES simulation) so the
        // dockerd group's I/O comes only from pid 1234 — no error, no panic.
        let disk_io = metric_points(&req, "system.process.disk.io").unwrap();
        approx(
            point_value(
                find_point(
                    disk_io,
                    &[("process_name", "dockerd"), ("direction", "read")],
                )
                .unwrap(),
            ),
            999_999.0,
        );
        approx(
            point_value(
                find_point(
                    disk_io,
                    &[("process_name", "dockerd"), ("direction", "write")],
                )
                .unwrap(),
            ),
            888_888.0,
        );
        approx(
            point_value(
                find_point(
                    disk_io,
                    &[("process_name", "systemd"), ("direction", "read")],
                )
                .unwrap(),
            ),
            12_345.0,
        );

        let ops = metric_points(&req, "system.process.disk.operations").unwrap();
        approx(
            point_value(
                find_point(ops, &[("process_name", "dockerd"), ("direction", "read")]).unwrap(),
            ),
            10.0,
        );
        approx(
            point_value(
                find_point(ops, &[("process_name", "dockerd"), ("direction", "write")]).unwrap(),
            ),
            20.0,
        );

        // FD count: pid 1235's fd dir is missing (EACCES simulation), so the
        // dockerd group's count comes only from pid 1234's 8 entries.
        let fds = metric_points(&req, "system.process.open_file_descriptors").unwrap();
        approx(
            point_value(find_point(fds, &[("process_name", "dockerd")]).unwrap()),
            8.0,
        );
        approx(
            point_value(find_point(fds, &[("process_name", "systemd")]).unwrap()),
            4.0,
        );

        // Threads summed across PIDs: dockerd = 2 + 3.
        let threads = metric_points(&req, "system.process.threads").unwrap();
        approx(
            point_value(find_point(threads, &[("process_name", "dockerd")]).unwrap()),
            5.0,
        );
        approx(
            point_value(find_point(threads, &[("process_name", "systemd")]).unwrap()),
            1.0,
        );
    }

    #[test]
    fn test_collect_from_top_n() {
        // Empty patterns -> top 2 groups by aggregated RSS:
        // dockerd (45000+32000 = 77000 kB) beats systemd (15880 kB),
        // which beats nginx (12000 kB), which beats ignore-me (500 kB).
        let root = fixture_tree("topn");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &[], 2, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        let counts = metric_points(&req, "system.process.count").unwrap();
        assert_eq!(counts.len(), 2);
        assert!(find_point(counts, &[("process_name", "dockerd")]).is_some());
        assert!(find_point(counts, &[("process_name", "systemd")]).is_some());
        assert!(find_point(counts, &[("process_name", "nginx")]).is_none());
        assert!(find_point(counts, &[("process_name", "ignore-me")]).is_none());
    }

    #[test]
    fn test_collect_top_n_larger_than_group_count() {
        let root = fixture_tree("topnall");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &[], 100, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        let counts = metric_points(&req, "system.process.count").unwrap();
        assert_eq!(counts.len(), 4); // all four groups
    }

    #[test]
    fn test_collect_top_n_zero() {
        let root = fixture_tree("topnzero");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &[], 0, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    // ---------------------------------------------------------------
    // ProcessCollector::new pattern parsing
    // ---------------------------------------------------------------

    #[test]
    fn test_collector_new_parses_patterns() {
        let c = ProcessCollector::new("systemd* , dockerd , nginx* ", 10);
        assert_eq!(c.patterns, vec!["systemd*", "dockerd", "nginx*"]);
        assert_eq!(c.top_n, 10);

        let empty = ProcessCollector::new("", 25);
        assert!(empty.patterns.is_empty());
        assert_eq!(empty.top_n, 25);
    }
}
