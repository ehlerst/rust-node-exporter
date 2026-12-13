use crate::metrics::{DataPoint, MetricBatch};
use std::path::{Path, PathBuf};

/// Collect CPU frequency metrics from `/sys/devices/system/cpu/cpu*/cpufreq`.
///
/// Reads `scaling_cur_freq`, `scaling_min_freq`, and `scaling_max_freq`
/// (kilohertz) and converts them to hertz.
pub fn collect(batch: &mut MetricBatch) {
    collect_from(Path::new("/sys/devices/system/cpu"), batch);
}

/// Walk a CPU root directory (normally `/sys/devices/system/cpu`; unit
/// tests point this at a fixture tree under a temporary directory instead
/// of the live system). Each `cpuN` subdirectory may hold a `cpufreq`
/// directory with the frequency attribute files.
pub(crate) fn collect_from(root: &Path, batch: &mut MetricBatch) {
    let entries = match read_dir_paths(root) {
        Some(entries) => entries,
        None => return,
    };

    let mut points: Vec<DataPoint> = Vec::new();

    for dir in &entries {
        let cpu_name = match dir.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        if !is_cpu_dir(cpu_name) {
            continue;
        }

        let cpufreq = dir.join("cpufreq");
        for (kind, file) in [
            ("current", "scaling_cur_freq"),
            ("min", "scaling_min_freq"),
            ("max", "scaling_max_freq"),
        ] {
            let raw = read_sysfile(&cpufreq.join(file));
            let khz = match raw.parse::<f64>() {
                Ok(v) => v,
                Err(_) => continue, // file missing or unreadable — skip
            };
            points.push(DataPoint {
                value: khz * 1000.0, // kilohertz -> hertz
                attrs: vec![("cpu", cpu_name.to_owned()), ("kind", kind.to_owned())],
            });
        }
    }

    if !points.is_empty() {
        batch.add_gauge("system.cpu.frequency", "CPU frequency", "Hz", &points);
    }
}

/// True for CPU directory names like `cpu0`, `cpu12` — the prefix `cpu`
/// followed by one or more ASCII digits.
fn is_cpu_dir(name: &str) -> bool {
    let digits = match name.strip_prefix("cpu") {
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

    /// Build a fixture CPU tree under the system temp dir:
    ///
    /// ```text
    /// cpu0/cpufreq/scaling_cur_freq  = "2400000"
    /// cpu0/cpufreq/scaling_min_freq  = "800000"
    /// cpu0/cpufreq/scaling_max_freq  = "3600000"
    /// cpu1/cpufreq/scaling_cur_freq  = "1200000"   (no min/max files)
    /// notacpu                         (plain file — must be skipped)
    /// cpux                            (non-numeric name — must be skipped)
    /// ```
    fn fixture_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rne-cpufreq-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        fn write(root: &Path, rel: &str, content: &str) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(content.as_bytes()).unwrap();
        }

        write(&root, "cpu0/cpufreq/scaling_cur_freq", "2400000\n");
        write(&root, "cpu0/cpufreq/scaling_min_freq", "800000\n");
        write(&root, "cpu0/cpufreq/scaling_max_freq", "3600000\n");
        write(&root, "cpu1/cpufreq/scaling_cur_freq", "1200000\n");
        write(&root, "notacpu", "junk\n");
        write(&root, "cpux", "junk\n");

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
    fn test_is_cpu_dir() {
        assert!(is_cpu_dir("cpu0"));
        assert!(is_cpu_dir("cpu12"));
        assert!(!is_cpu_dir("cpu")); // no digits
        assert!(!is_cpu_dir("cpux")); // non-numeric
        assert!(!is_cpu_dir("notacpu")); // wrong prefix
        assert!(!is_cpu_dir("cpu0b")); // trailing junk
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
        assert_eq!(m.name, "system.cpu.frequency");
        assert_eq!(m.unit, "Hz");

        let points = if let Some(MetricData::Gauge(g)) = &m.data {
            &g.data_points
        } else {
            panic!("system.cpu.frequency is not a gauge");
        };
        // cpu0 has all three kinds, cpu1 only current
        assert_eq!(points.len(), 4);

        let cur0 = points
            .iter()
            .find(|dp| {
                attr_str(dp, "cpu").as_deref() == Some("cpu0")
                    && attr_str(dp, "kind").as_deref() == Some("current")
            })
            .expect("cpu0 current point");
        // 2400000 kHz -> 2.4 GHz in Hz
        assert!((point_value(cur0) - 2_400_000_000.0).abs() < 1e-6);

        let max0 = points
            .iter()
            .find(|dp| {
                attr_str(dp, "cpu").as_deref() == Some("cpu0")
                    && attr_str(dp, "kind").as_deref() == Some("max")
            })
            .expect("cpu0 max point");
        assert!((point_value(max0) - 3_600_000_000.0).abs() < 1e-6);

        let cur1 = points
            .iter()
            .find(|dp| {
                attr_str(dp, "cpu").as_deref() == Some("cpu1")
                    && attr_str(dp, "kind").as_deref() == Some("current")
            })
            .expect("cpu1 current point");
        assert!((point_value(cur1) - 1_200_000_000.0).abs() < 1e-6);
    }

    #[test]
    fn test_collect_from_missing_root() {
        let missing = std::env::temp_dir().join("rne-cpufreq-does-not-exist-never");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&missing, &mut batch);
        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_collect_from_cpu_without_cpufreq() {
        // A cpuN dir with no cpufreq subdirectory produces no metrics.
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("rne-cpufreq-empty-{pid}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("cpu0")).unwrap();

        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let req = batch.build_request();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }
}
