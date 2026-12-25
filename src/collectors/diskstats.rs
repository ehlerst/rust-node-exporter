use crate::metrics::MetricBatch;

/// Collect disk I/O metrics from /proc/diskstats.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch, exclude_devices: &str) {
    super::read_proc_with("/proc/diskstats", |content| {
        collect_from(content, exclude_devices, batch)
    });
}

/// Match a device name against exclude patterns.
///
/// Patterns are comma-separated. A trailing `*` means prefix match
/// (e.g. `loop*` matches `loop0`, `loop99`). Otherwise exact match.
/// An empty or all-whitespace string disables filtering.
#[optimize(speed)]
fn device_excluded(device: &str, exclude_patterns: &str) -> bool {
    let trimmed = exclude_patterns.trim();
    if trimmed.is_empty() {
        return false;
    }
    for pat in trimmed.split(',') {
        let pat = pat.trim();
        if pat.is_empty() {
            continue;
        }
        if let Some(prefix) = pat.strip_suffix('*') {
            if device.starts_with(prefix) {
                return true;
            }
        } else if device == pat {
            return true;
        }
    }
    false
}

#[optimize(speed)]
fn collect_from(content: &str, exclude_devices: &str, batch: &mut MetricBatch) {
    let mut io_writer = batch.start_points(16);
    let mut ops_writer = batch.start_points(16);
    let mut io_time_writer = batch.start_points(8);
    let mut pending_writer = batch.start_points(8);

    for line in content.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(_major), Some(_minor), Some(device)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if device_excluded(device, exclude_devices) {
            continue;
        }

        // Remaining fields after index 2:
        // 3: reads, 4: reads_merged, 5: read_sectors, 6: read_ms,
        // 7: writes, 8: writes_merged, 9: write_sectors, 10: write_ms,
        // 11: io_inflight, 12: io_ticks, 13: weighted_io_ticks
        let Some(f3) = fields.next() else { continue };
        let Some(_f4) = fields.next() else { continue };
        let Some(f5) = fields.next() else { continue };
        let Some(_f6) = fields.next() else { continue };
        let Some(f7) = fields.next() else { continue };
        let Some(_f8) = fields.next() else { continue };
        let Some(f9) = fields.next() else { continue };
        let Some(_f10) = fields.next() else { continue };
        let Some(f11) = fields.next() else { continue };
        let Some(f12) = fields.next() else { continue };
        if fields.next().is_none() {
            continue; // require at least 14 fields (index 0..=13)
        }

        let reads = f3.parse::<u64>().unwrap_or(0);
        let read_sectors = f5.parse::<u64>().unwrap_or(0);
        let writes = f7.parse::<u64>().unwrap_or(0);
        let write_sectors = f9.parse::<u64>().unwrap_or(0);
        let io_inflight = f11.parse::<u64>().unwrap_or(0);
        let io_ticks = f12.parse::<u64>().unwrap_or(0);

        io_writer.push(
            (read_sectors * 512) as f64,
            &[("device", device), ("direction", "read")],
        );
        io_writer.push(
            (write_sectors * 512) as f64,
            &[("device", device), ("direction", "write")],
        );

        ops_writer.push(reads as f64, &[("device", device), ("direction", "read")]);
        ops_writer.push(writes as f64, &[("device", device), ("direction", "write")]);

        io_time_writer.push(io_ticks as f64, &[("device", device)]);
        pending_writer.push(io_inflight as f64, &[("device", device)]);
    }

    batch.finish_counter("system.disk.io", "Disk I/O bytes", "By", io_writer);
    batch.finish_counter(
        "system.disk.operations",
        "Disk I/O operations",
        "{ops}",
        ops_writer,
    );
    batch.finish_counter(
        "system.disk.io_time",
        "Time spent on I/O",
        "ms",
        io_time_writer,
    );
    batch.finish_gauge(
        "system.disk.pending_operations",
        "In-flight I/O operations",
        "{ops}",
        pending_writer,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    const FIXTURE: &str = "\
   8       0 sda 123456 12345 9876543 1234567 234567 34567 7654321 2345678 0 345678 3456789 0 0 0 0 12345 54321
   8       1 sda1 12345 1234 987654 123456 23456 3456 765432 234567 0 34567 345678 0 0 0 0 1234 5432
 259       0 nvme0n1 987654 98765 76543210 9876543 876543 87654 65432109 8765432 0 987654 9876543 0 0 0 0 98765 87654
   7       0 loop0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
   7       1 loop1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
 253       0 ram0 100 200 1600 300 400 500 3200 600 0 700 900 0 0 0 0 800 1000
";

    /// Helper: extract device names from a metric's data points.
    fn device_names(
        metric: &crate::proto::opentelemetry::proto::metrics::v1::Metric,
    ) -> Vec<String> {
        let data_points = match &metric.data {
            Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) => {
                &sum.data_points
            }
            Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Gauge(gauge)) => {
                &gauge.data_points
            }
            _ => return vec![],
        };
        let mut names: Vec<String> = data_points
            .iter()
            .filter_map(|dp| {
                dp.attributes.iter().find_map(|a| {
                    if a.key == "device" {
                        a.value.as_ref().and_then(|v| {
                            if let Some(crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s)) = &v.value {
                                Some(s.clone())
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    }
                })
            })
            .collect();
        names.sort();
        names.dedup();
        names
    }

    #[test]
    fn test_collect_diskstats() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, "", &mut batch);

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
            // 6 disks * 2 directions = 12 data points (no filtering)
            assert_eq!(sum.data_points.len(), 12);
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
        collect_from(FIXTURE, "", &mut batch);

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

    #[test]
    fn test_exclude_loop_default() {
        // Default 'loop*' excludes loop0/loop1 but keeps sda/sda1/nvme0n1/ram0.
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, "loop*", &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        let io = metrics
            .iter()
            .find(|m| m.name == "system.disk.io")
            .expect("disk.io");

        let names = device_names(io);
        assert!(
            !names.contains(&"loop0".to_string()),
            "loop0 should be excluded"
        );
        assert!(
            !names.contains(&"loop1".to_string()),
            "loop1 should be excluded"
        );
        assert!(names.contains(&"sda".to_string()), "sda should be present");
        assert!(
            names.contains(&"sda1".to_string()),
            "sda1 should be present"
        );
        assert!(
            names.contains(&"nvme0n1".to_string()),
            "nvme0n1 should be present"
        );

        // 4 remaining disks * 2 directions = 8 data points
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &io.data
        {
            assert_eq!(sum.data_points.len(), 8);
        } else {
            panic!("expected Sum");
        }
    }

    #[test]
    fn test_exclude_empty_includes_loop() {
        // Empty list should include loop devices.
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, "", &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        let io = metrics
            .iter()
            .find(|m| m.name == "system.disk.io")
            .expect("disk.io");

        let names = device_names(io);
        assert!(
            names.contains(&"loop0".to_string()),
            "loop0 should be present"
        );
        assert!(
            names.contains(&"loop1".to_string()),
            "loop1 should be present"
        );
    }

    #[test]
    fn test_exclude_custom_pattern() {
        // Custom pattern 'loop*,ram*' excludes both loop and ram devices.
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, "loop*,ram*", &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        let io = metrics
            .iter()
            .find(|m| m.name == "system.disk.io")
            .expect("disk.io");

        let names = device_names(io);
        assert!(
            !names.contains(&"loop0".to_string()),
            "loop0 should be excluded"
        );
        assert!(
            !names.contains(&"loop1".to_string()),
            "loop1 should be excluded"
        );
        assert!(
            !names.contains(&"ram0".to_string()),
            "ram0 should be excluded"
        );
        assert!(names.contains(&"sda".to_string()), "sda should be present");

        // 3 remaining disks * 2 directions = 6 data points
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &io.data
        {
            assert_eq!(sum.data_points.len(), 6);
        } else {
            panic!("expected Sum");
        }
    }

    #[test]
    fn test_device_excluded_exact_match() {
        assert!(device_excluded("loop0", "loop0"));
        assert!(!device_excluded("loop0", "loop1"));
        assert!(!device_excluded("sda", "loop0"));
    }

    #[test]
    fn test_device_excluded_prefix_match() {
        assert!(device_excluded("loop0", "loop*"));
        assert!(device_excluded("loop99", "loop*"));
        assert!(device_excluded("loop", "loop*"));
        assert!(!device_excluded("sda", "loop*"));
        assert!(!device_excluded("xloop", "loop*"));
    }

    #[test]
    fn test_device_excluded_empty_disabled() {
        assert!(!device_excluded("loop0", ""));
        assert!(!device_excluded("loop0", "  "));
        assert!(!device_excluded("loop0", ","));
    }

    #[test]
    fn test_device_excluded_multi_pattern() {
        assert!(device_excluded("loop0", "loop*,ram*"));
        assert!(device_excluded("ram0", "loop*,ram*"));
        assert!(!device_excluded("sda", "loop*,ram*"));
    }
}
