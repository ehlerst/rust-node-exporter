use crate::metrics::{DataPoint, MetricBatch};
use std::collections::HashMap;

/// Collect virtual memory statistics from /proc/vmstat.
pub fn collect(batch: &mut MetricBatch) {
    let content = super::read_proc("/proc/vmstat");
    collect_from(&content, batch);
}

fn collect_from(content: &str, batch: &mut MetricBatch) {
    let map = parse_vmstat(content);

    // Paging operations (pgpgin, pgpgout)
    let pgin = map.get("pgpgin").copied().unwrap_or(0);
    let pgout = map.get("pgpgout").copied().unwrap_or(0);

    batch.add_counter(
        "system.paging.operations",
        "Paging operations",
        "{ops}",
        &[
            DataPoint {
                value: pgin as f64,
                attrs: vec![("direction", "in".into())],
            },
            DataPoint {
                value: pgout as f64,
                attrs: vec![("direction", "out".into())],
            },
        ],
    );

    // Page faults
    let pgfault = map.get("pgfault").copied().unwrap_or(0);
    let pgmajfault = map.get("pgmajfault").copied().unwrap_or(0);

    batch.add_counter(
        "system.paging.faults",
        "Page faults",
        "{faults}",
        &[
            DataPoint {
                value: pgfault as f64,
                attrs: vec![("type", "minor".into())],
            },
            DataPoint {
                value: pgmajfault as f64,
                attrs: vec![("type", "major".into())],
            },
        ],
    );

    // Swap in/out
    let pswpin = map.get("pswpin").copied().unwrap_or(0);
    let pswpout = map.get("pswpout").copied().unwrap_or(0);

    batch.add_counter(
        "system.paging.swap_operations",
        "Swap operations",
        "{ops}",
        &[
            DataPoint {
                value: pswpin as f64,
                attrs: vec![("direction", "in".into())],
            },
            DataPoint {
                value: pswpout as f64,
                attrs: vec![("direction", "out".into())],
            },
        ],
    );
}

fn parse_vmstat(content: &str) -> HashMap<&str, u64> {
    let mut map = HashMap::new();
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
