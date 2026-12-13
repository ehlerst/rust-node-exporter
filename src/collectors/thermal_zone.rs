use crate::metrics::{DataPoint, MetricBatch};
use std::path::{Path, PathBuf};

/// Collect thermal zone temperature metrics from
/// `/sys/class/thermal/thermal_zone*/{type,temp}`.
///
/// Temperatures are reported by sysfs in millidegrees Celsius and are
/// converted to degrees C.
pub fn collect(batch: &mut MetricBatch) {
    collect_from(Path::new("/sys/class/thermal"), batch);
}

/// Walk a thermal class root directory (normally `/sys/class/thermal`;
/// unit tests point this at a fixture tree under a temporary directory
/// instead of the live system). Only `thermal_zoneN` subdirectories are
/// considered — e.g. `cooling_device*` entries are skipped.
pub(crate) fn collect_from(root: &Path, batch: &mut MetricBatch) {
    let entries = match read_dir_paths(root) {
        Some(entries) => entries,
        None => return,
    };

    let mut points: Vec<DataPoint> = Vec::new();

    for dir in &entries {
        let zone_name = match dir.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        if !is_thermal_zone_dir(zone_name) || !dir.is_dir() {
            continue;
        }

        let temp_raw = read_sysfile(&dir.join("temp"));
        let millidegrees = match temp_raw.parse::<f64>() {
            Ok(v) => v,
            Err(_) => continue, // file missing, unreadable, or not numeric
        };

        let zone_type = read_sysfile(&dir.join("type"));
        if zone_type.is_empty() {
            continue;
        }

        points.push(DataPoint {
            value: millidegrees / 1000.0, // millidegrees C -> C
            attrs: vec![("zone", zone_name.to_owned()), ("type", zone_type)],
        });
    }

    if !points.is_empty() {
        batch.add_gauge(
            "system.thermal_zone.temperature",
            "Thermal zone temperature",
            "Cel",
            &points,
        );
    }
}

/// True for thermal zone directory names like `thermal_zone0`,
/// `thermal_zone12` — the prefix `thermal_zone` followed by one or more
/// ASCII digits.
fn is_thermal_zone_dir(name: &str) -> bool {
    let digits = match name.strip_prefix("thermal_zone") {
        Some(d) => d,
        None => return false,
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Read directory entries into paths, skipping unreadable entries.
fn read_dir_paths(dir: &Path) -> Option<Vec<PathBuf>> {
    std::fs::read_dir(dir)
        .ok()
        .map(|entries| entries.filter_map(|e| e.ok().map(|e| e.path())).collect())
}

/// Read a sysfs attribute file, trimmed; empty string on any error.
fn read_sysfile(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::opentelemetry::proto::common::v1::{AnyValue, any_value};
    use crate::proto::opentelemetry::proto::metrics::v1::NumberDataPoint;
    use crate::proto::opentelemetry::proto::metrics::v1::metric::Data as MetricData;
    use crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value as PointValue;
    use std::io::Write;

    /// Build a fixture thermal class tree under the system temp dir:
    ///
    /// ```text
    /// thermal_zone0/type = "x86_pkg_temp"
    /// thermal_zone0/temp = "45000"
    /// thermal_zone1/type = "acpitz"
    /// thermal_zone1/temp = "29500"
    /// thermal_zone2/type = "broke"   (no temp file — must be skipped)
    /// cooling_device0/    (directory — must be skipped)
    /// notazone            (plain file — must be skipped)
    /// ```
    fn fixture_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rne-thermal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        fn write(root: &Path, rel: &str, content: &str) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(content.as_bytes()).unwrap();
        }

        write(&root, "thermal_zone0/type", "x86_pkg_temp\n");
        write(&root, "thermal_zone0/temp", "45000\n");
        write(&root, "thermal_zone1/type", "acpitz\n");
        write(&root, "thermal_zone1/temp", "29500\n");
        write(&root, "thermal_zone2/type", "broke\n");
        std::fs::create_dir_all(root.join("cooling_device0")).unwrap();
        write(&root, "notazone", "junk\n");

        root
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

    #[test]
    fn test_is_thermal_zone_dir() {
        assert!(is_thermal_zone_dir("thermal_zone0"));
        assert!(is_thermal_zone_dir("thermal_zone12"));
        assert!(!is_thermal_zone_dir("thermal_zone")); // no digits
        assert!(!is_thermal_zone_dir("thermal_zoneX")); // non-numeric
        assert!(!is_thermal_zone_dir("cooling_device0")); // wrong prefix
    }

    #[test]
    fn test_collect_from_fixture_tree() {
        let root = fixture_tree("collect");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let req = batch.build_request();
        let _ = std::fs::remove_dir_all(&root);

        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 1);
        let m = &metrics[0];
        assert_eq!(m.name, "system.thermal_zone.temperature");
        assert_eq!(m.unit, "Cel");

        let points = if let Some(MetricData::Gauge(g)) = &m.data {
            &g.data_points
        } else {
            panic!("system.thermal_zone.temperature is not a gauge");
        };
        // zone0 and zone1 only; zone2 has no temp file
        assert_eq!(points.len(), 2);

        let z0 = points
            .iter()
            .find(|dp| attr_str(dp, "zone").as_deref() == Some("thermal_zone0"))
            .expect("zone0 point");
        // 45000 millidegrees -> 45.0 C
        assert!((point_value(z0) - 45.0).abs() < 1e-9);
        assert_eq!(attr_str(z0, "type").as_deref(), Some("x86_pkg_temp"));

        let z1 = points
            .iter()
            .find(|dp| attr_str(dp, "zone").as_deref() == Some("thermal_zone1"))
            .expect("zone1 point");
        assert!((point_value(z1) - 29.5).abs() < 1e-9);
        assert_eq!(attr_str(z1, "type").as_deref(), Some("acpitz"));
    }

    #[test]
    fn test_collect_from_missing_root() {
        let missing = std::env::temp_dir().join("rne-thermal-does-not-exist-never");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&missing, &mut batch);
        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_collect_from_zoneless_root() {
        // A root with only cooling_device dirs produces no metrics.
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("rne-thermal-empty-{pid}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("cooling_device7")).unwrap();
        let mut f = std::fs::File::create(root.join("notazone")).unwrap();
        f.write_all(b"junk\n").unwrap();

        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let req = batch.build_request();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }
}
