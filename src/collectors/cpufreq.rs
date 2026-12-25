use crate::metrics::MetricBatch;
use std::path::Path;

/// Collect CPU frequency metrics from `/sys/devices/system/cpu/cpu*/cpufreq`.
///
/// Reads `scaling_cur_freq`, `scaling_min_freq`, and `scaling_max_freq`
/// (kilohertz) and converts them to hertz.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    collect_from(Path::new("/sys/devices/system/cpu"), batch);
}

/// Walk a CPU root directory (normally `/sys/devices/system/cpu`; unit
/// tests point this at a fixture tree under a temporary directory instead
/// of the live system). Each `cpuN` subdirectory may hold a `cpufreq`
/// directory with the frequency attribute files.
#[optimize(speed)]
pub(crate) fn collect_from(root: &Path, batch: &mut MetricBatch) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };

    let mut writer = batch.start_points(48);

    for entry in entries.flatten() {
        let os_name = entry.file_name();
        let Some(cpu_name) = os_name.to_str() else {
            continue;
        };
        if !is_cpu_dir(cpu_name) {
            continue;
        }

        let mut path = entry.path();
        path.push("cpufreq");
        for (kind, file) in [
            ("current", "scaling_cur_freq"),
            ("min", "scaling_min_freq"),
            ("max", "scaling_max_freq"),
        ] {
            path.push(file);
            let khz = super::read_file_with(&path, |s| s.trim().parse::<f64>().ok());
            path.pop();
            if let Some(khz) = khz {
                writer.push(khz * 1000.0, &[("cpu", cpu_name), ("kind", kind)]);
            }
        }
    }

    batch.finish_gauge("system.cpu.frequency", "CPU frequency", "Hz", writer);
}

/// True for CPU directory names like `cpu0`, `cpu12` — the prefix `cpu`
/// followed by one or more ASCII digits.
#[optimize(speed)]
fn is_cpu_dir(name: &str) -> bool {
    let Some(digits) = name.strip_prefix("cpu") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::opentelemetry::proto::common::v1::{AnyValue, any_value};
    use crate::proto::opentelemetry::proto::metrics::v1::NumberDataPoint;
    use crate::proto::opentelemetry::proto::metrics::v1::metric::Data as MetricData;
    use crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value as PointValue;
    use std::io::Write;
    use std::path::PathBuf;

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
