#[cfg(test)]
use crate::metrics::DataPoint;
use crate::metrics::{MetricBatch, PointWriter};
use std::path::Path;

/// Collect ZFS metrics from /proc/spl/kstat/zfs.
///
/// Gracefully no-ops when the directory is absent (ZFS not loaded).
/// Pure `std::fs` — no FFI, no shelling out.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    let root = Path::new("/proc/spl/kstat/zfs");
    if !root.is_dir() {
        return;
    }
    collect_from(root, batch);
}

/// Walk a kstat-zfs root directory. `root` is expected to contain a
/// top-level `arcstats` file plus one subdirectory per pool, each with
/// optional `iostats` (modern OpenZFS) or `io` (legacy) and `state` files.
///
/// Exposed as `pub(crate)` so unit tests can point it at a fixture tree
/// under a temporary directory instead of the live system.
#[optimize(speed)]
pub(crate) fn collect_from(root: &Path, batch: &mut MetricBatch) {
    // ARC statistics
    super::read_file_with(root.join("arcstats"), |arcstats| {
        let trimmed = arcstats.trim();
        if !trimmed.is_empty() {
            parse_arcstats(trimmed, batch);
        }
    });

    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };

    let mut io_writer = batch.start_points(8);
    let mut op_writer = batch.start_points(8);
    let mut state_writer = batch.start_points(4);

    for entry in entries.flatten() {
        let mut dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let os_name = entry.file_name();
        let Some(pool) = os_name.to_str() else {
            continue;
        };

        // Modern OpenZFS uses <pool>/iostats (3-column name type data).
        // Fall back to legacy <pool>/io (4-column value name type mtime) if absent.
        dir.push("iostats");
        if dir.is_file() {
            super::read_file_with(&dir, |content| {
                parse_pool_iostats_into(content.trim(), pool, &mut io_writer, &mut op_writer);
            });
            dir.pop();
        } else {
            dir.pop();
            dir.push("io");
            if dir.is_file() {
                super::read_file_with(&dir, |content| {
                    parse_pool_io_into(content.trim(), pool, &mut io_writer, &mut op_writer);
                });
            }
            dir.pop();
        }

        dir.push("state");
        if dir.is_file() {
            super::read_file_with(&dir, |raw| {
                let state = raw.trim();
                if !state.is_empty() {
                    state_writer.push(1.0, &[("pool", pool), ("state", state)]);
                }
            });
        }
    }

    batch.finish_counter("system.zfs.pool.io", "ZFS pool I/O bytes", "By", io_writer);
    batch.finish_counter(
        "system.zfs.pool.operations",
        "ZFS pool I/O operations",
        "{operations}",
        op_writer,
    );
    batch.finish_gauge("system.zfs.pool.state", "ZFS pool state", "1", state_writer);
}

/// Parse the content of /proc/spl/kstat/zfs/arcstats and record ARC
/// metrics into `batch`.
#[optimize(speed)]
pub(crate) fn parse_arcstats(content: &str, batch: &mut MetricBatch) {
    let mut size: Option<u64> = None;
    let mut c_max: Option<u64> = None;
    let mut hits: Option<u64> = None;
    let mut misses: Option<u64> = None;

    for line in content.lines().skip(2) {
        let mut fields = line.split_ascii_whitespace();
        let Some(name) = fields.next() else { continue };
        let Some(_ty) = fields.next() else { continue };
        let Some(val_str) = fields.next() else {
            continue;
        };
        let Ok(value) = val_str.parse::<u64>() else {
            continue;
        };
        match name {
            "size" => size = Some(value),
            "c_max" => c_max = Some(value),
            "hits" => hits = Some(value),
            // Modern OpenZFS spells it "misses"; accept "miss" as alias.
            "misses" | "miss" => misses = Some(value),
            _ => {}
        }
    }

    let mut size_writer = batch.start_points(2);
    if let Some(v) = size {
        size_writer.push(v as f64, &[("state", "size")]);
    }
    if let Some(v) = c_max {
        size_writer.push(v as f64, &[("state", "c_max")]);
    }
    batch.finish_gauge("system.zfs.arc.size", "ZFS ARC size", "By", size_writer);
    if let Some(v) = hits {
        batch.add_counter_one("system.zfs.arc.hits", "ZFS ARC hits", "{hits}", v as f64);
    }
    if let Some(v) = misses {
        batch.add_counter_one(
            "system.zfs.arc.misses",
            "ZFS ARC misses",
            "{misses}",
            v as f64,
        );
    }
}

