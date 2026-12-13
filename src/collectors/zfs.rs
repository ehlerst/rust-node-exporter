use crate::metrics::{DataPoint, MetricBatch};
use std::path::Path;

/// Collect ZFS metrics from /proc/spl/kstat/zfs.
///
/// Gracefully no-ops when the directory is absent (ZFS not loaded).
/// Pure `std::fs` — no FFI, no shelling out.
pub fn collect(batch: &mut MetricBatch) {
    let root = Path::new("/proc/spl/kstat/zfs");
    if !root.is_dir() {
        return;
    }
    collect_from(root, batch);
}

/// Walk a kstat-zfs root directory. `root` is expected to contain a
/// top-level `arcstats` file plus one subdirectory per pool, each with
/// optional `io` and `state` files.
///
/// Exposed as `pub(crate)` so unit tests can point it at a fixture tree
/// under a temporary directory instead of the live system.
pub(crate) fn collect_from(root: &Path, batch: &mut MetricBatch) {
    // ARC statistics
    let arcstats = read_file(&root.join("arcstats"));
    if !arcstats.is_empty() {
        parse_arcstats(&arcstats, batch);
    }

    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect::<Vec<_>>(),
        Err(_) => return,
    };

    let mut io_points: Vec<DataPoint> = Vec::new();
    let mut op_points: Vec<DataPoint> = Vec::new();
    let mut state_points: Vec<DataPoint> = Vec::new();

    for dir in &entries {
        if !dir.is_dir() {
            continue;
        }
        let pool = match dir.file_name().and_then(|n| n.to_str()) {
            Some(name) => name.to_owned(),
            None => continue,
        };

        let io_file = dir.join("io");
        if io_file.is_file() {
            parse_pool_io(&read_file(&io_file), &pool, &mut io_points, &mut op_points);
        }

        let state_file = dir.join("state");
        if state_file.is_file() {
            let state = read_file(&state_file);
            if !state.is_empty() {
                state_points.push(DataPoint {
                    value: 1.0,
                    attrs: vec![("pool", pool.clone()), ("state", state)],
                });
            }
        }
    }

    if !io_points.is_empty() {
        batch.add_counter("system.zfs.pool.io", "ZFS pool I/O bytes", "By", &io_points);
    }
    if !op_points.is_empty() {
        batch.add_counter(
            "system.zfs.pool.operations",
            "ZFS pool I/O operations",
            "{operations}",
            &op_points,
        );
    }
    if !state_points.is_empty() {
        batch.add_gauge(
            "system.zfs.pool.state",
            "ZFS pool state",
            "1",
            &state_points,
        );
    }
}

/// Parse the content of /proc/spl/kstat/zfs/arcstats and record ARC
/// metrics into `batch`.
///
/// SPL kstat proc files put the value first: four-column lines
/// `value name type mtime` (the value is right-justified before the
/// name). We track `size` and `c_max` (gauge `system.zfs.arc.size` with
/// attribute `state` ∈ {size,c_max}) and `hits`/`miss` (cumulative
/// counters `system.zfs.arc.hits` / `system.zfs.arc.misses`; the
/// on-disk field is spelled `miss`).
pub(crate) fn parse_arcstats(content: &str, batch: &mut MetricBatch) {
    let mut size: Option<i64> = None;
    let mut c_max: Option<i64> = None;
    let mut hits: Option<i64> = None;
    let mut miss: Option<i64> = None;

    for line in content.lines() {
        let fields: Vec<&str> = line.split_ascii_whitespace().collect();
        if fields.len() < 2 {
            continue;
        }
        let value = match fields[0].parse::<i64>() {
            Ok(v) => v,
            Err(_) => continue,
        };
        match fields[1] {
            "size" => size = Some(value),
            "c_max" => c_max = Some(value),
            "hits" => hits = Some(value),
            "miss" => miss = Some(value),
            _ => {}
        }
    }

    let mut size_points: Vec<DataPoint> = Vec::new();
    if let Some(v) = size {
        size_points.push(DataPoint {
            value: v as f64,
            attrs: vec![("state", "size".into())],
        });
    }
    if let Some(v) = c_max {
        size_points.push(DataPoint {
            value: v as f64,
            attrs: vec![("state", "c_max".into())],
        });
    }
    if !size_points.is_empty() {
        batch.add_gauge("system.zfs.arc.size", "ZFS ARC size", "By", &size_points);
    }
    if let Some(v) = hits {
        batch.add_counter(
            "system.zfs.arc.hits",
            "ZFS ARC hits",
            "{hits}",
            &[DataPoint {
                value: v as f64,
                attrs: vec![],
            }],
        );
    }
    if let Some(v) = miss {
        batch.add_counter(
            "system.zfs.arc.misses",
            "ZFS ARC misses",
            "{misses}",
            &[DataPoint {
                value: v as f64,
                attrs: vec![],
            }],
        );
    }
}

