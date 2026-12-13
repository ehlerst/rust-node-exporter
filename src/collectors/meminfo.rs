use crate::metrics::{DataPoint, MetricBatch};
use std::collections::HashMap;

/// Collect memory metrics from /proc/meminfo.
pub fn collect(batch: &mut MetricBatch) {
    let content = super::read_proc("/proc/meminfo");
    collect_from(&content, batch);
}

fn collect_from(content: &str, batch: &mut MetricBatch) {
    let map = parse_meminfo(content);

    // Memory usage by state
    let mut mem_points: Vec<DataPoint> = Vec::with_capacity(6);
    for (state, key) in [
        ("total", "MemTotal"),
        ("free", "MemFree"),
        ("available", "MemAvailable"),
        ("buffers", "Buffers"),
        ("cached", "Cached"),
        ("used", "__used__"), // computed below
    ] {
        let value = if key == "__used__" {
            let total = map.get("MemTotal").copied().unwrap_or(0);
            let free = map.get("MemFree").copied().unwrap_or(0);
            let buffers = map.get("Buffers").copied().unwrap_or(0);
            let cached = map.get("Cached").copied().unwrap_or(0);
            let sreclaimable = map.get("SReclaimable").copied().unwrap_or(0);
            total.saturating_sub(free + buffers + cached + sreclaimable)
        } else {
            map.get(key).copied().unwrap_or(0)
        };
        mem_points.push(DataPoint {
            value: value as f64 * 1024.0, // meminfo reports in kB
            attrs: vec![("state", state.into())],
        });
    }
    batch.add_gauge(
        "system.memory.usage",
        "Memory usage by state",
        "By",
        &mem_points,
    );

    // Memory utilization (fraction)
    let total = map.get("MemTotal").copied().unwrap_or(1);
    let available = map.get("MemAvailable").copied().unwrap_or(0);
    let used = total.saturating_sub(available);
    let utilization = if total > 0 {
        used as f64 / total as f64
    } else {
        0.0
    };
    batch.add_gauge(
        "system.memory.utilization",
        "Memory utilization (fraction 0-1)",
        "1",
        &[DataPoint {
            value: utilization,
            attrs: vec![],
        }],
    );

    // Swap usage
    let swap_total = map.get("SwapTotal").copied().unwrap_or(0);
    let swap_free = map.get("SwapFree").copied().unwrap_or(0);
    let swap_used = swap_total.saturating_sub(swap_free);

    batch.add_gauge(
        "system.memory.swap.usage",
        "Swap usage by state",
        "By",
        &[
            DataPoint {
                value: swap_total as f64 * 1024.0,
                attrs: vec![("state", "total".into())],
            },
            DataPoint {
                value: swap_free as f64 * 1024.0,
                attrs: vec![("state", "free".into())],
            },
            DataPoint {
                value: swap_used as f64 * 1024.0,
                attrs: vec![("state", "used".into())],
            },
        ],
    );
}

/// Parse /proc/meminfo into a key→kB map.
fn parse_meminfo(content: &str) -> HashMap<&str, u64> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() < 2 {
            continue;
        }
        let key = parts[0].trim();
        let value_str = parts[1]
            .trim()
            .split_ascii_whitespace()
            .next()
            .unwrap_or("0");
        if let Ok(val) = value_str.parse::<u64>() {
            map.insert(key, val);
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