#[optimize(speed)]
fn parse_pool_iostats_totals(content: &str) -> (u64, u64, u64, u64) {
    let mut arc_read_count = 0u64;
    let mut arc_read_bytes = 0u64;
    let mut arc_write_count = 0u64;
    let mut arc_write_bytes = 0u64;
    let mut direct_read_count = 0u64;
    let mut direct_read_bytes = 0u64;
    let mut direct_write_count = 0u64;
    let mut direct_write_bytes = 0u64;

    for line in content.lines().skip(2) {
        let mut fields = line.split_ascii_whitespace();
        let Some(name) = fields.next() else { continue };
        let Some(_ty) = fields.next() else { continue };
        let Some(val_str) = fields.next() else {
            continue;
        };
        let Ok(value) = val_str.parse::<u64>() else {
            continue;
        };
        match name {
            "arc_read_count" => arc_read_count = value,
            "arc_read_bytes" => arc_read_bytes = value,
            "arc_write_count" => arc_write_count = value,
            "arc_write_bytes" => arc_write_bytes = value,
            "direct_read_count" => direct_read_count = value,
            "direct_read_bytes" => direct_read_bytes = value,
            "direct_write_count" => direct_write_count = value,
            "direct_write_bytes" => direct_write_bytes = value,
            _ => {}
        }
    }

    (
        arc_read_bytes.saturating_add(direct_read_bytes),
        arc_write_bytes.saturating_add(direct_write_bytes),
        arc_read_count.saturating_add(direct_read_count),
        arc_write_count.saturating_add(direct_write_count),
    )
}

#[optimize(speed)]
fn parse_pool_iostats_into(
    content: &str,
    pool: &str,
    io_writer: &mut PointWriter,
    op_writer: &mut PointWriter,
) {
    let (read_bytes, write_bytes, read_ops, write_ops) = parse_pool_iostats_totals(content);
    if read_bytes > 0 || write_bytes > 0 {
        io_writer.push(read_bytes as f64, &[("pool", pool), ("direction", "read")]);
        io_writer.push(
            write_bytes as f64,
            &[("pool", pool), ("direction", "write")],
        );
    }
    if read_ops > 0 || write_ops > 0 {
        op_writer.push(read_ops as f64, &[("pool", pool), ("direction", "read")]);
        op_writer.push(write_ops as f64, &[("pool", pool), ("direction", "write")]);
    }
}

#[cfg(test)]
pub(crate) fn parse_pool_iostats(
    content: &str,
    pool: &str,
    io_points: &mut Vec<DataPoint>,
    op_points: &mut Vec<DataPoint>,
) {
    let (read_bytes, write_bytes, read_ops, write_ops) = parse_pool_iostats_totals(content);
    if read_bytes > 0 || write_bytes > 0 {
        io_points.push(DataPoint {
            value: read_bytes as f64,
            attrs: vec![("pool", pool.into()), ("direction", "read".into())],
        });
        io_points.push(DataPoint {
            value: write_bytes as f64,
            attrs: vec![("pool", pool.into()), ("direction", "write".into())],
        });
    }
    if read_ops > 0 || write_ops > 0 {
        op_points.push(DataPoint {
            value: read_ops as f64,
            attrs: vec![("pool", pool.into()), ("direction", "read".into())],
        });
        op_points.push(DataPoint {
            value: write_ops as f64,
            attrs: vec![("pool", pool.into()), ("direction", "write".into())],
        });
    }
}

#[optimize(speed)]
fn parse_pool_io_fields(content: &str) -> (Option<i64>, Option<i64>, Option<i64>, Option<i64>) {
    let mut reads = None;
    let mut writes = None;
    let mut nread = None;
    let mut nwritten = None;

    for line in content.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(val_str) = fields.next() else {
            continue;
        };
        let Some(name) = fields.next() else { continue };
        let Ok(value) = val_str.parse::<i64>() else {
            continue;
        };
        match name {
            "reads" => reads = Some(value),
            "writes" => writes = Some(value),
            "nread" => nread = Some(value),
            "nwritten" => nwritten = Some(value),
            _ => {}
        }
    }
    (nread, nwritten, reads, writes)
}

