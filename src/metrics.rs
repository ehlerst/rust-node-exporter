use crate::proto::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
use crate::proto::opentelemetry::proto::common::v1::any_value;
use crate::proto::opentelemetry::proto::common::v1::{AnyValue, InstrumentationScope, KeyValue};
use crate::proto::opentelemetry::proto::metrics::v1::metric::Data as MetricData;
use crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value as PointValue;
use crate::proto::opentelemetry::proto::metrics::v1::{
    AggregationTemporality, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum,
};
use crate::proto::opentelemetry::proto::resource::v1::Resource;
use std::time::{SystemTime, UNIX_EPOCH};

/// Pre-allocated, reusable metric batch.
///
/// Accumulates gauge and counter metrics during a scrape cycle, then produces
/// an `ExportMetricsServiceRequest`. On `clear()`, internal vectors are emptied
/// without deallocation, preserving capacity for the next scrape.
pub struct MetricBatch {
    resource: Resource,
    scope: InstrumentationScope,
    metrics: Vec<Metric>,
    // Reusable scratch buffers — cleared each build_request, not dropped
    point_buf: Vec<NumberDataPoint>,
    attr_buf: Vec<KeyValue>,
}

/// A single data point to be added to a metric.
pub struct DataPoint {
    /// The numeric value.
    pub value: f64,
    /// Attribute key-value pairs. Keys are `&'static str`; values may be
    /// static strings or owned (for dynamic values like device names).
    pub attrs: Vec<(&'static str, String)>,
}

impl MetricBatch {
    /// Create a new batch with pre-allocated buffers.
    pub fn new(service_name: String) -> Self {
        Self {
            resource: Resource {
                attributes: vec![KeyValue {
                    key: "service.name".into(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue(service_name)),
                    }),
                    key_strindex: 0,
                }],
                dropped_attributes_count: 0,
                entity_refs: vec![],
            },
            scope: InstrumentationScope {
                name: "rust-node-exporter".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                attributes: vec![],
                dropped_attributes_count: 0,
            },
            metrics: Vec::with_capacity(64),
            point_buf: Vec::with_capacity(128),
            attr_buf: Vec::with_capacity(16),
        }
    }

    /// Clear all accumulated metrics. Internal vectors retain capacity.
    pub fn clear(&mut self) {
        self.metrics.clear();
        self.point_buf.clear();
        self.attr_buf.clear();
    }

    /// Add a gauge metric with one or more data points.
    ///
    /// All data points share the same metric name, description, and unit.
    /// Each data point may have different attribute sets (e.g. per-CPU, per-device).
    pub fn add_gauge(
        &mut self,
        name: &'static str,
        description: &'static str,
        unit: &'static str,
        points: &[DataPoint],
    ) {
        let now_ns = system_time_nanos();
        let data_points = self.build_number_data_points(points, now_ns);

        self.metrics.push(Metric {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            metadata: vec![],
            data: Some(MetricData::Gauge(Gauge { data_points })),
        });
    }

    /// Add a cumulative counter (Sum) metric with one or more data points.
    ///
    /// Sums use `AGGREGATION_TEMPORALITY_CUMULATIVE` and `is_monotonic = true`
    /// by default. Suitable for monotonically increasing counters like
    /// CPU time, network bytes, disk I/O.
    pub fn add_counter(
        &mut self,
        name: &'static str,
        description: &'static str,
        unit: &'static str,
        points: &[DataPoint],
    ) {
        let now_ns = system_time_nanos();
        let data_points = self.build_number_data_points(points, now_ns);

        self.metrics.push(Metric {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            metadata: vec![],
            data: Some(MetricData::Sum(Sum {
                data_points,
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                is_monotonic: true,
            })),
        });
    }

    /// Consume accumulated metrics and produce an `ExportMetricsServiceRequest`.
    ///
    /// Internal buffers are replaced with fresh empty ones of the same capacity,
    /// so the batch is ready for the next scrape cycle without a separate `clear()` call.
    pub fn build_request(&mut self) -> ExportMetricsServiceRequest {
        let cap = self.metrics.capacity();
        let metrics = std::mem::replace(&mut self.metrics, Vec::with_capacity(cap));

        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(self.resource.clone()),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(self.scope.clone()),
                    metrics,
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        }
    }

    /// Convert a slice of `DataPoint`s into a `Vec<NumberDataPoint>` using scratch buffers.
    fn build_number_data_points(
        &mut self,
        points: &[DataPoint],
        time_nanos: u64,
    ) -> Vec<NumberDataPoint> {
        let mut out = Vec::with_capacity(points.len());
        for p in points {
            // Build attributes using the scratch buffer
            self.attr_buf.clear();
            for (key, value) in &p.attrs {
                self.attr_buf.push(KeyValue {
                    key: (*key).into(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue(value.clone())),
                    }),
                    key_strindex: 0,
                });
            }
            let cap = self.attr_buf.capacity();
            let attrs = std::mem::replace(&mut self.attr_buf, Vec::with_capacity(cap));

            out.push(NumberDataPoint {
                attributes: attrs,
                start_time_unix_nano: 0,
                time_unix_nano: time_nanos,
                exemplars: vec![],
                flags: 0,
                value: Some(PointValue::AsDouble(p.value)),
            });
        }
        out
    }
}