/// Parse the content of /proc/spl/kstat/zfs/<pool>/io and append per-pool
/// I/O byte and operation points. SPL kstat proc lines are
/// `value name type mtime` (value first); we track `reads`, `writes`,
/// `nread`, and `nwritten`.
pub(crate) fn parse_pool_io(
    content: &str,
    pool: &str,
    io_points: &mut Vec<DataPoint>,
    op_points: &mut Vec<DataPoint>,
) {
    let mut reads: Option<i64> = None;
    let mut writes: Option<i64> = None;
    let mut nread: Option<i64> = None;
    let mut nwritten: Option<i64> = None;

    for line in content.lines() {
        let fields: Vec<&str> = line.split_ascii_whitespace().collect();
        if fields.len() < 2 {
            continue;
        }
        let value = match fields[0].parse::<i64>() {
            Ok(v) => v,
            Err(_) => continue,
        };
        match fields[1] {
            "reads" => reads = Some(value),
            "writes" => writes = Some(value),
            "nread" => nread = Some(value),
            "nwritten" => nwritten = Some(value),
            _ => {}
        }
    }

    if let Some(v) = nread {
        io_points.push(DataPoint {
            value: v as f64,
            attrs: vec![("pool", pool.into()), ("direction", "read".into())],
        });
    }
    if let Some(v) = nwritten {
        io_points.push(DataPoint {
            value: v as f64,
            attrs: vec![("pool", pool.into()), ("direction", "write".into())],
        });
    }
    if let Some(v) = reads {
        op_points.push(DataPoint {
            value: v as f64,
            attrs: vec![("pool", pool.into()), ("direction", "read".into())],
        });
    }
    if let Some(v) = writes {
        op_points.push(DataPoint {
            value: v as f64,
            attrs: vec![("pool", pool.into()), ("direction", "write".into())],
        });
    }
}

