use crate::metrics::{DataPoint, MetricBatch};
use std::collections::HashMap;

/// Collect kernel statistics from /proc/stat.
pub fn collect(batch: &mut MetricBatch) {
    let content = super::read_proc("/proc/stat");
    collect_from(&content, batch);
}

/// Parse /proc/stat lines into a flat key-value map.
///
/// Only lines starting with a known key (ctxt, intr, btime, processes,
/// procs_running, procs_blocked) are kept. For `intr`, the first number
/// after the key is the total interrupt count.
fn parse_kernel_stat(content: &str) -> HashMap<&str, u64> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let mut fields = line.split_ascii_whitespace();
        let key = match fields.next() {
            Some(k) => k,
            None => continue,
        };
        match key {
            "ctxt" | "processes" | "procs_running" | "procs_blocked" => {
                if let Some(val) = fields.next().and_then(|s| s.parse().ok()) {
                    map.insert(key, val);
                }
            }
            "btime" => {
                if let Some(val) = fields.next().and_then(|s| s.parse().ok()) {
                    map.insert(key, val);
                }
            }
            "intr" => {
                // First number after "intr" is the total interrupt count
                if let Some(total) = fields.next().and_then(|s| s.parse().ok()) {
                    map.insert(key, total);
                }
            }
            _ => {}
        }
    }
    map
}

fn collect_from(content: &str, batch: &mut MetricBatch) {
    let map = parse_kernel_stat(content);

    // Context switches (cumulative counter)
    if let Some(ctxt) = map.get("ctxt") {
        batch.add_counter(
            "system.cpu.context_switches",
            "Context switches",
            "{switches}",
            &[DataPoint {
                value: *ctxt as f64,
                attrs: vec![],
            }],
        );
    }

    // Total interrupts (cumulative counter)
    if let Some(intr) = map.get("intr") {
        batch.add_counter(
            "system.cpu.interrupts",
            "Interrupts serviced",
            "{interrupts}",
            &[DataPoint {
                value: *intr as f64,
                attrs: vec![],
            }],
        );
    }

    // Boot time (gauge — seconds since epoch)
    if let Some(btime) = map.get("btime") {
        batch.add_gauge(
            "system.boot_time",
            "System boot time (Unix epoch seconds)",
            "s",
            &[DataPoint {
                value: *btime as f64,
                attrs: vec![],
            }],
        );
    }

    // Processes created (cumulative counter)
    if let Some(processes) = map.get("processes") {
        batch.add_counter(
            "system.processes.created",
            "Processes created since boot",
            "{processes}",
            &[DataPoint {
                value: *processes as f64,
                attrs: vec![],
            }],
        );
    }

    // Runnable processes (gauge)
    if let Some(running) = map.get("procs_running") {
        batch.add_gauge(
            "system.processes.running",
            "Currently runnable processes",
            "{processes}",
            &[DataPoint {
                value: *running as f64,
                attrs: vec![],
            }],
        );
    }

    // Blocked processes (gauge)
    if let Some(blocked) = map.get("procs_blocked") {
        batch.add_gauge(
            "system.processes.blocked",
            "Currently blocked processes",
            "{processes}",
            &[DataPoint {
                value: *blocked as f64,
                attrs: vec![],
            }],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    const FIXTURE: &str = "\
cpu  4705 0 3421 12045678 890 0 234 0 0 0
cpu0 234 0 167 6023456 45 0 12 0 0 0
intr 1234567890 12 34 56
ctxt 2345678901
btime 1700000000
processes 123456
procs_running 2
procs_blocked 0
softirq 987654321 1 2 3
";

    #[test]
    fn test_parse_kernel_stat() {
        let map = parse_kernel_stat(FIXTURE);
        assert_eq!(map.get("ctxt"), Some(&2345678901));
        assert_eq!(map.get("intr"), Some(&1234567890));
        assert_eq!(map.get("btime"), Some(&1700000000));
        assert_eq!(map.get("processes"), Some(&123456));
        assert_eq!(map.get("procs_running"), Some(&2));
        assert_eq!(map.get("procs_blocked"), Some(&0));
        // cpu lines should not appear
        assert!(!map.contains_key("cpu"));
    }

    #[test]
    fn test_collect_kernel_stat() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 6);

        // Check context switches
        let ctxt = metrics
            .iter()
            .find(|m| m.name == "system.cpu.context_switches")
            .expect("context_switches");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &ctxt.data
        {
            assert_eq!(sum.data_points.len(), 1);
            if let Some(
                crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(
                    v,
                ),
            ) = sum.data_points[0].value
            {
                assert_eq!(v as u64, 2345678901);
            }
        } else {
            panic!("expected Sum");
        }

        // Check boot time
        let btime = metrics
            .iter()
            .find(|m| m.name == "system.boot_time")
            .expect("boot_time");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Gauge(gauge)) =
            &btime.data
        {
            assert_eq!(gauge.data_points.len(), 1);
            if let Some(
                crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(
                    v,
                ),
            ) = gauge.data_points[0].value
            {
                assert_eq!(v as u64, 1700000000);
            }
        } else {
            panic!("expected Gauge");
        }
    }

    #[test]
    fn test_collect_kernel_stat_empty() {
        let mut batch = MetricBatch::new("test".into());
        collect_from("", &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert!(metrics.is_empty());
    }
}
