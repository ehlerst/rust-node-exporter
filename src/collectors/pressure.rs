use crate::metrics::MetricBatch;
use std::path::Path;

/// Pressure resources exposed under `/proc/pressure`.
const RESOURCES: &[&str] = &["cpu", "memory", "io"];

/// Collect Pressure Stall Information (PSI) metrics from
/// `/proc/pressure/{cpu,memory,io}`.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    collect_from(Path::new("/proc/pressure"), batch);
}

/// Read the `cpu`, `memory`, and `io` files from `root` (normally
/// `/proc/pressure`; unit tests point this at a fixture tree under a
/// temporary directory instead of the live system).
#[optimize(speed)]
pub(crate) fn collect_from(root: &Path, batch: &mut MetricBatch) {
    let mut path = root.to_path_buf();
    for resource in RESOURCES {
        path.push(resource);
        super::read_file_with(&path, |content| {
            if !content.trim().is_empty() {
                parse_pressure(resource, content, batch);
            }
        });
        path.pop();
    }
}

/// Parse one PSI file's content and emit metrics:
///
/// - `system.pressure.avg` (gauge, unit `1`): one data point per
///   `(mode, window)` pair; attributes `resource`, `mode` ∈ {some,full},
///   `window` ∈ {10s,60s,300s}. Values are the kernel's average fraction
///   of time (0–100 scale) that tasks were stalled.
/// - `system.pressure.total` (Sum counter, unit `us`): one data point per
///   `mode`; attributes `resource`, `mode` ∈ {some,full}. Cumulative
///   microseconds tasks were stalled.
///
/// Lines that do not start with `some` or `full` are ignored, as are
/// tokens that are not `key=value` pairs or whose value is not numeric.
#[optimize(speed)]
pub(crate) fn parse_pressure(resource: &str, content: &str, batch: &mut MetricBatch) {
    let mut avg_writer = batch.start_points(6);
    let mut total_writer = batch.start_points(2);

    for line in content.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(mode) = fields.next() else {
            continue;
        };
        if mode != "some" && mode != "full" {
            continue;
        }

        let (mut avg10, mut avg60, mut avg300, mut total) = (0.0_f64, 0.0, 0.0, 0.0);
        for token in fields {
            let Some((key, value)) = token.split_once('=') else {
                continue;
            };
            let Ok(value) = value.parse::<f64>() else {
                continue;
            };
            match key {
                "avg10" => avg10 = value,
                "avg60" => avg60 = value,
                "avg300" => avg300 = value,
                "total" => total = value,
                _ => {}
            }
        }

        avg_writer.push(
            avg10,
            &[("resource", resource), ("mode", mode), ("window", "10s")],
        );
        avg_writer.push(
            avg60,
            &[("resource", resource), ("mode", mode), ("window", "60s")],
        );
        avg_writer.push(
            avg300,
            &[("resource", resource), ("mode", mode), ("window", "300s")],
        );
        total_writer.push(total, &[("resource", resource), ("mode", mode)]);
    }

    batch.finish_gauge(
        "system.pressure.avg",
        "Fraction of time tasks were stalled (PSI)",
        "1",
        avg_writer,
    );
    batch.finish_counter(
        "system.pressure.total",
        "Cumulative time tasks were stalled (PSI)",
        "us",
        total_writer,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::opentelemetry::proto::common::v1::{AnyValue, any_value};
    use crate::proto::opentelemetry::proto::metrics::v1::NumberDataPoint;
    use crate::proto::opentelemetry::proto::metrics::v1::metric::Data as MetricData;
    use crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value as PointValue;
    use std::io::Write;

    const FIXTURE: &str = "some avg10=0.64 avg60=0.02 avg300=0.00 total=2604076\n\
                          full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";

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

    #[test]
    fn test_parse_pressure_fixture() {
        let mut batch = MetricBatch::new("test".into());
        parse_pressure("cpu", FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 2); // gauge + counter

        // Gauge: 6 points = 2 modes x 3 windows
        let gauge = metrics
            .iter()
            .find(|m| m.name == "system.pressure.avg")
            .expect("system.pressure.avg");
        assert_eq!(gauge.unit, "1");
        let points = if let Some(MetricData::Gauge(g)) = &gauge.data {
            &g.data_points
        } else {
            panic!("system.pressure.avg is not a gauge");
        };
        assert_eq!(points.len(), 6);

        let some_10 = points
            .iter()
            .find(|dp| {
                attr_str(dp, "mode").as_deref() == Some("some")
                    && attr_str(dp, "window").as_deref() == Some("10s")
            })
            .expect("some/10s point");
        assert_eq!(attr_str(some_10, "resource").as_deref(), Some("cpu"));
        assert!((point_value(some_10) - 0.64).abs() < 1e-9);

        let some_300 = points
            .iter()
            .find(|dp| {
                attr_str(dp, "mode").as_deref() == Some("some")
                    && attr_str(dp, "window").as_deref() == Some("300s")
            })
            .expect("some/300s point");
        assert!((point_value(some_300) - 0.0).abs() < 1e-9);

        let full_60 = points
            .iter()
            .find(|dp| {
                attr_str(dp, "mode").as_deref() == Some("full")
                    && attr_str(dp, "window").as_deref() == Some("60s")
            })
            .expect("full/60s point");
        assert!((point_value(full_60) - 0.0).abs() < 1e-9);

        // Counter: 2 points (one per mode), cumulative microseconds
        let counter = metrics
            .iter()
            .find(|m| m.name == "system.pressure.total")
            .expect("system.pressure.total");
        assert_eq!(counter.unit, "us");
        let points = if let Some(MetricData::Sum(s)) = &counter.data {
            assert_eq!(
                s.aggregation_temporality,
                crate::proto::opentelemetry::proto::metrics::v1::AggregationTemporality::Cumulative
                    as i32
            );
            assert!(s.is_monotonic);
            &s.data_points
        } else {
            panic!("system.pressure.total is not a Sum");
        };
        assert_eq!(points.len(), 2);

        let some_total = points
            .iter()
            .find(|dp| attr_str(dp, "mode").as_deref() == Some("some"))
            .expect("some total point");
        assert_eq!(attr_str(some_total, "resource").as_deref(), Some("cpu"));
        assert!((point_value(some_total) - 2604076.0).abs() < 1e-9);
    }

    #[test]
    fn test_parse_pressure_garbage() {
        let mut batch = MetricBatch::new("test".into());
        parse_pressure(
            "io",
            "this is not a psi file\navg10=broken total=xx\nsome total=5\n",
            &mut batch,
        );

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        // Only the "some total=5" line is recognized (mode "some"), so a
        // gauge with zeroed avg points plus a counter are emitted.
        assert_eq!(metrics.len(), 2);
        let counter = metrics
            .iter()
            .find(|m| m.name == "system.pressure.total")
            .expect("system.pressure.total");
        if let Some(MetricData::Sum(s)) = &counter.data {
            assert_eq!(s.data_points.len(), 1);
            assert!((point_value(&s.data_points[0]) - 5.0).abs() < 1e-9);
        } else {
            panic!("expected Sum");
        }
    }

    #[test]
    fn test_parse_pressure_empty() {
        let mut batch = MetricBatch::new("test".into());
        parse_pressure("memory", "", &mut batch);

        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_collect_from_fixture_tree() {
        let root = std::env::temp_dir().join(format!("rne-pressure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        fn write(root: &Path, name: &str, content: &str) {
            let mut f = std::fs::File::create(root.join(name)).unwrap();
            f.write_all(content.as_bytes()).unwrap();
        }

        write(
            &root,
            "cpu",
            "some avg10=1.10 avg60=2.20 avg300=3.30 total=100\n\
             full avg10=4.40 avg60=5.50 avg300=6.60 total=200\n",
        );
        write(
            &root,
            "memory",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n\
             full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        // `io` intentionally missing — must be skipped.

        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let req = batch.build_request();
        let _ = std::fs::remove_dir_all(&root);

        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        // cpu: gauge + counter; memory: gauge + counter (zero values still emitted)
        assert_eq!(metrics.len(), 4);

        // Spot-check a cpu gauge point: cpu file had some avg10=1.10,
        // full avg300=6.60.
        let cpu_points = metrics
            .iter()
            .filter(|m| m.name == "system.pressure.avg")
            .filter_map(|m| {
                m.data.as_ref().and_then(|d| {
                    if let MetricData::Gauge(g) = d {
                        Some(g.data_points.clone())
                    } else {
                        None
                    }
                })
            })
            .flatten()
            .filter(|dp| attr_str(dp, "resource").as_deref() == Some("cpu"))
            .collect::<Vec<_>>();
        assert_eq!(cpu_points.len(), 6);

        let full_300 = cpu_points
            .iter()
            .find(|dp| {
                attr_str(dp, "mode").as_deref() == Some("full")
                    && attr_str(dp, "window").as_deref() == Some("300s")
            })
            .expect("cpu full/300s point");
        assert!((point_value(full_300) - 6.6).abs() < 1e-9);
    }

    #[test]
    fn test_collect_from_missing_root() {
        let missing = std::env::temp_dir().join("rne-pressure-does-not-exist-never");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&missing, &mut batch);
        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }
}
