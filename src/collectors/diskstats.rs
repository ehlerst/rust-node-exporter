use crate::metrics::{DataPoint, MetricBatch};

/// Collect disk I/O metrics from /proc/diskstats.
pub fn collect(batch: &mut MetricBatch) {
    let content = super::read_proc("/proc/diskstats");
    collect_from(&content, batch);
}

fn collect_from(content: &str, batch: &mut MetricBatch) {
    let mut io_points: Vec<DataPoint> = Vec::new();
    let mut ops_points: Vec<DataPoint> = Vec::new();
    let mut io_time_points: Vec<DataPoint> = Vec::new();
    let mut pending_points: Vec<DataPoint> = Vec::new();

    for line in content.lines() {
        let fields: Vec<&str> = line.split_ascii_whitespace().collect();
        if fields.len() < 14 {
            continue;
        }

        let device = fields[2].to_string();
        let parse = |i: usize| -> u64 { fields.get(i).and_then(|s| s.parse().ok()).unwrap_or(0) };

        let reads = parse(3);
        let read_sectors = parse(5);
        let writes = parse(7);
        let write_sectors = parse(9);
        let io_ticks = parse(12);
        let io_inflight = parse(11);

        io_points.push(DataPoint {
            value: (read_sectors * 512) as f64, // sectors to bytes
            attrs: vec![("device", device.clone()), ("direction", "read".into())],
        });
        io_points.push(DataPoint {
            value: (write_sectors * 512) as f64,
            attrs: vec![("device", device.clone()), ("direction", "write".into())],
        });

        ops_points.push(DataPoint {
            value: reads as f64,
            attrs: vec![("device", device.clone()), ("direction", "read".into())],
        });
        ops_points.push(DataPoint {
            value: writes as f64,
            attrs: vec![("device", device.clone()), ("direction", "write".into())],
        });

        io_time_points.push(DataPoint {
            value: io_ticks as f64,
            attrs: vec![("device", device.clone())],
        });

        pending_points.push(DataPoint {
            value: io_inflight as f64,
            attrs: vec![("device", device.clone())],
        });
    }

    if !io_points.is_empty() {
        batch.add_counter("system.disk.io", "Disk I/O bytes", "By", &io_points);
    }
    if !ops_points.is_empty() {
        batch.add_counter(
            "system.disk.operations",
            "Disk I/O operations",
            "{ops}",
            &ops_points,
        );
    }
    if !io_time_points.is_empty() {
        batch.add_counter(
            "system.disk.io_time",
            "Time spent on I/O",
            "ms",
            &io_time_points,
        );
    }
    if !pending_points.is_empty() {
        batch.add_gauge(
            "system.disk.pending_operations",
            "In-flight I/O operations",
            "{ops}",
            &pending_points,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    const FIXTURE: &str = "\
   8       0 sda 123456 12345 9876543 1234567 234567 34567 7654321 2345678 0 345678 3456789 0 0 0 0 12345 54321
   8       1 sda1 12345 1234 987654 123456 23456 3456 765432 234567 0 34567 345678 0 0 0 0 1234 5432
 259       0 nvme0n1 987654 98765 76543210 9876543 876543 87654 65432109 8765432 0 987654 9876543 0 0 0 0 98765 87654
";

    #[test]
    fn test_collect_diskstats() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 4); // io, operations, io_time, pending_operations

        let io = metrics
            .iter()
            .find(|m| m.name == "system.disk.io")
            .expect("disk.io");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &io.data
        {
            // 3 disks * 2 directions = 6 data points
            assert_eq!(sum.data_points.len(), 6);
        } else {
            panic!("expected Sum");
        }

        // pending_operations should be Gauge
        let pending = metrics
            .iter()
            .find(|m| m.name == "system.disk.pending_operations")
            .expect("pending_operations");
        assert!(matches!(
            pending.data,
            Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Gauge(_))
        ));
    }

    #[test]
    fn test_diskstats_sector_conversion() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        let io = metrics
            .iter()
            .find(|m| m.name == "system.disk.io")
            .expect("disk.io");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &io.data
        {
            // sda read: sectors=9876543, bytes=9876543*512
            let sda_read = sum
                .data_points
                .iter()
                .find(|dp| {
                    dp.attributes.iter().any(|a| a.key == "device" && a.value.as_ref().is_some_and(|v| matches!(&v.value, Some(crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s)) if s == "sda")))
                        && dp.attributes.iter().any(|a| a.key == "direction" && a.value.as_ref().is_some_and(|v| matches!(&v.value, Some(crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s)) if s == "read")))
                })
                .expect("sda read");
            if let Some(
                crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(
                    v,
                ),
            ) = sda_read.value
            {
                assert_eq!(v as u64, 9876543 * 512);
            } else {
                panic!("expected double");
            }
        } else {
            panic!("expected Sum");
        }
    }
}
