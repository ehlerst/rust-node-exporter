use crate::metrics::MetricBatch;
use std::path::Path;

/// Collect Btrfs filesystem metrics from /sys/fs/btrfs.
///
/// Reads allocation bytes (total/used for data, metadata, system) and
/// per-device error statistics. Gracefully no-ops when the directory
/// is absent (e.g. no btrfs filesystems mounted). Pure `std::fs` — no FFI.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    collect_from(Path::new("/sys/fs/btrfs"), batch);
}

/// Walk a btrfs sysfs root; each subdirectory is a filesystem UUID.
///
/// Exposed as `pub(crate)` so unit tests can point it at a fixture tree
/// under a temporary directory instead of the live system.
#[optimize(speed)]
pub(crate) fn collect_from(root: &Path, batch: &mut MetricBatch) {
    let Ok(uuids) = std::fs::read_dir(root) else {
        return;
    };

    let mut alloc_writer = batch.start_points(12);
    let mut error_writer = batch.start_points(16);
    let mut label_buf = String::with_capacity(32);
    let mut dev_buf = String::with_capacity(32);

    for uuid_entry in uuids.flatten() {
        let mut uuid_dir = uuid_entry.path();
        if !uuid_dir.is_dir() {
            continue;
        }

        let uuid_os = uuid_entry.file_name();
        let uuid_cow = uuid_os.to_string_lossy();
        let uuid = uuid_cow.as_ref();
        if uuid.is_empty() {
            continue;
        }

        label_buf.clear();
        uuid_dir.push("label");
        super::read_file_with(&uuid_dir, |s| label_buf.push_str(s.trim()));
        uuid_dir.pop();

        // ── allocation ──────────────────────────────────────────────
        uuid_dir.push("allocation");
        for alloc_type in ["data", "metadata", "system"] {
            uuid_dir.push(alloc_type);
            uuid_dir.push("total_bytes");
            let total = super::read_file_with(&uuid_dir, |s| s.trim().parse::<u64>().ok());
            uuid_dir.pop();
            uuid_dir.push("bytes_used");
            let used = super::read_file_with(&uuid_dir, |s| s.trim().parse::<u64>().ok());
            uuid_dir.pop();
            uuid_dir.pop();

            if let (Some(t), Some(u)) = (total, used) {
                alloc_writer.push(
                    t as f64,
                    &[
                        ("uuid", uuid),
                        ("label", label_buf.as_str()),
                        ("type", alloc_type),
                        ("state", "total"),
                    ],
                );
                alloc_writer.push(
                    u as f64,
                    &[
                        ("uuid", uuid),
                        ("label", label_buf.as_str()),
                        ("type", alloc_type),
                        ("state", "used"),
                    ],
                );
            }
        }
        uuid_dir.pop();

        // ── devinfo / error_stats ───────────────────────────────────
        uuid_dir.push("devinfo");
        let Ok(dev_dirs) = std::fs::read_dir(&uuid_dir) else {
            uuid_dir.pop();
            continue;
        };

        for dev_entry in dev_dirs.flatten() {
            let mut dev_dir = dev_entry.path();
            if !dev_dir.is_dir() {
                continue;
            }

            // Prefer the `path` file (e.g. "/dev/sda1"); fall back to
            // the directory name (numeric devid).
            dev_buf.clear();
            dev_dir.push("path");
            super::read_file_with(&dev_dir, |s| dev_buf.push_str(s.trim()));
            dev_dir.pop();
            if dev_buf.is_empty() {
                dev_buf.push_str(&dev_entry.file_name().to_string_lossy());
            }
            if dev_buf.is_empty() {
                continue;
            }

            dev_dir.push("error_stats");
            super::read_file_with(&dev_dir, |error_stats| {
                for line in error_stats.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let mut parts = line.split_ascii_whitespace();
                    let Some(err_type) = parts.next() else {
                        continue;
                    };
                    if let Some(count) = parts.next().and_then(|s| s.parse::<u64>().ok()) {
                        error_writer.push(
                            count as f64,
                            &[
                                ("uuid", uuid),
                                ("label", label_buf.as_str()),
                                ("device", dev_buf.as_str()),
                                ("type", err_type),
                            ],
                        );
                    }
                }
            });
        }
    }

    batch.finish_gauge(
        "system.btrfs.allocation.bytes",
        "Btrfs allocation bytes by type and state",
        "By",
        alloc_writer,
    );
    batch.finish_counter(
        "system.btrfs.device.errors",
        "Btrfs per-device error counters",
        "{errors}",
        error_writer,
    );
}

// ── tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
    use crate::proto::opentelemetry::proto::common::v1::{AnyValue, any_value};
    use crate::proto::opentelemetry::proto::metrics::v1::NumberDataPoint;
    use crate::proto::opentelemetry::proto::metrics::v1::metric::Data as MetricData;
    use crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value as PointValue;
    use std::io::Write;
    use std::path::PathBuf;

    /// Build a fixture btrfs sysfs tree under the system temp dir:
    ///
    /// ```text
    /// abc-def-uuid/
    ///   label="myfs"
    ///   allocation/
    ///     data/total_bytes="107374182400"
    ///     data/bytes_used="53687091200"
    ///     metadata/total_bytes="8589934592"
    ///     metadata/bytes_used="4294967296"
    ///     system/total_bytes="33554432"
    ///     system/bytes_used="16777216"
    ///   devinfo/
    ///     1/path="/dev/sda1"
    ///     1/error_stats="write_errs 0\nread_errs 0\nflush_errs 0\ncorruption_errs 0\ngeneration_errs 0\n"
    ///     2/path="/dev/sdb1"
    ///     2/error_stats="write_errs 3\nread_errs 0\nflush_errs 1\ncorruption_errs 0\ngeneration_errs 0\n"
    ///     3/  (no path file — falls back to dir name "3")
    ///     3/error_stats="write_errs 0\nread_errs 0\n"
    /// empty-uuid/
    ///   allocation/
    ///     data/total_bytes="5000000000"
    ///     data/bytes_used="2000000000"
    ///   (no devinfo)
    /// ghost-uuid/
    ///   (no files at all)
    /// notadir (plain file — skipped)
    /// ```
    fn fixture_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rne-btrfs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        fn write(root: &Path, rel: &str, content: &str) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(content.as_bytes()).unwrap();
        }

        write(&root, "abc-def-uuid/label", "myfs\n");
        write(
            &root,
            "abc-def-uuid/allocation/data/total_bytes",
            "107374182400\n",
        );
        write(
            &root,
            "abc-def-uuid/allocation/data/bytes_used",
            "53687091200\n",
        );
        write(
            &root,
            "abc-def-uuid/allocation/metadata/total_bytes",
            "8589934592\n",
        );
        write(
            &root,
            "abc-def-uuid/allocation/metadata/bytes_used",
            "4294967296\n",
        );
        write(
            &root,
            "abc-def-uuid/allocation/system/total_bytes",
            "33554432\n",
        );
        write(
            &root,
            "abc-def-uuid/allocation/system/bytes_used",
            "16777216\n",
        );
        write(&root, "abc-def-uuid/devinfo/1/path", "/dev/sda1\n");
        write(
            &root,
            "abc-def-uuid/devinfo/1/error_stats",
            "write_errs 0\nread_errs 0\nflush_errs 0\ncorruption_errs 0\ngeneration_errs 0\n",
        );
        write(&root, "abc-def-uuid/devinfo/2/path", "/dev/sdb1\n");
        write(
            &root,
            "abc-def-uuid/devinfo/2/error_stats",
            "write_errs 3\nread_errs 0\nflush_errs 1\ncorruption_errs 0\ngeneration_errs 0\n",
        );
        // device 3: no path file → falls back to dir name "3"
        write(
            &root,
            "abc-def-uuid/devinfo/3/error_stats",
            "write_errs 0\nread_errs 0\n",
        );

        write(
            &root,
            "empty-uuid/allocation/data/total_bytes",
            "5000000000\n",
        );
        write(
            &root,
            "empty-uuid/allocation/data/bytes_used",
            "2000000000\n",
        );
        // empty-uuid has no label file, no metadata/system, no devinfo

        // ghost-uuid: just a directory, no files — produces no metrics
        std::fs::create_dir_all(root.join("ghost-uuid")).unwrap();

        // Plain file at root — must be skipped
        write(&root, "notadir", "junk\n");

        root
    }

    fn drop_tree(root: &Path) {
        let _ = std::fs::remove_dir_all(root);
    }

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

    /// Find a metric by name in the request.
    fn find_metric<'a>(
        req: &'a ExportMetricsServiceRequest,
        name: &str,
    ) -> &'a crate::proto::opentelemetry::proto::metrics::v1::Metric {
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        metrics
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("metric {name} not found"))
    }

    #[test]
    fn test_collect_from_fixture_tree() {
        let root = fixture_tree("collect");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        // allocation gauge + device errors counter
        assert_eq!(metrics.len(), 2);

        // ── allocation gauge ────────────────────────────────────
        let alloc_m = find_metric(&req, "system.btrfs.allocation.bytes");
        let alloc_points = if let Some(MetricData::Gauge(g)) = &alloc_m.data {
            &g.data_points
        } else {
            panic!("expected Gauge for allocation metric");
        };

        // 3 types × 2 states × 1 UUID with all types + 1 type × 2 states × 1 UUID (empty-uuid: data only)
        // abc-def-uuid: data(total+used), metadata(total+used), system(total+used) = 6
        // empty-uuid: data(total+used) = 2
        // Total: 8
        assert_eq!(alloc_points.len(), 8);

        // abc-def-uuid data total
        let dt = alloc_points
            .iter()
            .find(|dp| {
                attr_str(dp, "uuid").as_deref() == Some("abc-def-uuid")
                    && attr_str(dp, "type").as_deref() == Some("data")
                    && attr_str(dp, "state").as_deref() == Some("total")
            })
            .expect("abc-def-uuid data total");
        assert!((point_value(dt) - 107_374_182_400.0).abs() < 1.0);
        assert_eq!(attr_str(dt, "label").as_deref(), Some("myfs"));

        // abc-def-uuid data used
        let du = alloc_points
            .iter()
            .find(|dp| {
                attr_str(dp, "uuid").as_deref() == Some("abc-def-uuid")
                    && attr_str(dp, "type").as_deref() == Some("data")
                    && attr_str(dp, "state").as_deref() == Some("used")
            })
            .expect("abc-def-uuid data used");
        assert!((point_value(du) - 53_687_091_200.0).abs() < 1.0);

        // abc-def-uuid metadata total
        let mt = alloc_points
            .iter()
            .find(|dp| {
                attr_str(dp, "uuid").as_deref() == Some("abc-def-uuid")
                    && attr_str(dp, "type").as_deref() == Some("metadata")
                    && attr_str(dp, "state").as_deref() == Some("total")
            })
            .expect("abc-def-uuid metadata total");
        assert!((point_value(mt) - 8_589_934_592.0).abs() < 1.0);

        // abc-def-uuid system used
        let su = alloc_points
            .iter()
            .find(|dp| {
                attr_str(dp, "uuid").as_deref() == Some("abc-def-uuid")
                    && attr_str(dp, "type").as_deref() == Some("system")
                    && attr_str(dp, "state").as_deref() == Some("used")
            })
            .expect("abc-def-uuid system used");
        assert!((point_value(su) - 16_777_216.0).abs() < 1.0);

        // empty-uuid data total (label should be empty string)
        let et = alloc_points
            .iter()
            .find(|dp| {
                attr_str(dp, "uuid").as_deref() == Some("empty-uuid")
                    && attr_str(dp, "type").as_deref() == Some("data")
                    && attr_str(dp, "state").as_deref() == Some("total")
            })
            .expect("empty-uuid data total");
        assert!((point_value(et) - 5_000_000_000.0).abs() < 1.0);
        // empty-uuid has no label file
        assert_eq!(attr_str(et, "label").as_deref(), Some(""));

        // ── device errors counter ────────────────────────────────
        let err_m = find_metric(&req, "system.btrfs.device.errors");
        let err_points = if let Some(MetricData::Sum(s)) = &err_m.data {
            assert!(s.is_monotonic);
            &s.data_points
        } else {
            panic!("expected Sum for device errors metric");
        };

        // dev 1: 5 errors (all zero), dev 2: 5 errors, dev 3: 2 errors = 12
        assert_eq!(err_points.len(), 12);

        // dev 2 flush_errs = 1
        let flush = err_points
            .iter()
            .find(|dp| {
                attr_str(dp, "device").as_deref() == Some("/dev/sdb1")
                    && attr_str(dp, "type").as_deref() == Some("flush_errs")
            })
            .expect("dev 2 flush_errs");
        assert!((point_value(flush) - 1.0).abs() < f64::EPSILON);

        // dev 2 write_errs = 3
        let write_err = err_points
            .iter()
            .find(|dp| {
                attr_str(dp, "device").as_deref() == Some("/dev/sdb1")
                    && attr_str(dp, "type").as_deref() == Some("write_errs")
            })
            .expect("dev 2 write_errs");
        assert!((point_value(write_err) - 3.0).abs() < f64::EPSILON);

        // dev 3 falls back to dir name (no path file)
        let dev3 = err_points
            .iter()
            .find(|dp| {
                attr_str(dp, "device").as_deref() == Some("3")
                    && attr_str(dp, "type").as_deref() == Some("read_errs")
            })
            .expect("dev 3 read_errs");
        assert_eq!(attr_str(dev3, "uuid").as_deref(), Some("abc-def-uuid"));
        assert_eq!(attr_str(dev3, "label").as_deref(), Some("myfs"));
    }

    #[test]
    fn test_collect_from_missing_root() {
        let missing = std::env::temp_dir().join("rne-btrfs-does-not-exist-never");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&missing, &mut batch);
        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_collect_from_empty_dir() {
        let root = std::env::temp_dir().join(format!("rne-btrfs-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_ghost_uuid_produces_no_metrics() {
        // ghost-uuid has no allocation files and no devinfo — nothing emitted
        let root = fixture_tree("ghost");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        // Only abc-def-uuid and empty-uuid produce metrics; ghost-uuid is silent
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 2);

        // Verify no points reference ghost-uuid
        let alloc_m = find_metric(&req, "system.btrfs.allocation.bytes");
        let alloc_points = if let Some(MetricData::Gauge(g)) = &alloc_m.data {
            &g.data_points
        } else {
            panic!("expected Gauge");
        };
        for dp in alloc_points {
            assert_ne!(attr_str(dp, "uuid").as_deref(), Some("ghost-uuid"));
        }

        let err_m = find_metric(&req, "system.btrfs.device.errors");
        let err_points = if let Some(MetricData::Sum(s)) = &err_m.data {
            &s.data_points
        } else {
            panic!("expected Sum");
        };
        for dp in err_points {
            assert_ne!(attr_str(dp, "uuid").as_deref(), Some("ghost-uuid"));
        }
    }

    #[test]
    fn test_dev_without_error_stats_is_skipped() {
        // A device dir with a path file but no error_stats file
        let root = std::env::temp_dir().join(format!("rne-btrfs-noerr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("some-uuid/devinfo/1")).unwrap();
        let mut f = std::fs::File::create(root.join("some-uuid/devinfo/1/path")).unwrap();
        f.write_all(b"/dev/sdc1\n").unwrap();
        // no error_stats file

        // Also add allocation so the uuid isn't skipped entirely
        std::fs::create_dir_all(root.join("some-uuid/allocation/data")).unwrap();
        let mut f =
            std::fs::File::create(root.join("some-uuid/allocation/data/total_bytes")).unwrap();
        f.write_all(b"1000\n").unwrap();
        let mut f =
            std::fs::File::create(root.join("some-uuid/allocation/data/bytes_used")).unwrap();
        f.write_all(b"500\n").unwrap();

        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        // Only allocation metric, no error metric
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].name, "system.btrfs.allocation.bytes");
    }
}