fn system_time_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_batch() {
        let mut batch = MetricBatch::new("test-service".into());
        let req = batch.build_request();
        let rm = &req.resource_metrics[0];
        assert_eq!(rm.scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_gauge_metric() {
        let mut batch = MetricBatch::new("test-service".into());
        batch.add_gauge(
            "system.cpu.utilization",
            "CPU utilization",
            "1",
            &[
                DataPoint {
                    value: 0.42,
                    attrs: vec![("cpu", "cpu0".into())],
                },
                DataPoint {
                    value: 0.18,
                    attrs: vec![("cpu", "cpu1".into())],
                },
            ],
        );

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].name, "system.cpu.utilization");
        assert_eq!(metrics[0].description, "CPU utilization");
        assert_eq!(metrics[0].unit, "1");

        if let Some(MetricData::Gauge(gauge)) = &metrics[0].data {
            assert_eq!(gauge.data_points.len(), 2);
            assert!(
                matches!(&gauge.data_points[0].value, Some(PointValue::AsDouble(v)) if (*v - 0.42).abs() < f64::EPSILON)
            );
        } else {
            panic!("expected Gauge");
        }
    }

    #[test]
    fn test_counter_metric() {
        let mut batch = MetricBatch::new("test-service".into());
        batch.add_counter(
            "system.network.io",
            "Network I/O bytes",
            "By",
            &[DataPoint {
                value: 1024.0,
                attrs: vec![("device", "eth0".into()), ("direction", "transmit".into())],
            }],
        );

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 1);

        if let Some(MetricData::Sum(sum)) = &metrics[0].data {
            assert_eq!(sum.data_points.len(), 1);
            assert_eq!(
                sum.aggregation_temporality,
                AggregationTemporality::Cumulative as i32
            );
            assert!(sum.is_monotonic);
        } else {
            panic!("expected Sum");
        }
    }

    #[test]
    fn test_batch_reuse() {
        let mut batch = MetricBatch::new("test-service".into());

        // First scrape
        batch.add_gauge(
            "test.metric",
            "",
            "1",
            &[DataPoint {
                value: 1.0,
                attrs: vec![],
            }],
        );
        let req1 = batch.build_request();
        assert_eq!(req1.resource_metrics[0].scope_metrics[0].metrics.len(), 1);

        // Second scrape — batch was cleared by build_request
        batch.add_gauge(
            "test.metric",
            "",
            "1",
            &[
                DataPoint {
                    value: 2.0,
                    attrs: vec![],
                },
                DataPoint {
                    value: 3.0,
                    attrs: vec![],
                },
            ],
        );
        let req2 = batch.build_request();
        assert_eq!(req2.resource_metrics[0].scope_metrics[0].metrics.len(), 1);
        if let Some(MetricData::Gauge(gauge)) =
            &req2.resource_metrics[0].scope_metrics[0].metrics[0].data
        {
            assert_eq!(gauge.data_points.len(), 2);
        } else {
            panic!("expected Gauge");
        }

        // req1 should still have its original data (not affected by clear)
        assert_eq!(req1.resource_metrics[0].scope_metrics[0].metrics.len(), 1);
    }
}