/// Read a kstat tree file, trimmed; empty string on any error.
fn read_file(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::opentelemetry::proto::common::v1::any_value;
    use crate::proto::opentelemetry::proto::metrics::v1::metric::Data as MetricData;
    use crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value as PointValue;
    use crate::proto::opentelemetry::proto::metrics::v1::{Gauge, Metric, NumberDataPoint, Sum};
    use std::io::Write;
    use std::path::PathBuf;

    const ARCSTATS_FIXTURE: &str = "\
            5668  anonymous     4 1700000000000000000
        15289344      other       4 1700000000000000001
         4915200   hdr_size       4 1700000000000000002
        4177920      muted       4 1700000000000000003
       28704256   unexpected      4 1700000000000000004
      56978944      mutex       4 1700000000000000005
     104857600       size       4 1700000000000000006
      14809088        mfu       4 1700000000000000007
       5452544        mru       4 1700000000000000008
      56978944       hits       4 1700000000000000009
        12345       miss       4 1700000000000000010
       32768      c_min       4 1700000000000000011
     209715200      c_max       4 1700000000000000012
     58213489   hit_rate       4 1700000000000000013
";

    const POOL_IO_FIXTURE: &str = "\
       123456      reads      4 1700000000000000000
        98765     writes      4 1700000000000000001
   1073741824      nread      4 1700000000000000002
   2147483648   nwritten      4 1700000000000000003
        4567    read_ms      4 1700000000000000004
        8901   write_ms      4 1700000000000000005
";

    /// Build the request and return its metric list.
    fn metrics_of(batch: &mut MetricBatch) -> Vec<Metric> {
        batch.build_request().resource_metrics[0].scope_metrics[0]
            .metrics
            .clone()
    }

    /// Value of the first data point carrying attribute `key=val`.
    fn point_value(points: &[NumberDataPoint], key: &str, val: &str) -> Option<f64> {
        points
            .iter()
            .find(|p| {
                p.attributes.iter().any(|a| {
                    a.key == key
                        && a
                            .value
                            .as_ref()
                            .is_some_and(|v| {
                                matches!(&v.value, Some(any_value::Value::StringValue(s)) if s == val)
                            })
                })
            })
            .and_then(|p| {
                p.value.as_ref().and_then(|v| match v {
                    PointValue::AsDouble(d) => Some(*d),
                    _ => None,
                })
            })
    }

    /// Build a fixture kstat-zfs tree under the system temp dir:
    ///
    /// ```text
    /// arcstats            (top-level ARC stats file)
    /// notapool            (plain file at the root — must be skipped)
    /// zfs/                (ZFS global directory — no io/state, skipped)
    /// rpool/io rpool/state="ONLINE"
    /// tank/io  tank/state="DEGRADED"
    /// ```
    fn fixture_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rne-zfs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        fn write(root: &Path, rel: &str, content: &str) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(content.as_bytes()).unwrap();
        }

        write(&root, "arcstats", ARCSTATS_FIXTURE);
        write(&root, "notapool", "just a file\n");
        std::fs::create_dir_all(root.join("zfs")).unwrap();
        write(&root, "rpool/io", POOL_IO_FIXTURE);
        write(&root, "rpool/state", "ONLINE\n");
        write(&root, "tank/io", POOL_IO_FIXTURE);
        write(&root, "tank/state", "DEGRADED\n");
        root
    }

    #[test]
    fn test_parse_arcstats() {
        let mut batch = MetricBatch::new("test".into());
        parse_arcstats(ARCSTATS_FIXTURE, &mut batch);

        let metrics = metrics_of(&mut batch);
        assert_eq!(metrics.len(), 3); // arc.size gauge, hits, misses

        let size = metrics
            .iter()
            .find(|m| m.name == "system.zfs.arc.size")
            .unwrap();
        if let Some(MetricData::Gauge(Gauge { data_points })) = &size.data {
            assert_eq!(data_points.len(), 2);
            assert_eq!(point_value(data_points, "state", "size"), Some(104857600.0));
            assert_eq!(
                point_value(data_points, "state", "c_max"),
                Some(209715200.0)
            );
        } else {
            panic!("expected Gauge");
        }

        let hits = metrics
            .iter()
            .find(|m| m.name == "system.zfs.arc.hits")
            .unwrap();
        if let Some(MetricData::Sum(Sum { data_points, .. })) = &hits.data {
            assert_eq!(data_points.len(), 1);
            assert!(matches!(
                data_points[0].value.as_ref(),
                Some(PointValue::AsDouble(56978944.0))
            ));
        } else {
            panic!("expected Sum");
        }

        let misses = metrics
            .iter()
            .find(|m| m.name == "system.zfs.arc.misses")
            .unwrap();
        if let Some(MetricData::Sum(Sum { data_points, .. })) = &misses.data {
            assert_eq!(data_points.len(), 1);
            assert!(matches!(
                data_points[0].value.as_ref(),
                Some(PointValue::AsDouble(12345.0))
            ));
        } else {
            panic!("expected Sum");
        }
    }

    #[test]
    fn test_parse_arcstats_missing_fields() {
        // A minimal file without c_max/hits/miss still yields the size point.
        let mut batch = MetricBatch::new("test".into());
        parse_arcstats("        42      size       4 1\n", &mut batch);

        let metrics = metrics_of(&mut batch);
        assert_eq!(metrics.len(), 1);
        let size = &metrics[0];
        assert_eq!(size.name, "system.zfs.arc.size");
        if let Some(MetricData::Gauge(Gauge { data_points })) = &size.data {
            assert_eq!(data_points.len(), 1);
            assert_eq!(point_value(data_points, "state", "size"), Some(42.0));
        } else {
            panic!("expected Gauge");
        }
    }

    #[test]
    fn test_parse_arcstats_garbage_lines() {
        // Non-numeric values and short lines must be skipped, not fail.
        let mut batch = MetricBatch::new("test".into());
        parse_arcstats("bogus\n      size\nhits notanumber 4 1\n", &mut batch);
        assert!(metrics_of(&mut batch).is_empty());
    }

    #[test]
    fn test_parse_pool_io() {
        let mut io_points: Vec<DataPoint> = Vec::new();
        let mut op_points: Vec<DataPoint> = Vec::new();
        parse_pool_io(POOL_IO_FIXTURE, "rpool", &mut io_points, &mut op_points);

        assert_eq!(io_points.len(), 2);
        assert_eq!(io_points[0].value, 1073741824.0);
        assert!(
            io_points[0]
                .attrs
                .iter()
                .any(|(k, v)| *k == "pool" && v == "rpool")
        );
        assert!(
            io_points[0]
                .attrs
                .iter()
                .any(|(k, v)| *k == "direction" && v == "read")
        );

        assert_eq!(op_points.len(), 2);
        assert_eq!(op_points[0].value, 123456.0);
        assert!(
            op_points[0]
                .attrs
                .iter()
                .any(|(k, v)| *k == "direction" && v == "read")
        );
        assert_eq!(op_points[1].value, 98765.0);
        assert!(
            op_points[1]
                .attrs
                .iter()
                .any(|(k, v)| *k == "direction" && v == "write")
        );
    }

    #[test]
    fn test_collect_from_fixture_tree() {
        let root = fixture_tree("full");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let _ = std::fs::remove_dir_all(&root);

        let metrics = metrics_of(&mut batch);
        let names: Vec<&str> = metrics.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"system.zfs.arc.size"), "{names:?}");
        assert!(names.contains(&"system.zfs.arc.hits"), "{names:?}");
        assert!(names.contains(&"system.zfs.arc.misses"), "{names:?}");
        assert!(names.contains(&"system.zfs.pool.io"), "{names:?}");
        assert!(names.contains(&"system.zfs.pool.operations"), "{names:?}");
        assert!(names.contains(&"system.zfs.pool.state"), "{names:?}");
        assert_eq!(metrics.len(), 6);

        let io = metrics
            .iter()
            .find(|m| m.name == "system.zfs.pool.io")
            .unwrap();
        if let Some(MetricData::Sum(Sum { data_points, .. })) = &io.data {
            // 2 pools * 2 directions
            assert_eq!(data_points.len(), 4);
            assert_eq!(
                point_value(data_points, "direction", "read"),
                Some(1073741824.0)
            );
        } else {
            panic!("expected Sum");
        }

        let ops = metrics
            .iter()
            .find(|m| m.name == "system.zfs.pool.operations")
            .unwrap();
        if let Some(MetricData::Sum(Sum { data_points, .. })) = &ops.data {
            assert_eq!(data_points.len(), 4);
            assert_eq!(
                point_value(data_points, "direction", "read"),
                Some(123456.0)
            );
            assert_eq!(
                point_value(data_points, "direction", "write"),
                Some(98765.0)
            );
        } else {
            panic!("expected Sum");
        }

        let state = metrics
            .iter()
            .find(|m| m.name == "system.zfs.pool.state")
            .unwrap();
        if let Some(MetricData::Gauge(Gauge { data_points })) = &state.data {
            assert_eq!(data_points.len(), 2);
            assert_eq!(point_value(data_points, "state", "ONLINE"), Some(1.0));
            assert_eq!(point_value(data_points, "state", "DEGRADED"), Some(1.0));
        } else {
            panic!("expected Gauge");
        }
    }

    #[test]
    fn test_collect_from_missing_root() {
        // A nonexistent root must be a clean no-op.
        let mut batch = MetricBatch::new("test".into());
        collect_from(Path::new("/nonexistent-rne-zfs-test"), &mut batch);
        assert!(metrics_of(&mut batch).is_empty());
    }

    #[test]
    fn test_collect_from_no_pools() {
        // arcstats only, no pool subdirectories.
        let root = std::env::temp_dir().join(format!("rne-zfs-nopools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut f = std::fs::File::create(root.join("arcstats")).unwrap();
        f.write_all(ARCSTATS_FIXTURE.as_bytes()).unwrap();

        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let _ = std::fs::remove_dir_all(&root);

        let metrics = metrics_of(&mut batch);
        // Only the ARC metrics, no pool metrics.
        assert_eq!(metrics.len(), 3);
        assert!(!metrics.iter().any(|m| m.name == "system.zfs.pool.io"));
    }
}
