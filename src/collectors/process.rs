use crate::metrics::MetricBatch;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;

/// Opt-in per-process collector (NOT in `ALL_COLLECTORS`; enable with
/// `--collectors all,process` or `--collectors process`).
///
/// Reads `/proc/<pid>/{comm,cmdline,stat,status,io,fd}` and aggregates
/// metrics into process *groups* keyed by a normalized name derived from
/// argv[0] of `/proc/<pid>/cmdline` (falling back to `comm` when cmdline is
/// empty, e.g. kernel threads). Firefox, LibreOffice, and Chromium/Chrome
/// helper processes are rolled up under canonical names via
/// `normalize_process_name`. The `pid` is deliberately not emitted as an
/// attribute: N processes sharing a name (e.g. worker processes) produce a
/// single set of data points with values summed across the group.
/// Cardinality is bounded either by the wildcard patterns in
/// `--process-names` (matched against the normalized name) or, when that
/// flag is empty, by the top-N groups by aggregated RSS (`--process-top`).
pub struct ProcessCollector {
    patterns: Vec<String>,
    top_n: usize,
    user_hz: f64,
}

impl ProcessCollector {
    /// `patterns` is the raw `--process-names` value (comma-separated
    /// wildcard patterns matched against `comm`). Empty = top-N-by-RSS mode
    /// using `top_n` groups.
    #[optimize(size)]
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

/// Aggregate of one process group (all PIDs sharing a normalized name).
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
/// fixture tree. `patterns` are the `--process-names` wildcards matched against
/// the *normalized* process name (see `normalize_process_name`); when empty,
/// the top `top_n` groups by aggregated RSS are emitted. `user_hz` converts
/// clock ticks to seconds (tests pass a known value).
#[optimize(speed)]
pub(crate) fn collect_from(
    proc_root: &Path,
    patterns: &[String],
    top_n: usize,
    user_hz: f64,
    batch: &mut MetricBatch,
) {
    let mut groups: BTreeMap<String, ProcGroup> = BTreeMap::new();
    let mut dir = proc_root.to_path_buf();
    let mut pid_str = String::with_capacity(12);
    let mut comm_buf = String::with_capacity(64);
    let mut cmdline_buf = Vec::with_capacity(256);
    let mut text_buf = String::with_capacity(1024);

    for pid in list_pids(proc_root) {
        pid_str.clear();
        let _ = write!(&mut pid_str, "{pid}");
        dir.push(&pid_str);

        dir.push("comm");
        comm_buf.clear();
        let comm_ok = read_file_into(&dir, &mut comm_buf);
        dir.pop();
        let comm = comm_buf.trim();
        if !comm_ok || comm.is_empty() {
            dir.pop();
            continue; // vanished or unreadable
        }

        dir.push("cmdline");
        cmdline_buf.clear();
        let _ = read_bytes_into(&dir, &mut cmdline_buf);
        dir.pop();
        let name = normalize_process_name(comm, &cmdline_buf);

        dir.push("stat");
        text_buf.clear();
        let stat = if read_file_into(&dir, &mut text_buf) {
            parse_stat(text_buf.lines().next().unwrap_or(""))
        } else {
            None
        };
        dir.pop();
        let Some(stat) = stat else {
            dir.pop();
            continue;
        };

        dir.push("status");
        text_buf.clear();
        let status = if read_file_into(&dir, &mut text_buf) {
            parse_status(&text_buf).unwrap_or_default()
        } else {
            StatusFields::default()
        };
        dir.pop();

        // `/proc/<pid>/io` and `/proc/<pid>/fd` are readable only by the
        // process owner (or root). EACCES is expected for a non-root exporter;
        // such processes contribute zero to those metrics rather than error.
        dir.push("io");
        text_buf.clear();
        let io = if read_file_into(&dir, &mut text_buf) {
            parse_io(&text_buf)
        } else {
            None
        };
        dir.pop();

        dir.push("fd");
        let fds = count_fd_entries(&dir);
        dir.pop();
        dir.pop();

        let group = groups.entry(name).or_insert_with_key(|k| ProcGroup {
            name: k.clone(),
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
        ranked.truncate(top_n);
        ranked
    } else {
        groups
            .values()
            .filter(|g| match_pattern(&g.name, patterns))
            .collect()
    };

    if selected.is_empty() {
        return;
    }

    let inv_hz = 1.0 / user_hz;
    let mut cpu_writer = batch.start_points(selected.len() * 4);
    let mut usage_writer = batch.start_points(selected.len());
    let mut vsize_writer = batch.start_points(selected.len());
    let mut swap_writer = batch.start_points(selected.len());
    let mut disk_io_writer = batch.start_points(selected.len() * 2);
    let mut disk_ops_writer = batch.start_points(selected.len() * 2);
    let mut fd_writer = batch.start_points(selected.len());
    let mut thread_writer = batch.start_points(selected.len());
    let mut count_writer = batch.start_points(selected.len());

    for group in selected {
        let name = group.name.as_str();

        cpu_writer.push(
            group.utime_ticks as f64 * inv_hz,
            &[("process_name", name), ("state", "user")],
        );
        cpu_writer.push(
            group.stime_ticks as f64 * inv_hz,
            &[("process_name", name), ("state", "system")],
        );
        cpu_writer.push(
            group.cutime_ticks as f64 * inv_hz,
            &[("process_name", name), ("state", "user_children")],
        );
        cpu_writer.push(
            group.cstime_ticks as f64 * inv_hz,
            &[("process_name", name), ("state", "system_children")],
        );

        usage_writer.push(group.rss_bytes as f64, &[("process_name", name)]);
        vsize_writer.push(group.vsize_bytes as f64, &[("process_name", name)]);
        swap_writer.push(group.swap_bytes as f64, &[("process_name", name)]);

        disk_io_writer.push(
            group.read_bytes as f64,
            &[("process_name", name), ("direction", "read")],
        );
        disk_io_writer.push(
            group.write_bytes as f64,
            &[("process_name", name), ("direction", "write")],
        );
        disk_ops_writer.push(
            group.syscr as f64,
            &[("process_name", name), ("direction", "read")],
        );
        disk_ops_writer.push(
            group.syscw as f64,
            &[("process_name", name), ("direction", "write")],
        );

        fd_writer.push(group.fds as f64, &[("process_name", name)]);
        thread_writer.push(group.threads as f64, &[("process_name", name)]);
        count_writer.push(group.count as f64, &[("process_name", name)]);
    }

    batch.finish_counter(
        "system.process.cpu.time",
        "Process CPU time",
        "s",
        cpu_writer,
    );
    batch.finish_gauge(
        "system.process.memory.usage",
        "Process resident memory usage",
        "By",
        usage_writer,
    );
    batch.finish_gauge(
        "system.process.memory.virtual",
        "Process virtual memory size",
        "By",
        vsize_writer,
    );
    batch.finish_gauge(
        "system.process.memory.swap",
        "Process swapped-out memory",
        "By",
        swap_writer,
    );
    batch.finish_counter(
        "system.process.disk.io",
        "Process disk I/O bytes",
        "By",
        disk_io_writer,
    );
    batch.finish_counter(
        "system.process.disk.operations",
        "Process disk I/O operations",
        "{ops}",
        disk_ops_writer,
    );
    batch.finish_gauge(
        "system.process.open_file_descriptors",
        "Process open file descriptors",
        "{fds}",
        fd_writer,
    );
    batch.finish_gauge(
        "system.process.threads",
        "Process thread count",
        "{threads}",
        thread_writer,
    );
    batch.finish_gauge(
        "system.process.count",
        "Number of processes in the group",
        "{processes}",
        count_writer,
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
#[optimize(speed)]
pub(crate) fn parse_stat(line: &str) -> Option<StatFields> {
    let open = line.find('(')?;
    let close = line.rfind(')')?;
    if close <= open {
        return None;
    }
    let mut rest = line[close + 1..].split_ascii_whitespace().skip(11);
    let utime = rest.next()?.parse::<u64>().ok()?;
    let stime = rest.next()?.parse::<u64>().ok()?;
    let cutime = rest.next()?.parse::<i64>().ok()?;
    let cstime = rest.next()?.parse::<i64>().ok()?;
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

/// Returns true when `name` matches the per-tab browser helper pattern
/// "browser <N> tab" or "browser <N> …" where `<N>` is one or more ASCII
/// digits.  This covers comm / argv[0] values such as `browser 3 tab`,
/// `browser 13 tab`, `browser 7 tab`, `browser 10 tab`, etc.
fn is_browser_tab_name(name: &str) -> bool {
    let rest = match name.strip_prefix("browser ") {
        Some(r) => r,
        None => return false,
    };
    // Find where the leading digits end.
    let digits_end = rest
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(rest.len());
    if digits_end == 0 {
        return false; // no digits after "browser "
    }
    // After the digits, the string must either end or continue with
    // a space (e.g. " tab", " something").
    let after = &rest[digits_end..];
    after.is_empty() || after.starts_with(' ')
}

/// Simple zero-allocation glob match where `*` matches any run of characters
/// (including empty). No regex, no character classes.
///
/// Byte-slice matching is UTF-8 safe because `b'*'` (0x2A) is ASCII and can
/// never appear inside a multi-byte UTF-8 sequence.
#[optimize(speed)]
pub(crate) fn glob_match(pattern: &str, name: &str) -> bool {
    let p = pattern.as_bytes();
    let n = name.as_bytes();
    let (mut i, mut j) = (0usize, 0usize);
    let mut last_star: Option<usize> = None;
    let mut backtrack_name_pos = 0usize;

    while j < n.len() {
        if i < p.len() && p[i] == n[j] {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == b'*' {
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
    while i < p.len() && p[i] == b'*' {
        i += 1;
    }
    i == p.len()
}

/// True when `comm` matches any of the wildcard `patterns`.
#[optimize(speed)]
pub(crate) fn match_pattern(comm: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| glob_match(p, comm))
}

/// List PIDs under a procfs root: directory entries whose name is purely
/// ASCII digits, sorted ascending. Non-numeric entries (`cpuinfo`, `net`,
/// `not-a-pid`, …) are ignored.
#[optimize(speed)]
pub(crate) fn list_pids(proc_root: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut pids: Vec<u32> = Vec::with_capacity(256);
    for entry in entries.flatten() {
        let os_name = entry.file_name();
        let bytes = os_name.as_encoded_bytes();
        if bytes.is_empty() || !bytes.iter().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(bytes)
            && let Ok(pid) = s.parse::<u32>()
        {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

/// Read `/proc/<pid>/comm` (the command name), trimmed. `None` when the
/// file is missing, unreadable, or empty.
#[cfg(test)]
pub(crate) fn read_comm(proc_root: &Path, pid: u32) -> Option<String> {
    let content = std::fs::read_to_string(proc_root.join(pid.to_string()).join("comm")).ok()?;
    let trimmed = content.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Count the entries of `/proc/<pid>/fd` (open file descriptors). `None` on
/// any read error — notably EACCES when the process belongs to another user.
#[optimize(speed)]
fn count_fd_entries(fd_dir: &Path) -> Option<u64> {
    let entries = std::fs::read_dir(fd_dir).ok()?;
    Some(entries.filter(|e| e.is_ok()).count() as u64)
}

#[optimize(speed)]
fn read_file_into(path: &Path, buf: &mut String) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    f.read_to_string(buf).is_ok()
}

#[optimize(speed)]
fn read_bytes_into(path: &Path, buf: &mut Vec<u8>) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    f.read_to_end(buf).is_ok()
}

/// Extract argv[0] from NUL-separated cmdline bytes. Returns the first
/// NUL-terminated segment with trailing whitespace stripped.
/// Returns `None` when cmdline is empty or argv[0] is empty/whitespace.
#[optimize(speed)]
fn extract_argv0(cmdline_raw: &[u8]) -> Option<&str> {
    if cmdline_raw.is_empty() {
        return None;
    }
    let arg = match cmdline_raw.split_once(|&b| b == 0) {
        Some((first, _)) => first,
        None => cmdline_raw,
    };
    let s = std::str::from_utf8(arg).ok()?;
    let trimmed = s.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Return the basename (final path component after the last `/`) of `path`.
fn basename(path: &str) -> &str {
    path.rfind('/').map(|i| &path[i + 1..]).unwrap_or(path)
}

/// Normalize a process name from its `/proc/<pid>/comm` and
/// `/proc/<pid>/cmdline`.  Firefox, LibreOffice, Chromium/Chrome, and
/// per-tab browser helper processes are rolled up under canonical
/// names.  General binaries use the basename of argv[0] (with cosmetic
/// cleanup); kernel threads and other processes whose cmdline is empty
/// fall back to comm.
pub fn normalize_process_name(comm: &str, cmdline_raw: &[u8]) -> String {
    let argv0 = extract_argv0(cmdline_raw);
    let argv0_basename = argv0.map(basename);

    // ── Firefox ──────────────────────────────────────────────
    let is_firefox_argv = argv0_basename.is_some_and(|b| b == "firefox" || b == "firefox-bin");
    let is_firefox_helper = matches!(
        comm,
        "Isolated Web Co" | "WebExtensions" | "RDD Process" | "Socket Process" | "Privileged Cont"
    );
    let firefox_in_argv = argv0.is_some_and(|a| a.contains("firefox"));

    if is_firefox_argv || (is_firefox_helper && firefox_in_argv) {
        return "firefox".to_string();
    }

    // ── LibreOffice ──────────────────────────────────────────
    if let Some(bn) = argv0_basename
        && (bn == "soffice.bin" || bn == "oosplash" || bn.starts_with("libreoffice"))
    {
        return "libreoffice".to_string();
    }
    if comm == "soffice.bin" || comm == "oosplash" || comm.starts_with("libreoffice") {
        return "libreoffice".to_string();
    }

    // ── Chromium / Chrome ────────────────────────────────────
    if let Some(bn) = argv0_basename
        && (bn == "chrome" || bn == "chromium" || bn == "chromium-browser")
    {
        return "chrome".to_string();
    }

    // ── Browser per-tab helpers ──────────────────────────────
    // Fold "browser <N> tab" (and similar) into "browser" so
    // individual tabs never create separate time series.
    if is_browser_tab_name(comm) {
        return "browser".to_string();
    }
    if let Some(bn) = argv0_basename
        && is_browser_tab_name(bn)
    {
        return "browser".to_string();
    }
    // Also fold generic "tab" / "Web Content" helpers when the
    // cmdline points to a known browser.
    if (comm == "tab" || comm == "Web Content")
        && argv0.is_some_and(|a| {
            a.contains("browser")
                || a.contains("firefox")
                || a.contains("chrome")
                || a.contains("chromium")
        })
    {
        return "browser".to_string();
    }

    // ── General case ─────────────────────────────────────────
    if let Some(bn) = argv0_basename {
        // Strip trailing ": ..." pattern (e.g. "docker-proxy: some desc")
        let cleaned = match bn.find(": ") {
            Some(pos) => &bn[..pos],
            None => bn,
        };
        // Strip trailing ':' or ' ' chars
        let cleaned = cleaned.trim_end_matches([':', ' ']);
        // Drop well-known binary suffixes
        let cleaned = cleaned
            .strip_suffix("-bin")
            .or_else(|| cleaned.strip_suffix(".bin"))
            .unwrap_or(cleaned);
        if !cleaned.is_empty() {
            return cleaned.to_string();
        }
    }

    // Fall back to the raw comm value.
    comm.to_string()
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

    // ---------------------------------------------------------------
    // normalize_process_name unit tests
    // ---------------------------------------------------------------

    /// Build NUL-separated cmdline bytes from string slices.
    fn cmdline(args: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for (i, a) in args.iter().enumerate() {
            if i > 0 {
                v.push(0);
            }
            v.extend_from_slice(a.as_bytes());
        }
        if !args.is_empty() {
            v.push(0); // trailing NUL as real /proc/<pid>/cmdline has
        }
        v
    }

    #[test]
    fn test_normalize_firefox_main_binary() {
        // argv[0] basename = "firefox"
        assert_eq!(
            normalize_process_name("firefox", &cmdline(&["/usr/lib/firefox/firefox"])),
            "firefox"
        );
        // firefox-bin variant
        assert_eq!(
            normalize_process_name("firefox-bin", &cmdline(&["/usr/lib/firefox/firefox-bin"])),
            "firefox"
        );
    }

    #[test]
    fn test_normalize_firefox_helper_isolated_web_co() {
        // comm = "Isolated Web Co", argv[0] contains "firefox"
        assert_eq!(
            normalize_process_name(
                "Isolated Web Co",
                &cmdline(&["/usr/lib/firefox/firefox", "-contentproc"])
            ),
            "firefox"
        );
    }

    #[test]
    fn test_normalize_firefox_helper_web_extensions() {
        assert_eq!(
            normalize_process_name(
                "WebExtensions",
                &cmdline(&["/usr/lib/firefox/firefox", "-extension"])
            ),
            "firefox"
        );
    }

    #[test]
    fn test_normalize_firefox_helper_rdd_process() {
        assert_eq!(
            normalize_process_name(
                "RDD Process",
                &cmdline(&["/usr/lib/firefox/firefox", "-rdd"])
            ),
            "firefox"
        );
    }

    #[test]
    fn test_normalize_firefox_helper_socket_process() {
        assert_eq!(
            normalize_process_name(
                "Socket Process",
                &cmdline(&["/usr/lib/firefox/firefox", "-socket"])
            ),
            "firefox"
        );
    }

    #[test]
    fn test_normalize_firefox_helper_privileged_cont() {
        assert_eq!(
            normalize_process_name(
                "Privileged Cont",
                &cmdline(&["/usr/lib/firefox/firefox", "-privileged"])
            ),
            "firefox"
        );
    }

    #[test]
    fn test_normalize_firefox_helper_no_firefox_in_argv() {
        // Helper comm but argv[0] does NOT contain "firefox" — fall through
        // to general case (basename of argv[0]).
        let name =
            normalize_process_name("Isolated Web Co", &cmdline(&["/usr/bin/something-else"]));
        // Not firefox — falls through to general basename
        assert_eq!(name, "something-else");
    }

    #[test]
    fn test_normalize_libreoffice_soffice_bin() {
        assert_eq!(
            normalize_process_name(
                "soffice.bin",
                &cmdline(&["/usr/lib/libreoffice/program/soffice.bin", "--writer"])
            ),
            "libreoffice"
        );
    }

    #[test]
    fn test_normalize_libreoffice_oosplash() {
        assert_eq!(
            normalize_process_name(
                "oosplash",
                &cmdline(&["/usr/lib/libreoffice/program/oosplash"])
            ),
            "libreoffice"
        );
    }

    #[test]
    fn test_normalize_libreoffice_comm_starts_with() {
        // comm starts with "libreoffice", empty cmdline (e.g. short-lived helper)
        assert_eq!(
            normalize_process_name("libreoffice-writer", &[]),
            "libreoffice"
        );
    }

    #[test]
    fn test_normalize_chrome() {
        assert_eq!(
            normalize_process_name("chrome", &cmdline(&["/opt/google/chrome/chrome"])),
            "chrome"
        );
    }

    #[test]
    fn test_normalize_chromium() {
        assert_eq!(
            normalize_process_name("chromium", &cmdline(&["/usr/lib/chromium/chromium"])),
            "chrome"
        );
    }

    #[test]
    fn test_normalize_chromium_browser() {
        assert_eq!(
            normalize_process_name("chromium-browser", &cmdline(&["/usr/bin/chromium-browser"])),
            "chrome"
        );
    }

    #[test]
    fn test_normalize_kernel_thread_empty_cmdline() {
        // Kernel threads have an empty cmdline — fall back to comm.
        assert_eq!(normalize_process_name("kworker/0:1", &[]), "kworker/0:1");
    }

    #[test]
    fn test_normalize_general_basename() {
        // Regular binary: basename of argv[0].
        assert_eq!(
            normalize_process_name("dockerd", &cmdline(&["/usr/bin/dockerd"])),
            "dockerd"
        );
    }

    #[test]
    fn test_normalize_strips_bin_suffix() {
        // "-bin" suffix stripped from basename.
        assert_eq!(
            normalize_process_name("some-bin", &cmdline(&["/usr/local/bin/some-bin"])),
            "some"
        );
    }

    #[test]
    fn test_normalize_strips_dot_bin_suffix() {
        // ".bin" suffix stripped from basename.
        assert_eq!(
            normalize_process_name("foo.bin", &cmdline(&["/opt/app/foo.bin"])),
            "foo"
        );
    }

    #[test]
    fn test_normalize_trailing_colon_space() {
        // Trailing ": " stripped (e.g. docker-proxy variant).
        assert_eq!(
            normalize_process_name(
                "docker-proxy",
                &cmdline(&["/usr/bin/docker-proxy: some args"])
            ),
            "docker-proxy"
        );
    }

    #[test]
    fn test_normalize_empty_argv0_falls_back_to_comm() {
        // argv[0] is empty string — fall back to comm.
        let raw: Vec<u8> = vec![0]; // just a NUL, argv[0] is empty
        assert_eq!(normalize_process_name("my-daemon", &raw), "my-daemon");
    }

    #[test]
    fn test_normalize_cmdline_only_nuls() {
        // cmdline is all NUL bytes — argv[0] is empty, fall back.
        let raw: Vec<u8> = vec![0, 0, 0];
        assert_eq!(
            normalize_process_name("kernel-thread", &raw),
            "kernel-thread"
        );
    }

    // ---------------------------------------------------------------
    // Firefox / LibreOffice aggregation fixture + integration test
    // ---------------------------------------------------------------

    const STAT_FIREFOX_100: &str =
        "100 (Isolated Web Co) S 1 1 1 0 -1 4194304 100 0 0 0 50 10 0 0 5 0 0 50000 0 0\n";
    const STAT_FIREFOX_101: &str =
        "101 (WebExtensions) S 1 1 1 0 -1 4194304 50 0 0 0 30 5 0 0 3 0 0 30000 0 0\n";
    const STAT_FIREFOX_102: &str =
        "102 (RDD Process) S 1 1 1 0 -1 4194304 30 0 0 0 20 5 0 0 2 0 0 20000 0 0\n";
    const STAT_LO_103: &str =
        "103 (soffice.bin) S 1 1 1 0 -1 4194304 200 0 0 0 100 20 0 0 4 0 0 80000 0 0\n";
    const STAT_KWORKER_200: &str =
        "200 (kworker/0:1) S 0 2 0 0 -1 4194304 5 0 0 0 1 0 0 0 1 0 0 0 0 0\n";

    /// Build a fixture tree exercising Firefox / LibreOffice / kernel-thread
    /// normalization.
    ///
    /// ```text
    /// 100/   Isolated Web Co  + firefox cmdline
    /// 101/   WebExtensions    + firefox cmdline
    /// 102/   RDD Process      + firefox cmdline
    /// 103/   soffice.bin      + libreoffice cmdline
    /// 200/   kworker/0:1      + empty cmdline
    /// ```
    fn norm_fixture_tree(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("rne-process-norm-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        fn write(root: &Path, rel: &str, content: &str) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, content).unwrap();
        }

        fn write_bytes(root: &Path, rel: &str, content: &[u8]) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, content).unwrap();
        }

        // pid 100 — Firefox "Isolated Web Co" helper
        write(&root, "100/comm", "Isolated Web Co\n");
        write_bytes(
            &root,
            "100/cmdline",
            &cmdline(&["/usr/lib/firefox/firefox", "-contentproc"]),
        );
        write(&root, "100/stat", STAT_FIREFOX_100);
        write(
            &root,
            "100/status",
            "Name:\tIsolated Web Co\nVmSize:\t 100000 kB\nVmRSS:\t  50000 kB\nVmSwap:\t      0 kB\nThreads:\t5\n",
        );
        write(
            &root,
            "100/io",
            "read_bytes: 1000\nwrite_bytes: 2000\nsyscr: 3\nsyscw: 4\n",
        );

        // pid 101 — Firefox "WebExtensions" helper
        write(&root, "101/comm", "WebExtensions\n");
        write_bytes(
            &root,
            "101/cmdline",
            &cmdline(&["/usr/lib/firefox/firefox", "-extension"]),
        );
        write(&root, "101/stat", STAT_FIREFOX_101);
        write(
            &root,
            "101/status",
            "Name:\tWebExtensions\nVmSize:\t  60000 kB\nVmRSS:\t  30000 kB\nVmSwap:\t      0 kB\nThreads:\t3\n",
        );
        write(
            &root,
            "101/io",
            "read_bytes: 500\nwrite_bytes: 1000\nsyscr: 2\nsyscw: 1\n",
        );

        // pid 102 — Firefox "RDD Process" helper
        write(&root, "102/comm", "RDD Process\n");
        write_bytes(
            &root,
            "102/cmdline",
            &cmdline(&["/usr/lib/firefox/firefox", "-rdd"]),
        );
        write(&root, "102/stat", STAT_FIREFOX_102);
        write(
            &root,
            "102/status",
            "Name:\tRDD Process\nVmSize:\t  40000 kB\nVmRSS:\t  20000 kB\nVmSwap:\t      0 kB\nThreads:\t2\n",
        );
        write(
            &root,
            "102/io",
            "read_bytes: 200\nwrite_bytes: 500\nsyscr: 1\nsyscw: 1\n",
        );

        // pid 103 — LibreOffice (soffice.bin)
        write(&root, "103/comm", "soffice.bin\n");
        write_bytes(
            &root,
            "103/cmdline",
            &cmdline(&["/usr/lib/libreoffice/program/soffice.bin", "--writer"]),
        );
        write(&root, "103/stat", STAT_LO_103);
        write(
            &root,
            "103/status",
            "Name:\tsoffice.bin\nVmSize:\t 160000 kB\nVmRSS:\t  80000 kB\nVmSwap:\t      0 kB\nThreads:\t4\n",
        );
        write(
            &root,
            "103/io",
            "read_bytes: 5000\nwrite_bytes: 8000\nsyscr: 10\nsyscw: 12\n",
        );

        // pid 200 — kernel thread (empty cmdline)
        write(&root, "200/comm", "kworker/0:1\n");
        write_bytes(&root, "200/cmdline", &[]);
        write(&root, "200/stat", STAT_KWORKER_200);
        write(
            &root,
            "200/status",
            "Name:\tkworker/0:1\nState:\tI (idle)\nThreads:\t1\n",
        );

        root
    }

    #[test]
    fn test_collect_from_firefox_aggregation() {
        // 3 Firefox helper PIDs + 1 LibreOffice + 1 kernel thread.
        // user_hz = 100.
        let root = norm_fixture_tree("ffagg");
        let mut batch = MetricBatch::new("test".into());
        // Match all processes (empty patterns = top-N mode; 10 is enough).
        collect_from(&root, &[], 10, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        // We expect 3 groups: firefox, libreoffice, kworker/0:1
        let counts = metric_points(&req, "system.process.count").unwrap();
        assert_eq!(counts.len(), 3);

        // Firefox group: 3 PIDs aggregated
        let ff_count = find_point(counts, &[("process_name", "firefox")]).unwrap();
        approx(point_value(ff_count), 3.0);

        // LibreOffice: 1 PID
        let lo_count = find_point(counts, &[("process_name", "libreoffice")]).unwrap();
        approx(point_value(lo_count), 1.0);

        // Kernel thread: 1 PID
        let kw_count = find_point(counts, &[("process_name", "kworker/0:1")]).unwrap();
        approx(point_value(kw_count), 1.0);

        // Firefox CPU time: 3 PIDs aggregated (50+30+20 user, 10+5+5 system ticks)
        let cpu = metric_points(&req, "system.process.cpu.time").unwrap();
        assert_eq!(cpu.len(), 12); // 3 groups × 4 states
        approx(
            point_value(
                find_point(cpu, &[("process_name", "firefox"), ("state", "user")]).unwrap(),
            ),
            1.0, // (50+30+20)/100
        );
        approx(
            point_value(
                find_point(cpu, &[("process_name", "firefox"), ("state", "system")]).unwrap(),
            ),
            0.2, // (10+5+5)/100
        );
        approx(
            point_value(
                find_point(cpu, &[("process_name", "libreoffice"), ("state", "user")]).unwrap(),
            ),
            1.0, // 100/100
        );

        // Firefox memory: 50000+30000+20000 = 100000 kB RSS
        let usage = metric_points(&req, "system.process.memory.usage").unwrap();
        approx(
            point_value(find_point(usage, &[("process_name", "firefox")]).unwrap()),
            100_000.0 * 1024.0,
        );
        // LibreOffice memory: 80000 kB RSS
        approx(
            point_value(find_point(usage, &[("process_name", "libreoffice")]).unwrap()),
            80_000.0 * 1024.0,
        );
        // Kernel thread: no VmRSS line → 0 bytes
        approx(
            point_value(find_point(usage, &[("process_name", "kworker/0:1")]).unwrap()),
            0.0,
        );

        // Firefox threads: 5+3+2 = 10
        let threads = metric_points(&req, "system.process.threads").unwrap();
        approx(
            point_value(find_point(threads, &[("process_name", "firefox")]).unwrap()),
            10.0,
        );
        approx(
            point_value(find_point(threads, &[("process_name", "libreoffice")]).unwrap()),
            4.0,
        );
        approx(
            point_value(find_point(threads, &[("process_name", "kworker/0:1")]).unwrap()),
            1.0,
        );

        // Firefox disk I/O: read_bytes 1000+500+200=1700
        let disk_io = metric_points(&req, "system.process.disk.io").unwrap();
        approx(
            point_value(
                find_point(
                    disk_io,
                    &[("process_name", "firefox"), ("direction", "read")],
                )
                .unwrap(),
            ),
            1700.0,
        );
        approx(
            point_value(
                find_point(
                    disk_io,
                    &[("process_name", "firefox"), ("direction", "write")],
                )
                .unwrap(),
            ),
            3500.0, // 2000+1000+500
        );
    }

    #[test]
    fn test_collect_from_pattern_matches_normalized_name() {
        // --process-names firefox should match the *normalized* group name.
        let root = norm_fixture_tree("ffpat");
        let mut batch = MetricBatch::new("test".into());
        let patterns: Vec<String> = vec!["firefox".into()];
        collect_from(&root, &patterns, 25, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        let counts = metric_points(&req, "system.process.count").unwrap();
        assert_eq!(counts.len(), 1);
        assert!(find_point(counts, &[("process_name", "firefox")]).is_some());
        assert!(find_point(counts, &[("process_name", "libreoffice")]).is_none());
        assert!(find_point(counts, &[("process_name", "kworker/0:1")]).is_none());
    }

    #[test]
    fn test_collect_from_pattern_matches_kernel_thread() {
        // --process-names kworker* should match kernel threads by normalized name.
        let root = norm_fixture_tree("kwpat");
        let mut batch = MetricBatch::new("test".into());
        let patterns: Vec<String> = vec!["kworker*".into()];
        collect_from(&root, &patterns, 25, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        let counts = metric_points(&req, "system.process.count").unwrap();
        assert_eq!(counts.len(), 1);
        assert!(find_point(counts, &[("process_name", "kworker/0:1")]).is_some());
    }

    // ---------------------------------------------------------------
    // is_browser_tab_name
    // ---------------------------------------------------------------

    #[test]
    fn test_is_browser_tab_name_exact() {
        assert!(is_browser_tab_name("browser 3 tab"));
        assert!(is_browser_tab_name("browser 13 tab"));
        assert!(is_browser_tab_name("browser 7 tab"));
        assert!(is_browser_tab_name("browser 10 tab"));
        // digits-only suffix
        assert!(is_browser_tab_name("browser 42"));
        // digits + space + any word
        assert!(is_browser_tab_name("browser 1 something"));
    }

    #[test]
    fn test_is_browser_tab_name_negative() {
        // No digits after "browser "
        assert!(!is_browser_tab_name("browser tab"));
        assert!(!is_browser_tab_name("browser"));
        // Not starting with "browser "
        assert!(!is_browser_tab_name("mybrowser 3 tab"));
        assert!(!is_browser_tab_name("firefox"));
        assert!(!is_browser_tab_name(""));
    }

    // ---------------------------------------------------------------
    // normalize_process_name — browser tab folding
    // ---------------------------------------------------------------

    #[test]
    fn test_normalize_browser_tab_comm() {
        // comm = "browser 3 tab" with a browser cmdline
        assert_eq!(
            normalize_process_name("browser 3 tab", &cmdline(&["/usr/bin/browser", "3"])),
            "browser"
        );
        assert_eq!(
            normalize_process_name("browser 13 tab", &cmdline(&["/usr/bin/browser", "13"])),
            "browser"
        );
        assert_eq!(
            normalize_process_name("browser 7 tab", &cmdline(&["/usr/bin/browser", "7"])),
            "browser"
        );
    }

    #[test]
    fn test_normalize_browser_tab_argv0() {
        // argv[0] basename matches the browser <N> tab pattern
        assert_eq!(
            normalize_process_name(
                "browser",
                &cmdline(&["/usr/lib/browser/browser 3 tab", "--tab=3"])
            ),
            "browser"
        );
    }

    #[test]
    fn test_normalize_tab_helper() {
        // comm = "tab" with a generic browser in cmdline (not firefox/chrome)
        assert_eq!(
            normalize_process_name("tab", &cmdline(&["/usr/bin/browser", "--type=tab"])),
            "browser"
        );
        // comm = "tab" with chrome in cmdline — the more specific Chrome
        // check runs first and wins.
        assert_eq!(
            normalize_process_name(
                "tab",
                &cmdline(&["/opt/google/chrome/chrome", "--type=renderer"])
            ),
            "chrome"
        );
    }

    #[test]
    fn test_normalize_web_content_helper() {
        // comm = "Web Content" with firefox in cmdline — the more specific
        // Firefox check (argv[0] basename = "firefox") runs first and wins.
        assert_eq!(
            normalize_process_name(
                "Web Content",
                &cmdline(&["/usr/lib/firefox/firefox", "-contentproc"])
            ),
            "firefox"
        );
        // comm = "Web Content" with a generic browser in cmdline —
        // falls through to the browser tab folding.
        assert_eq!(
            normalize_process_name(
                "Web Content",
                &cmdline(&["/usr/lib/my-browser/browser", "--type=renderer"])
            ),
            "browser"
        );
    }

    #[test]
    fn test_normalize_tab_without_browser_cmdline_not_folded() {
        // comm = "tab" but cmdline does NOT point to a browser —
        // should fall through to the general case (basename of argv[0]).
        let name = normalize_process_name("tab", &cmdline(&["/usr/bin/something-else"]));
        assert_eq!(name, "something-else");
    }

    // ---------------------------------------------------------------
    // Browser tab aggregation fixture + integration test
    // ---------------------------------------------------------------

    const STAT_BROWSER_300: &str =
        "300 (browser 3 tab) S 1 1 1 0 -1 4194304 80 0 0 0 40 8 0 0 2 0 0 40000 0 0\n";
    const STAT_BROWSER_301: &str =
        "301 (browser 13 tab) S 1 1 1 0 -1 4194304 50 0 0 0 30 6 0 0 2 0 0 30000 0 0\n";
    const STAT_BROWSER_302: &str =
        "302 (browser 7 tab) S 1 1 1 0 -1 4194304 60 0 0 0 35 7 0 0 2 0 0 35000 0 0\n";

    /// Build a fixture tree exercising browser per-tab helper normalization.
    ///
    /// ```text
    /// 300/   browser 3 tab   + browser cmdline
    /// 301/   browser 13 tab  + browser cmdline
    /// 302/   browser 7 tab   + browser cmdline
    /// ```
    fn browser_fixture_tree(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("rne-process-browser-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        fn write(root: &Path, rel: &str, content: &str) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, content).unwrap();
        }

        fn write_bytes(root: &Path, rel: &str, content: &[u8]) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, content).unwrap();
        }

        // pid 300 — browser 3 tab
        write(&root, "300/comm", "browser 3 tab\n");
        write_bytes(&root, "300/cmdline", &cmdline(&["/usr/bin/browser", "3"]));
        write(&root, "300/stat", STAT_BROWSER_300);
        write(
            &root,
            "300/status",
            "Name:\tbrowser 3 tab\nVmSize:\t  80000 kB\nVmRSS:\t  40000 kB\nVmSwap:\t      0 kB\nThreads:\t2\n",
        );
        write(
            &root,
            "300/io",
            "read_bytes: 1000\nwrite_bytes: 500\nsyscr: 10\nsyscw: 5\n",
        );

        // pid 301 — browser 13 tab
        write(&root, "301/comm", "browser 13 tab\n");
        write_bytes(&root, "301/cmdline", &cmdline(&["/usr/bin/browser", "13"]));
        write(&root, "301/stat", STAT_BROWSER_301);
        write(
            &root,
            "301/status",
            "Name:\tbrowser 13 tab\nVmSize:\t  60000 kB\nVmRSS:\t  30000 kB\nVmSwap:\t      0 kB\nThreads:\t2\n",
        );
        write(
            &root,
            "301/io",
            "read_bytes: 800\nwrite_bytes: 400\nsyscr: 8\nsyscw: 4\n",
        );

        // pid 302 — browser 7 tab
        write(&root, "302/comm", "browser 7 tab\n");
        write_bytes(&root, "302/cmdline", &cmdline(&["/usr/bin/browser", "7"]));
        write(&root, "302/stat", STAT_BROWSER_302);
        write(
            &root,
            "302/status",
            "Name:\tbrowser 7 tab\nVmSize:\t  70000 kB\nVmRSS:\t  35000 kB\nVmSwap:\t      0 kB\nThreads:\t2\n",
        );
        write(
            &root,
            "302/io",
            "read_bytes: 900\nwrite_bytes: 450\nsyscr: 9\nsyscw: 5\n",
        );

        root
    }

    #[test]
    fn test_collect_from_browser_tab_aggregation() {
        // 3 browser tab PIDs — all must normalize to "browser" and
        // aggregate into a single group with count=3.
        let root = browser_fixture_tree("agg");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &[], 10, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        // Only one group: "browser"
        let counts = metric_points(&req, "system.process.count").unwrap();
        assert_eq!(counts.len(), 1);
        let bc = find_point(counts, &[("process_name", "browser")]).unwrap();
        approx(point_value(bc), 3.0);

        // CPU time: 40+30+35 user ticks, 8+6+7 system ticks (user_hz=100)
        let cpu = metric_points(&req, "system.process.cpu.time").unwrap();
        assert_eq!(cpu.len(), 4); // 1 group × 4 states
        approx(
            point_value(
                find_point(cpu, &[("process_name", "browser"), ("state", "user")]).unwrap(),
            ),
            1.05, // (40+30+35)/100
        );
        approx(
            point_value(
                find_point(cpu, &[("process_name", "browser"), ("state", "system")]).unwrap(),
            ),
            0.21, // (8+6+7)/100
        );

        // Memory RSS: 40000+30000+35000 = 105000 kB
        let usage = metric_points(&req, "system.process.memory.usage").unwrap();
        approx(
            point_value(find_point(usage, &[("process_name", "browser")]).unwrap()),
            105_000.0 * 1024.0,
        );

        // Threads: 2+2+2 = 6
        let threads = metric_points(&req, "system.process.threads").unwrap();
        approx(
            point_value(find_point(threads, &[("process_name", "browser")]).unwrap()),
            6.0,
        );

        // Disk I/O: read_bytes 1000+800+900 = 2700
        let disk_io = metric_points(&req, "system.process.disk.io").unwrap();
        approx(
            point_value(
                find_point(
                    disk_io,
                    &[("process_name", "browser"), ("direction", "read")],
                )
                .unwrap(),
            ),
            2700.0,
        );
        approx(
            point_value(
                find_point(
                    disk_io,
                    &[("process_name", "browser"), ("direction", "write")],
                )
                .unwrap(),
            ),
            1350.0, // 500+400+450
        );
    }

    #[test]
    fn test_collect_from_browser_pattern_match() {
        // --process-names browser should match the normalized group.
        let root = browser_fixture_tree("pat");
        let mut batch = MetricBatch::new("test".into());
        let patterns: Vec<String> = vec!["browser".into()];
        collect_from(&root, &patterns, 25, 100.0, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        let counts = metric_points(&req, "system.process.count").unwrap();
        assert_eq!(counts.len(), 1);
        assert!(find_point(counts, &[("process_name", "browser")]).is_some());
    }

    #[test]
    fn test_normalize_dockerd_basename() {
        // dockerd with full path argv[0] — basename is "dockerd".
        assert_eq!(
            normalize_process_name("dockerd", &cmdline(&["/usr/bin/dockerd", "-H", "fd://"])),
            "dockerd"
        );
    }

    #[test]
    fn test_normalize_postgres() {
        assert_eq!(
            normalize_process_name(
                "postgres",
                &cmdline(&[
                    "/usr/lib/postgresql/16/bin/postgres",
                    "-D",
                    "/var/lib/postgresql/16/main"
                ])
            ),
            "postgres"
        );
    }

    #[test]
    fn test_normalize_systemd_journald() {
        assert_eq!(
            normalize_process_name(
                "systemd-journal",
                &cmdline(&["/usr/lib/systemd/systemd-journald"])
            ),
            "systemd-journald"
        );
    }

    #[test]
    fn test_extract_argv0_simple() {
        let raw = cmdline(&["/usr/bin/foo", "--bar"]);
        assert_eq!(extract_argv0(&raw), Some("/usr/bin/foo"));
    }

    #[test]
    fn test_extract_argv0_empty() {
        assert_eq!(extract_argv0(&[]), None);
    }

    #[test]
    fn test_extract_argv0_trailing_colon_space() {
        // extract_argv0 only strips trailing whitespace; ": ..." stripping
        // is done later in normalize_process_name on the basename.
        let raw = cmdline(&["/usr/bin/docker-proxy: some args"]);
        assert_eq!(
            extract_argv0(&raw),
            Some("/usr/bin/docker-proxy: some args")
        );
    }

    #[test]
    fn test_basename() {
        assert_eq!(basename("/usr/bin/dockerd"), "dockerd");
        assert_eq!(basename("firefox"), "firefox");
        assert_eq!(basename("/"), "");
        assert_eq!(basename("/usr/lib/firefox/firefox"), "firefox");
    }
}