#[optimize(speed)]
fn parse_pool_io_into(
    content: &str,
    pool: &str,
    io_writer: &mut PointWriter,
    op_writer: &mut PointWriter,
) {
    let (nread, nwritten, reads, writes) = parse_pool_io_fields(content);
    if let Some(v) = nread {
        io_writer.push(v as f64, &[("pool", pool), ("direction", "read")]);
    }
    if let Some(v) = nwritten {
        io_writer.push(v as f64, &[("pool", pool), ("direction", "write")]);
    }
    if let Some(v) = reads {
        op_writer.push(v as f64, &[("pool", pool), ("direction", "read")]);
    }
    if let Some(v) = writes {
        op_writer.push(v as f64, &[("pool", pool), ("direction", "write")]);
    }
}

#[cfg(test)]
pub(crate) fn parse_pool_io(
    content: &str,
    pool: &str,
    io_points: &mut Vec<DataPoint>,
    op_points: &mut Vec<DataPoint>,
) {
    let (nread, nwritten, reads, writes) = parse_pool_io_fields(content);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::opentelemetry::proto::common::v1::any_value;
    use crate::proto::opentelemetry::proto::metrics::v1::metric::Data as MetricData;
    use crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value as PointValue;
    use crate::proto::opentelemetry::proto::metrics::v1::{Gauge, Metric, NumberDataPoint, Sum};
    use std::io::Write;
    use std::path::PathBuf;

    /// Real OpenZFS arcstats fixture: 3-column `name type data` with two
    /// header lines (numeric metadata + "name type data").
    const ARCSTATS_FIXTURE: &str = "\
23 1 0x01 148 40256 1988327387 80771575836092
name                            type data
hits                            4    23516748
misses                          4    856751
c_max                           4    10090446848
size                            4    9637675168
";

    /// Real OpenZFS <pool>/iostats fixture: 3-column `name type data` with
    /// two header lines. ARC and direct counters are tracked separately.
    const POOL_IOSTATS_FIXTURE: &str = "\
82 1 0x01 26 7072 2174625776 80778525098463
name                            type data
arc_read_count                  4    856711
arc_read_bytes                  4    13965119488
arc_write_count                 4    5770298
arc_write_bytes                 4    24341284311
direct_read_count               4    0
direct_read_bytes               4    0
direct_write_count              4    0
direct_write_bytes              4    0
";

    /// Legacy <pool>/io fixture: 4-column `value name type mtime` format
    /// for fallback testing on older ZFS installations.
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

    /// Build a fixture kstat-zfs tree under the system temp dir.
    ///
    /// Uses real OpenZFS 3-column `iostats` files for the pools.
    ///
    /// ```text
    /// arcstats            (top-level ARC stats file)
    /// notapool            (plain file at the root — must be skipped)
    /// zfs/                (ZFS global directory — no iostats/state, skipped)
    /// rpool/iostats rpool/state="ONLINE"
    /// tank/iostats  tank/state="DEGRADED"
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
        write(&root, "rpool/iostats", POOL_IOSTATS_FIXTURE);
        write(&root, "rpool/state", "ONLINE\n");
        write(&root, "tank/iostats", POOL_IOSTATS_FIXTURE);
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
            assert_eq!(
                point_value(data_points, "state", "size"),
                Some(9637675168.0)
            );
            assert_eq!(
                point_value(data_points, "state", "c_max"),
                Some(10090446848.0)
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
                Some(PointValue::AsDouble(23516748.0))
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
                Some(PointValue::AsDouble(856751.0))
            ));
        } else {
            panic!("expected Sum");
        }
    }

    #[test]
    fn test_parse_arcstats_miss_alias() {
        // "miss" (without trailing "es") must be accepted as an alias for "misses".
        let fixture = "\
1 1 0x01 3 100 0 0
name type data
miss 4 42
";
        let mut batch = MetricBatch::new("test".into());
        parse_arcstats(fixture, &mut batch);

        let metrics = metrics_of(&mut batch);
        assert_eq!(metrics.len(), 1);
        let misses = &metrics[0];
        assert_eq!(misses.name, "system.zfs.arc.misses");
        if let Some(MetricData::Sum(Sum { data_points, .. })) = &misses.data {
            assert_eq!(data_points.len(), 1);
            assert!(matches!(
                data_points[0].value.as_ref(),
                Some(PointValue::AsDouble(42.0))
            ));
        } else {
            panic!("expected Sum");
        }
    }

    #[test]
    fn test_parse_arcstats_missing_fields() {
        // A minimal 3-column file without c_max/hits/misses still yields the size point.
        let fixture = "\
1 1 0x01 3 100 0 0
name type data
size 4 42
";
        let mut batch = MetricBatch::new("test".into());
        parse_arcstats(fixture, &mut batch);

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
        // Non-numeric values, short lines, and header lines must be skipped.
        // The third column must be a valid u64; if it's garbage the line is ignored.
        let fixture = "\
1 1 0x01 3 100 0 0
name type data
bogus 4 notanumber
size
hits 4 notanumber
";
        let mut batch = MetricBatch::new("test".into());
        parse_arcstats(fixture, &mut batch);
        assert!(metrics_of(&mut batch).is_empty());
    }

    #[test]
    fn test_parse_pool_iostats() {
        let mut io_points: Vec<DataPoint> = Vec::new();
        let mut op_points: Vec<DataPoint> = Vec::new();
        parse_pool_iostats(
            POOL_IOSTATS_FIXTURE,
            "rpool",
            &mut io_points,
            &mut op_points,
        );

        // read bytes = arc_read_bytes + direct_read_bytes = 13965119488 + 0
        // write bytes = arc_write_bytes + direct_write_bytes = 24341284311 + 0
        assert_eq!(io_points.len(), 2);
        assert_eq!(io_points[0].value, 13965119488.0);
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
        assert_eq!(io_points[1].value, 24341284311.0);
        assert!(
            io_points[1]
                .attrs
                .iter()
                .any(|(k, v)| *k == "direction" && v == "write")
        );

        // read ops = arc_read_count + direct_read_count = 856711 + 0
        // write ops = arc_write_count + direct_write_count = 5770298 + 0
        assert_eq!(op_points.len(), 2);
        assert_eq!(op_points[0].value, 856711.0);
        assert!(
            op_points[0]
                .attrs
                .iter()
                .any(|(k, v)| *k == "direction" && v == "read")
        );
        assert_eq!(op_points[1].value, 5770298.0);
        assert!(
            op_points[1]
                .attrs
                .iter()
                .any(|(k, v)| *k == "direction" && v == "write")
        );
    }

    #[test]
    fn test_parse_pool_iostats_with_direct() {
        // Test that arc + direct are summed correctly.
        let fixture = "\
1 1 0x01 8 200 0 0
name type data
arc_read_count 4 100
arc_read_bytes 4 1000
direct_read_count 4 50
direct_read_bytes 4 500
arc_write_count 4 200
arc_write_bytes 4 2000
direct_write_count 4 75
direct_write_bytes 4 750
";
        let mut io_points: Vec<DataPoint> = Vec::new();
        let mut op_points: Vec<DataPoint> = Vec::new();
        parse_pool_iostats(fixture, "tank", &mut io_points, &mut op_points);

        assert_eq!(io_points.len(), 2);
        // read bytes: 1000 + 500 = 1500
        assert_eq!(io_points[0].value, 1500.0);
        assert!(
            io_points[0]
                .attrs
                .iter()
                .any(|(k, v)| *k == "direction" && v == "read")
        );
        // write bytes: 2000 + 750 = 2750
        assert_eq!(io_points[1].value, 2750.0);
        assert!(
            io_points[1]
                .attrs
                .iter()
                .any(|(k, v)| *k == "direction" && v == "write")
        );

        assert_eq!(op_points.len(), 2);
        // read ops: 100 + 50 = 150
        assert_eq!(op_points[0].value, 150.0);
        assert!(
            op_points[0]
                .attrs
                .iter()
                .any(|(k, v)| *k == "direction" && v == "read")
        );
        // write ops: 200 + 75 = 275
        assert_eq!(op_points[1].value, 275.0);
        assert!(
            op_points[1]
                .attrs
                .iter()
                .any(|(k, v)| *k == "direction" && v == "write")
        );
    }

    #[test]
    fn test_parse_pool_io_legacy() {
        // Legacy 4-column io format fallback.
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
                Some(13965119488.0)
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
                Some(856711.0)
            );
            assert_eq!(
                point_value(data_points, "direction", "write"),
                Some(5770298.0)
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
