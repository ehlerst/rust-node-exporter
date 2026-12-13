use crate::metrics::{DataPoint, MetricBatch};

/// Collect entropy metrics from /proc/sys/kernel/random/entropy_avail.
pub fn collect(batch: &mut MetricBatch) {
    let content = super::read_proc("/proc/sys/kernel/random/entropy_avail");
    collect_from(&content, batch);
}

/// Parse entropy_avail content (a single integer, bits). Emits
/// `system.entropy.available` (gauge, unit `bit`); emits nothing if no
/// numeric value is present.
fn collect_from(content: &str, batch: &mut MetricBatch) {
    let value = match content
        .split_ascii_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
    {
        Some(v) => v,
        None => return,
    };

    batch.add_gauge(
        "system.entropy.available",
        "Available entropy from the kernel CRNG pool",
        "bit",
        &[DataPoint {
            value,
            attrs: vec![],
        }],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    #[test]
    fn test_parse_entropy_avail() {
        let mut batch = MetricBatch::new("test".into());
        collect_from("248\n", &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 1);

        let m = &metrics[0];
        assert_eq!(m.name, "system.entropy.available");
        assert_eq!(m.unit, "bit");

        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Gauge(g)) =
            &m.data
        {
            assert_eq!(g.data_points.len(), 1);
            let v = match &g.data_points[0].value {
                Some(
                    crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(
                        v,
                    ),
                ) => *v,
                _ => panic!("expected double"),
            };
            assert!((v - 248.0).abs() < 1e-9);
        } else {
            panic!("expected Gauge");
        }
    }

    #[test]
    fn test_parse_entropy_avail_empty() {
        let mut batch = MetricBatch::new("test".into());
        collect_from("", &mut batch);

        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_parse_entropy_avail_garbage() {
        let mut batch = MetricBatch::new("test".into());
        collect_from("not-a-number\n", &mut batch);

        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }
}
