use crate::metrics::MetricBatch;

/// Collect kernel statistics from /proc/stat.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    super::read_proc_with("/proc/stat", |content| collect_from(content, batch));
}

#[cfg(test)]
fn parse_kernel_stat(content: &str) -> std::collections::HashMap<&str, u64> {
    let mut map = std::collections::HashMap::new();
    for line in content.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(key) = fields.next() else { continue };
        match key {
            "ctxt" | "processes" | "procs_running" | "procs_blocked" | "btime" | "intr" => {
                if let Some(val) = fields.next().and_then(|s| s.parse().ok()) {
                    map.insert(key, val);
                }
            }
            _ => {}
        }
    }
    map
}

#[optimize(speed)]
fn collect_from(content: &str, batch: &mut MetricBatch) {
    let mut ctxt = None;
    let mut intr = None;
    let mut btime = None;
    let mut processes = None;
    let mut running = None;
    let mut blocked = None;

    for line in content.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(key) = fields.next() else { continue };
        match key {
            "ctxt" => ctxt = fields.next().and_then(|s| s.parse::<u64>().ok()),
            "intr" => intr = fields.next().and_then(|s| s.parse::<u64>().ok()),
            "btime" => btime = fields.next().and_then(|s| s.parse::<u64>().ok()),
            "processes" => processes = fields.next().and_then(|s| s.parse::<u64>().ok()),
            "procs_running" => running = fields.next().and_then(|s| s.parse::<u64>().ok()),
            "procs_blocked" => blocked = fields.next().and_then(|s| s.parse::<u64>().ok()),
            _ => {}
        }
    }

    if let Some(v) = ctxt {
        batch.add_counter_one(
            "system.cpu.context_switches",
            "Context switches",
            "{switches}",
            v as f64,
        );
    }
    if let Some(v) = intr {
        batch.add_counter_one(
            "system.cpu.interrupts",
            "Interrupts serviced",
            "{interrupts}",
            v as f64,
        );
    }
    if let Some(v) = btime {
        batch.add_gauge_one(
            "system.boot_time",
            "System boot time (Unix epoch seconds)",
            "s",
            v as f64,
        );
    }
    if let Some(v) = processes {
        batch.add_counter_one(
            "system.processes.created",
            "Processes created since boot",
            "{processes}",
            v as f64,
        );
    }
    if let Some(v) = running {
        batch.add_gauge_one(
            "system.processes.running",
            "Currently runnable processes",
            "{processes}",
            v as f64,
        );
    }
    if let Some(v) = blocked {
        batch.add_gauge_one(
            "system.processes.blocked",
            "Currently blocked processes",
            "{processes}",
            v as f64,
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
