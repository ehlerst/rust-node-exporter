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
    /// Cached scrape timestamp in Unix nanoseconds, set by `begin_scrape()`
    /// so all metrics emitted during a scrape share one clock read.
    scrape_time_ns: Option<u64>,
}

/// Direct builder for a single metric's `NumberDataPoint`s.
///
/// Writes protobuf `NumberDataPoint` entries directly without allocating
/// intermediate `DataPoint` or `Vec<(&'static str, String)>` wrappers.
pub struct PointWriter {
    points: Vec<NumberDataPoint>,
    time_nanos: u64,
}

impl PointWriter {
    /// Append a data point with key-value string attributes.
    #[optimize(speed)]
    #[inline]
    pub fn push(&mut self, value: f64, attrs: &[(&'static str, &str)]) {
        let attributes = if attrs.is_empty() {
            Vec::new()
        } else {
            Vec::from_fn(attrs.len(), |i| {
                let (key, val) = attrs[i];
                KeyValue {
                    key: key.to_owned(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue(val.to_owned())),
                    }),
                    key_strindex: 0,
                }
            })
        };

        self.points.push(NumberDataPoint {
            attributes,
            start_time_unix_nano: 0,
            time_unix_nano: self.time_nanos,
            exemplars: Vec::new(),
            flags: 0,
            value: Some(PointValue::AsDouble(value)),
        });
    }

    /// Append a data point with no attributes.
    #[optimize(speed)]
    #[inline]
    pub fn push_no_attrs(&mut self, value: f64) {
        self.points.push(NumberDataPoint {
            attributes: Vec::new(),
            start_time_unix_nano: 0,
            time_unix_nano: self.time_nanos,
            exemplars: Vec::new(),
            flags: 0,
            value: Some(PointValue::AsDouble(value)),
        });
    }

