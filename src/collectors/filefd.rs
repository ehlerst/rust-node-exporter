use crate::metrics::{DataPoint, MetricBatch};

/// Collect file-descriptor metrics from /proc/sys/fs/file-nr.
pub fn collect(batch: &mut MetricBatch) {
    let content = super::read_proc("/proc/sys/fs/file-nr");
    collect_from(&content, batch);
}

/// Parse file-nr content: whitespace-separated `allocated unused maximum`.
///
/// Emits `system.file.descriptors` (gauge) with one data point per
/// `state` ∈ {allocated, unused, max}. Missing fields (some kernels expose
/// only two numbers) default to 0; empty content emits nothing.
fn collect_from(content: &str, batch: &mut MetricBatch) {
    let fields: Vec<&str> = content.split_whitespace().collect();
    if fields.is_empty() {
        return;
    }

    let allocated = parse_or_zero(fields[0]);
    let unused = fields.get(1).copied().map(parse_or_zero).unwrap_or(0.0);
    let maximum = fields.get(2).copied().map(parse_or_zero).unwrap_or(0.0);

    batch.add_gauge(
        "system.file.descriptors",
        "File descriptor allocation state",
        "{fds}",
        &[
            DataPoint {
                value: allocated,
                attrs: vec![("state", "allocated".into())],
            },
            DataPoint {
                value: unused,
                attrs: vec![("state", "unused".into())],
            },
            DataPoint {
                value: maximum,
                attrs: vec![("state", "max".into())],
            },
        ],
    );
}

fn parse_or_zero(s: &str) -> f64 {
    s.parse::<f64>().unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    const FIXTURE: &str = "30280\t0           9223372036854775807\n";

    #[test]
    fn test_parse_file_nr() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 1);

        let m = &metrics[0];
        assert_eq!(m.name, "system.file.descriptors");
        assert_eq!(m.unit, "{fds}");

        let points =
            if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Gauge(g)) =
                &m.data
            {
                &g.data_points
            } else {
                panic!("expected Gauge");
            };
        assert_eq!(points.len(), 3);

        let attr = |dp: &crate::proto::opentelemetry::proto::metrics::v1::NumberDataPoint,
                    key: &str| {
            dp.attributes
                .iter()
                .find(|kv| kv.key == key)
                .and_then(|kv| {
                    kv.value
                        .as_ref()
                        .and_then(|v| match &v.value {
                            Some(
                                crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s),
                            ) => Some(s.clone()),
                            _ => None,
                        })
                })
        };

        let value_of = |dp: &crate::proto::opentelemetry::proto::metrics::v1::NumberDataPoint| {
            match &dp.value {
                Some(
                    crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(v),
                ) => *v,
                _ => panic!("expected double"),
            }
        };

        let allocated = points
            .iter()
            .find(|dp| attr(dp, "state").as_deref() == Some("allocated"))
            .expect("allocated point");
        assert!((value_of(allocated) - 30280.0).abs() < 1e-9);

        let unused = points
            .iter()
            .find(|dp| attr(dp, "state").as_deref() == Some("unused"))
            .expect("unused point");
        assert!((value_of(unused) - 0.0).abs() < 1e-9);

        let max = points
            .iter()
            .find(|dp| attr(dp, "state").as_deref() == Some("max"))
            .expect("max point");
        assert!((value_of(max) - 9223372036854775807.0).abs() < 1e3);
    }

    #[test]
    fn test_parse_file_nr_two_fields() {
        let mut batch = MetricBatch::new("test".into());
        collect_from("30280 9223372036854775807\n", &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 1);
        // Third field missing -> max defaults to 0.0
        let m = &metrics[0];
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Gauge(g)) =
            &m.data
        {
            assert_eq!(g.data_points.len(), 3);
        } else {
            panic!("expected Gauge");
        }
    }

    #[test]
    fn test_parse_file_nr_empty() {
        let mut batch = MetricBatch::new("test".into());
        collect_from("", &mut batch);

        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }
}
