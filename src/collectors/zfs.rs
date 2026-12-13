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
/// optional `iostats` (modern OpenZFS) or `io` (legacy) and `state` files.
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

        // Modern OpenZFS uses <pool>/iostats (3-column name type data).
        // Fall back to legacy <pool>/io (4-column value name type mtime) if absent.
        let iostats_file = dir.join("iostats");
        if iostats_file.is_file() {
            parse_pool_iostats(
                &read_file(&iostats_file),
                &pool,
                &mut io_points,
                &mut op_points,
            );
        } else {
            let io_file = dir.join("io");
            if io_file.is_file() {
                parse_pool_io(&read_file(&io_file), &pool, &mut io_points, &mut op_points);
            }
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
/// Real Linux OpenZFS uses a 3-column `name type data` format with two
/// header lines (a numeric metadata line followed by `name type data`).
/// We skip the header lines, then match `size`, `c_max` (gauge
/// `system.zfs.arc.size` with attribute `state` ∈ {size,c_max}) and
/// `hits`, `misses` (cumulative counters `system.zfs.arc.hits` /
/// `system.zfs.arc.misses`). The on-disk field is spelled `misses` on
/// modern OpenZFS; `miss` is accepted as a compatibility alias.
pub(crate) fn parse_arcstats(content: &str, batch: &mut MetricBatch) {
    let mut size: Option<u64> = None;
    let mut c_max: Option<u64> = None;
    let mut hits: Option<u64> = None;
    let mut misses: Option<u64> = None;

    for (line_num, line) in content.lines().enumerate() {
        // Skip the two header lines (numeric metadata + "name type data").
        if line_num < 2 {
            continue;
        }
        let fields: Vec<&str> = line.split_ascii_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        // 3-column format: name type data
        let value: u64 = match fields[2].parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        match fields[0] {
            "size" => size = Some(value),
            "c_max" => c_max = Some(value),
            "hits" => hits = Some(value),
            // Modern OpenZFS spells it "misses"; accept "miss" as alias.
            "misses" | "miss" => misses = Some(value),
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
    if let Some(v) = misses {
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

/// Parse the content of /proc/spl/kstat/zfs/<pool>/iostats (modern
/// OpenZFS 3-column `name type data` format) and append per-pool I/O
/// byte and operation points.
///
/// ARC and direct I/O counters are summed together:
///   read bytes  = arc_read_bytes  + direct_read_bytes
///   write bytes = arc_write_bytes + direct_write_bytes
///   read ops    = arc_read_count  + direct_read_count
///   write ops   = arc_write_count + direct_write_count
pub(crate) fn parse_pool_iostats(
    content: &str,
    pool: &str,
    io_points: &mut Vec<DataPoint>,
    op_points: &mut Vec<DataPoint>,
) {
    let mut arc_read_count: Option<u64> = None;
    let mut arc_read_bytes: Option<u64> = None;
    let mut arc_write_count: Option<u64> = None;
    let mut arc_write_bytes: Option<u64> = None;
    let mut direct_read_count: Option<u64> = None;
    let mut direct_read_bytes: Option<u64> = None;
    let mut direct_write_count: Option<u64> = None;
    let mut direct_write_bytes: Option<u64> = None;

    for (line_num, line) in content.lines().enumerate() {
        // Skip the two header lines (numeric metadata + "name type data").
        if line_num < 2 {
            continue;
        }
        let fields: Vec<&str> = line.split_ascii_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        let value: u64 = match fields[2].parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        match fields[0] {
            "arc_read_count" => arc_read_count = Some(value),
            "arc_read_bytes" => arc_read_bytes = Some(value),
            "arc_write_count" => arc_write_count = Some(value),
            "arc_write_bytes" => arc_write_bytes = Some(value),
            "direct_read_count" => direct_read_count = Some(value),
            "direct_read_bytes" => direct_read_bytes = Some(value),
            "direct_write_count" => direct_write_count = Some(value),
            "direct_write_bytes" => direct_write_bytes = Some(value),
            _ => {}
        }
    }

    let read_bytes = arc_read_bytes
        .unwrap_or(0)
        .saturating_add(direct_read_bytes.unwrap_or(0));
    let write_bytes = arc_write_bytes
        .unwrap_or(0)
        .saturating_add(direct_write_bytes.unwrap_or(0));
    let read_ops = arc_read_count
        .unwrap_or(0)
        .saturating_add(direct_read_count.unwrap_or(0));
    let write_ops = arc_write_count
        .unwrap_or(0)
        .saturating_add(direct_write_count.unwrap_or(0));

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

/// Parse the content of /proc/spl/kstat/zfs/<pool>/io (legacy 4-column
/// `value name type mtime` format) and append per-pool I/O byte and
/// operation points. We track `reads`, `writes`, `nread`, and `nwritten`.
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