    /// True if no data points have been written yet.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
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
    #[optimize(size)]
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
            scrape_time_ns: None,
        }
    }

    /// Snapshot the wall-clock timestamp once for the upcoming scrape cycle.
    #[optimize(speed)]
    #[inline]
    pub fn begin_scrape(&mut self) {
        self.scrape_time_ns = Some(system_time_nanos());
    }

    /// Clear all accumulated metrics. Internal vectors retain capacity.
    #[optimize(speed)]
    pub fn clear(&mut self) {
        self.metrics.clear();
        self.scrape_time_ns = None;
    }

    #[inline]
    fn current_time_nanos(&self) -> u64 {
        self.scrape_time_ns.unwrap_or_else(system_time_nanos)
    }

    /// Start a direct `PointWriter` pre-allocated for `capacity` points.
    #[optimize(speed)]
    #[inline]
    pub fn start_points(&self, capacity: usize) -> PointWriter {
        PointWriter {
            points: Vec::with_capacity(capacity),
            time_nanos: self.current_time_nanos(),
        }
    }

    /// Finish a `PointWriter` as a gauge metric. No-op if the writer is empty.
    #[optimize(speed)]
    pub fn finish_gauge(
        &mut self,
        name: &'static str,
        description: &'static str,
        unit: &'static str,
        writer: PointWriter,
    ) {
        if writer.points.is_empty() {
            return;
        }
        self.metrics.push(Metric {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            metadata: Vec::new(),
            data: Some(MetricData::Gauge(Gauge {
                data_points: writer.points,
            })),
        });
    }

    /// Finish a `PointWriter` as a cumulative monotonic counter (Sum) metric.
    /// No-op if the writer is empty.
    #[optimize(speed)]
    pub fn finish_counter(
        &mut self,
        name: &'static str,
        description: &'static str,
        unit: &'static str,
        writer: PointWriter,
    ) {
        if writer.points.is_empty() {
            return;
        }
        self.metrics.push(Metric {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            metadata: Vec::new(),
            data: Some(MetricData::Sum(Sum {
                data_points: writer.points,
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                is_monotonic: true,
            })),
        });
    }

    /// Add a single attribute-free gauge data point without intermediate allocations.
    #[optimize(speed)]
    pub fn add_gauge_one(
        &mut self,
        name: &'static str,
        description: &'static str,
        unit: &'static str,
        value: f64,
    ) {
        let now_ns = self.current_time_nanos();
        self.metrics.push(Metric {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            metadata: Vec::new(),
            data: Some(MetricData::Gauge(Gauge {
                data_points: vec![NumberDataPoint {
                    attributes: Vec::new(),
                    start_time_unix_nano: 0,
                    time_unix_nano: now_ns,
                    exemplars: Vec::new(),
                    flags: 0,
                    value: Some(PointValue::AsDouble(value)),
                }],
            })),
        });
    }

    /// Add a single attribute-free cumulative counter data point without
    /// intermediate allocations.
    #[optimize(speed)]
    pub fn add_counter_one(
        &mut self,
        name: &'static str,
        description: &'static str,
        unit: &'static str,
        value: f64,
    ) {
        let now_ns = self.current_time_nanos();
        self.metrics.push(Metric {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            metadata: Vec::new(),
            data: Some(MetricData::Sum(Sum {
                data_points: vec![NumberDataPoint {
                    attributes: Vec::new(),
                    start_time_unix_nano: 0,
                    time_unix_nano: now_ns,
                    exemplars: Vec::new(),
                    flags: 0,
                    value: Some(PointValue::AsDouble(value)),
                }],
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                is_monotonic: true,
            })),
        });
    }

    /// Add a gauge metric with one or more data points.
    ///
    /// All data points share the same metric name, description, and unit.
    /// Each data point may have different attribute sets (e.g. per-CPU, per-device).
    #[optimize(speed)]
    pub fn add_gauge(
        &mut self,
        name: &'static str,
        description: &'static str,
        unit: &'static str,
        points: &[DataPoint],
    ) {
        let now_ns = self.current_time_nanos();
        let data_points = build_number_data_points(points, now_ns);

        self.metrics.push(Metric {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            metadata: Vec::new(),
            data: Some(MetricData::Gauge(Gauge { data_points })),
        });
    }

    /// Add a cumulative counter (Sum) metric with one or more data points.
    ///
    /// Sums use `AGGREGATION_TEMPORALITY_CUMULATIVE` and `is_monotonic = true`
    /// by default. Suitable for monotonically increasing counters like
    /// CPU time, network bytes, disk I/O.
    #[optimize(speed)]
    pub fn add_counter(
        &mut self,
        name: &'static str,
        description: &'static str,
        unit: &'static str,
        points: &[DataPoint],
    ) {
        let now_ns = self.current_time_nanos();
        let data_points = build_number_data_points(points, now_ns);

        self.metrics.push(Metric {
            name: name.into(),
            description: description.into(),
            unit: unit.into(),
            metadata: Vec::new(),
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
    #[optimize(speed)]
    pub fn build_request(&mut self) -> ExportMetricsServiceRequest {
        self.scrape_time_ns = None;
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
}

/// Convert a slice of `DataPoint`s into an exact-sized `Vec<NumberDataPoint>`.
#[optimize(speed)]
fn build_number_data_points(points: &[DataPoint], time_nanos: u64) -> Vec<NumberDataPoint> {
    Vec::from_fn(points.len(), |i| {
        let p = &points[i];
        let attributes = if p.attrs.is_empty() {
            Vec::new()
        } else {
            Vec::from_fn(p.attrs.len(), |j| {
                let (key, value) = &p.attrs[j];
                KeyValue {
                    key: (*key).into(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue(value.clone())),
                    }),
                    key_strindex: 0,
                }
            })
        };

        NumberDataPoint {
            attributes,
            start_time_unix_nano: 0,
            time_unix_nano: time_nanos,
            exemplars: Vec::new(),
            flags: 0,
            value: Some(PointValue::AsDouble(p.value)),
        }
    })
}

#[inline]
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
    fn test_point_writer_and_single_helpers() {
        let mut batch = MetricBatch::new("test-service".into());
        batch.begin_scrape();
        batch.add_gauge_one("test.one", "One", "1", 42.0);
        batch.add_counter_one("test.cnt", "Cnt", "{ops}", 7.0);

        let mut w = batch.start_points(2);
        w.push(1.5, &[("k", "v")]);
        w.push_no_attrs(2.5);
        batch.finish_gauge("test.writer", "Writer", "1", w);

        let empty = batch.start_points(0);
        batch.finish_counter("test.skipped", "Skipped", "1", empty);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 3);
        assert_eq!(metrics[0].name, "test.one");
        assert_eq!(metrics[1].name, "test.cnt");
        assert_eq!(metrics[2].name, "test.writer");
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
