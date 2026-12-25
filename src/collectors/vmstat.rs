use crate::metrics::MetricBatch;

/// Collect virtual memory statistics from /proc/vmstat.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    super::read_proc_with("/proc/vmstat", |content| collect_from(content, batch));
}

#[optimize(speed)]
fn collect_from(content: &str, batch: &mut MetricBatch) {
    let mut pgin = 0u64;
    let mut pgout = 0u64;
    let mut pgfault = 0u64;
    let mut pgmajfault = 0u64;
    let mut pswpin = 0u64;
    let mut pswpout = 0u64;

    for line in content.lines() {
        let mut parts = line.split_ascii_whitespace();
        let Some(key) = parts.next() else { continue };
        let val = match key {
            "pgpgin" | "pgpgout" | "pgfault" | "pgmajfault" | "pswpin" | "pswpout" => {
                parts.next().and_then(|s| s.parse().ok()).unwrap_or(0)
            }
            _ => continue,
        };
        match key {
            "pgpgin" => pgin = val,
            "pgpgout" => pgout = val,
            "pgfault" => pgfault = val,
            "pgmajfault" => pgmajfault = val,
            "pswpin" => pswpin = val,
            "pswpout" => pswpout = val,
            _ => {}
        }
    }

    let mut ops = batch.start_points(2);
    ops.push(pgin as f64, &[("direction", "in")]);
    ops.push(pgout as f64, &[("direction", "out")]);
    batch.finish_counter(
        "system.paging.operations",
        "Paging operations",
        "{ops}",
        ops,
    );

    let mut faults = batch.start_points(2);
    faults.push(pgfault as f64, &[("type", "minor")]);
    faults.push(pgmajfault as f64, &[("type", "major")]);
    batch.finish_counter("system.paging.faults", "Page faults", "{faults}", faults);

    let mut swap = batch.start_points(2);
    swap.push(pswpin as f64, &[("direction", "in")]);
    swap.push(pswpout as f64, &[("direction", "out")]);
    batch.finish_counter(
        "system.paging.swap_operations",
        "Swap operations",
        "{ops}",
        swap,
    );
}

#[cfg(test)]
fn parse_vmstat(content: &str) -> std::collections::HashMap<&str, u64> {
    let mut map = std::collections::HashMap::new();
    for line in content.lines() {
        let mut parts = line.split_ascii_whitespace();
        let key = parts.next().unwrap_or("");
        let val = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        if !key.is_empty() {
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
nr_free_pages 2048000
nr_zone_inactive_anon 512000
pgpgin 12345
pgpgout 67890
pswpin 100
pswpout 50
pgfault 98765
pgmajfault 234
";

    #[test]
    fn test_parse_vmstat() {
        let map = parse_vmstat(FIXTURE);
        assert_eq!(map.get("pgpgin"), Some(&12345));
        assert_eq!(map.get("pgpgout"), Some(&67890));
        assert_eq!(map.get("pswpin"), Some(&100));
    }

    #[test]
    fn test_collect_vmstat() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 3); // paging.operations, paging.faults, paging.swap_operations

        // Check paging.operations has in/out
        let ops = metrics
            .iter()
            .find(|m| m.name == "system.paging.operations")
            .expect("paging.operations");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &ops.data
        {
            assert_eq!(sum.data_points.len(), 2);
        } else {
            panic!("expected Sum");
        }
    }
}
