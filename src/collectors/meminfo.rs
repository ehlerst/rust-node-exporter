use crate::metrics::MetricBatch;

/// Extracted `/proc/meminfo` fields in kB (stack-allocated, zero heap usage).
#[derive(Default)]
struct MemInfo {
    mem_total: Option<u64>,
    mem_free: u64,
    mem_available: u64,
    buffers: u64,
    cached: u64,
    sreclaimable: u64,
    swap_total: u64,
    swap_free: u64,
}

/// Collect memory metrics from /proc/meminfo.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    super::read_proc_with("/proc/meminfo", |content| collect_from(content, batch));
}

#[optimize(speed)]
fn collect_from(content: &str, batch: &mut MetricBatch) {
    let info = parse_meminfo_struct(content);

    let total_kb = info.mem_total.unwrap_or(0);
    let used_kb =
        total_kb.saturating_sub(info.mem_free + info.buffers + info.cached + info.sreclaimable);

    let mut mem_writer = batch.start_points(6);
    for (state, value) in [
        ("total", total_kb),
        ("free", info.mem_free),
        ("available", info.mem_available),
        ("buffers", info.buffers),
        ("cached", info.cached),
        ("used", used_kb),
    ] {
        mem_writer.push(value as f64 * 1024.0, &[("state", state)]);
    }
    batch.finish_gauge(
        "system.memory.usage",
        "Memory usage by state",
        "By",
        mem_writer,
    );

    // Memory utilization (fraction)
    let total_for_util = info.mem_total.unwrap_or(1);
    let used = total_for_util.saturating_sub(info.mem_available);
    let utilization = if total_for_util > 0 {
        used as f64 / total_for_util as f64
    } else {
        0.0
    };
    batch.add_gauge_one(
        "system.memory.utilization",
        "Memory utilization (fraction 0-1)",
        "1",
        utilization,
    );

    // Swap usage
    let swap_used = info.swap_total.saturating_sub(info.swap_free);
    let mut swap_writer = batch.start_points(3);
    swap_writer.push(info.swap_total as f64 * 1024.0, &[("state", "total")]);
    swap_writer.push(info.swap_free as f64 * 1024.0, &[("state", "free")]);
    swap_writer.push(swap_used as f64 * 1024.0, &[("state", "used")]);
    batch.finish_gauge(
        "system.memory.swap.usage",
        "Swap usage by state",
        "By",
        swap_writer,
    );
}

/// Single-pass zero-allocation `/proc/meminfo` parser.
#[optimize(speed)]
fn parse_meminfo_struct(content: &str) -> MemInfo {
    let mut info = MemInfo::default();
    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = rest
            .split_ascii_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok());
        let Some(val) = val else { continue };
        match key {
            "MemTotal" => info.mem_total = Some(val),
            "MemFree" => info.mem_free = val,
            "MemAvailable" => info.mem_available = val,
            "Buffers" => info.buffers = val,
            "Cached" => info.cached = val,
            "SReclaimable" => info.sreclaimable = val,
            "SwapTotal" => info.swap_total = val,
            "SwapFree" => info.swap_free = val,
            _ => {}
        }
    }
    info
}

/// Parse /proc/meminfo into a key→kB map.
#[cfg(test)]
fn parse_meminfo(content: &str) -> std::collections::HashMap<&str, u64> {
    let mut map = std::collections::HashMap::new();
    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let value_str = rest.split_ascii_whitespace().next().unwrap_or("0");
        if let Ok(val) = value_str.parse::<u64>() {
            map.insert(key.trim(), val);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    const FIXTURE: &str = "\
MemTotal:       16384000 kB
MemFree:         8192000 kB
MemAvailable:   12288000 kB
Buffers:          512000 kB
Cached:          2048000 kB
SwapCached:            0 kB
Active:          4096000 kB
Inactive:        2048000 kB
SwapTotal:       8192000 kB
SwapFree:        7168000 kB
SReclaimable:     256000 kB
";

    #[test]
    fn test_parse_meminfo() {
        let map = parse_meminfo(FIXTURE);
        assert_eq!(map.get("MemTotal"), Some(&16384000));
        assert_eq!(map.get("MemFree"), Some(&8192000));
        assert_eq!(map.get("SwapTotal"), Some(&8192000));
    }

    #[test]
    fn test_collect_meminfo() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        // Should have: memory.usage, memory.utilization, memory.swap.usage
        assert_eq!(metrics.len(), 3);

        let mem_usage = metrics
            .iter()
            .find(|m| m.name == "system.memory.usage")
            .expect("memory.usage");
        assert_eq!(mem_usage.unit, "By");
    }

    #[test]
    fn test_memory_utilization() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        let util_metric = metrics
            .iter()
            .find(|m| m.name == "system.memory.utilization")
            .expect("memory.utilization");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Gauge(g)) =
            &util_metric.data
        {
            let dp = &g.data_points[0];
            if let Some(
                crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(
                    v,
                ),
            ) = dp.value
            {
                // Total=16384000, Available=12288000, Used=4096000, Util=0.25
                assert!((v - 0.25).abs() < 0.01);
            } else {
                panic!("expected double");
            }
        } else {
            panic!("expected Gauge");
        }
    }
}
