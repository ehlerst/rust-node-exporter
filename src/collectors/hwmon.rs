use crate::metrics::MetricBatch;
use std::path::Path;

/// Collect hardware-monitoring (hwmon) sensor metrics from /sys/class/hwmon.
///
/// Reads temperature (`temp*_input`, millidegrees C), fan (`fan*_input`, RPM),
/// and voltage (`in*_input`, millivolts) sensors along with their optional
/// `<sensor>_label` files and the chip `name` file. Pure `std::fs` — no
/// libsensors FFI or bindgen.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    collect_from(Path::new("/sys/class/hwmon"), batch);
}

/// Walk a hwmon root directory; each subdirectory is a chip (e.g. `hwmon0`).
///
/// Exposed as `pub(crate)` so unit tests can point it at a fixture tree
/// under a temporary directory instead of the live system.
#[optimize(speed)]
pub(crate) fn collect_from(root: &Path, batch: &mut MetricBatch) {
    let Ok(chips) = std::fs::read_dir(root) else {
        return;
    };

    let mut temp_writer = batch.start_points(16);
    let mut fan_writer = batch.start_points(8);
    let mut volt_writer = batch.start_points(8);
    let mut chip_buf = String::with_capacity(32);
    let mut label_name_buf = String::with_capacity(32);
    let mut label_val_buf = String::with_capacity(32);

    for entry in chips.flatten() {
        let mut dir = entry.path();
        if !dir.is_dir() {
            continue;
        }

        // Chip name from the `name` attribute file; fall back to the
        // directory name (e.g. "hwmon0") if it is missing or empty.
        chip_buf.clear();
        dir.push("name");
        super::read_file_with(&dir, |s| chip_buf.push_str(s.trim()));
        dir.pop();
        if chip_buf.is_empty()
            && let Some(n) = dir.file_name()
        {
            chip_buf.push_str(&n.to_string_lossy());
        }

        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };

        for file_entry in files.flatten() {
            let os_name = file_entry.file_name();
            let Some(fname) = os_name.to_str() else {
                continue;
            };
            let Some((kind, sensor)) = parse_sensor_name_ref(fname) else {
                continue;
            };

            dir.push(fname);
            let raw_value = super::read_file_with(&dir, |s| s.trim().parse::<f64>().ok());
            dir.pop();
            let Some(raw_value) = raw_value else {
                continue;
            };

            let value = match kind {
                SensorKind::Temperature => raw_value / 1000.0, // millidegrees C -> C
                SensorKind::Fan => raw_value,                  // already RPM
                SensorKind::Voltage => raw_value / 1000.0,     // millivolts -> V
            };

            label_name_buf.clear();
            label_name_buf.push_str(sensor);
            label_name_buf.push_str("_label");
            label_val_buf.clear();
            dir.push(&label_name_buf);
            super::read_file_with(&dir, |s| label_val_buf.push_str(s.trim()));
            dir.pop();

            let writer = match kind {
                SensorKind::Temperature => &mut temp_writer,
                SensorKind::Fan => &mut fan_writer,
                SensorKind::Voltage => &mut volt_writer,
            };
            if label_val_buf.is_empty() {
                writer.push(value, &[("sensor", sensor), ("chip", chip_buf.as_str())]);
            } else {
                writer.push(
                    value,
                    &[
                        ("sensor", sensor),
                        ("chip", chip_buf.as_str()),
                        ("label", label_val_buf.as_str()),
                    ],
                );
            }
        }
    }

    batch.finish_gauge(
        "system.physical_entity.temperature",
        "Hardware sensor temperature",
        "Cel",
        temp_writer,
    );
    batch.finish_gauge(
        "system.physical_entity.fan_speed",
        "Hardware fan speed",
        "RPM",
        fan_writer,
    );
    batch.finish_gauge(
        "system.physical_entity.voltage",
        "Hardware sensor voltage",
        "V",
        volt_writer,
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SensorKind {
    Temperature,
    Fan,
    Voltage,
}

/// Zero-allocation parser for hwmon attribute file names like `temp2_input`.
#[optimize(speed)]
fn parse_sensor_name_ref(fname: &str) -> Option<(SensorKind, &str)> {
    let body = fname.strip_suffix("_input")?;
    let (kind, prefix_len) = if body.starts_with("temp") {
        (SensorKind::Temperature, 4)
    } else if body.starts_with("fan") {
        (SensorKind::Fan, 3)
    } else if body.starts_with("in") {
        (SensorKind::Voltage, 2)
    } else {
        return None;
    };

    let index = &body[prefix_len..];
    if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((kind, body))
}

#[cfg(test)]
fn parse_sensor_name(fname: &str) -> Option<(SensorKind, String)> {
    parse_sensor_name_ref(fname).map(|(k, s)| (k, s.to_owned()))
}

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

    /// Build a fixture hwmon tree under the system temp dir:
    ///
    /// ```text
    /// hwmon0/  name="coretemp"
    ///          temp1_input="45000"   temp1_label="Package id 0"
    ///          temp2_input="37500"           (no label)
    ///          fan1_input="1200"             (no label)
    ///          in1_input="1234"      in1_label="VCCIN"
    ///          update_interval="1000"        (must be ignored)
    /// hwmon1/  name="acpitz"
    ///          temp1_input="29500"
    /// notachip (plain file at the root — must be skipped)
    /// ```
    fn fixture_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rne-hwmon-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        fn write(root: &Path, rel: &str, content: &str) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(content.as_bytes()).unwrap();
        }

        write(&root, "hwmon0/name", "coretemp\n");
        write(&root, "hwmon0/temp1_input", "45000\n");
        write(&root, "hwmon0/temp1_label", "Package id 0\n");
        write(&root, "hwmon0/temp2_input", "37500\n");
        write(&root, "hwmon0/fan1_input", "1200\n");
        write(&root, "hwmon0/in1_input", "1234\n");
        write(&root, "hwmon0/in1_label", "VCCIN\n");
        write(&root, "hwmon0/update_interval", "1000\n");
        write(&root, "hwmon1/name", "acpitz\n");
        write(&root, "hwmon1/temp1_input", "29500\n");
        write(&root, "notachip", "junk\n");

        root
    }

    fn drop_tree(root: &Path) {
        let _ = std::fs::remove_dir_all(root);
    }

    /// Locate a gauge metric by name and return its data points.
    fn gauge_points<'a>(
        req: &'a ExportMetricsServiceRequest,
        name: &str,
    ) -> &'a Vec<NumberDataPoint> {
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        let m = metrics
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("metric {name} not found"));
        if let Some(MetricData::Gauge(g)) = &m.data {
            &g.data_points
        } else {
            panic!("metric {name} is not a gauge");
        }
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
    fn test_parse_sensor_name() {
        assert_eq!(
            parse_sensor_name("temp1_input"),
            Some((SensorKind::Temperature, "temp1".to_owned()))
        );
        assert_eq!(
            parse_sensor_name("fan2_input"),
            Some((SensorKind::Fan, "fan2".to_owned()))
        );
        assert_eq!(
            parse_sensor_name("in10_input"),
            Some((SensorKind::Voltage, "in10".to_owned()))
        );
        // Non-input files are ignored
        assert_eq!(parse_sensor_name("temp1_label"), None);
        assert_eq!(parse_sensor_name("update_interval"), None);
        assert_eq!(parse_sensor_name("name"), None);
        assert_eq!(parse_sensor_name("input"), None);
        // Missing index is rejected
        assert_eq!(parse_sensor_name("temp_input"), None);
        assert_eq!(parse_sensor_name("fan_input"), None);
    }

    #[test]
    fn test_collect_from_fixture_tree() {
        let root = fixture_tree("collect");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);

        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 3); // temperature, fan_speed, voltage

        // Temperature: 3 sensors, millidegrees -> degrees
        let temps = gauge_points(&req, "system.physical_entity.temperature");
        assert_eq!(temps.len(), 3);

        let t1 = temps
            .iter()
            .find(|dp| {
                attr_str(dp, "sensor").as_deref() == Some("temp1")
                    && attr_str(dp, "chip").as_deref() == Some("coretemp")
            })
            .expect("hwmon0/temp1 point");
        assert!((point_value(t1) - 45.0).abs() < 1e-9);
        assert_eq!(attr_str(t1, "label").as_deref(), Some("Package id 0"));

        let t2 = temps
            .iter()
            .find(|dp| attr_str(dp, "sensor").as_deref() == Some("temp2"))
            .expect("hwmon0/temp2 point");
        assert!((point_value(t2) - 37.5).abs() < 1e-9);
        // No temp2_label file in the fixture
        assert_eq!(attr_str(t2, "label").as_deref(), None);

        let t3 = temps
            .iter()
            .find(|dp| attr_str(dp, "chip").as_deref() == Some("acpitz"))
            .expect("hwmon1 point");
        assert!((point_value(t3) - 29.5).abs() < 1e-9);

        // Fan: 1 sensor, raw RPM
        let fans = gauge_points(&req, "system.physical_entity.fan_speed");
        assert_eq!(fans.len(), 1);
        assert!((point_value(&fans[0]) - 1200.0).abs() < 1e-9);
        assert_eq!(attr_str(&fans[0], "chip").as_deref(), Some("coretemp"));

        // Voltage: 1 sensor, millivolts -> volts
        let volts = gauge_points(&req, "system.physical_entity.voltage");
        assert_eq!(volts.len(), 1);
        assert!((point_value(&volts[0]) - 1.234).abs() < 1e-9);
        assert_eq!(attr_str(&volts[0], "label").as_deref(), Some("VCCIN"));
    }

    #[test]
    fn test_collect_from_missing_root() {
        let missing = std::env::temp_dir().join("rne-hwmon-does-not-exist-never");
        let mut batch = MetricBatch::new("test".into());
        collect_from(&missing, &mut batch);
        let req = batch.build_request();
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }

    #[test]
    fn test_collect_from_sensorless_chip() {
        // A chip dir with only a `name` file produces no metrics.
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("rne-hwmon-empty-{pid}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("hwmon2")).unwrap();
        let mut f = std::fs::File::create(root.join("hwmon2/name")).unwrap();
        f.write_all(b"nct6775\n").unwrap();

        let mut batch = MetricBatch::new("test".into());
        collect_from(&root, &mut batch);
        let req = batch.build_request();
        drop_tree(&root);
        assert_eq!(req.resource_metrics[0].scope_metrics[0].metrics.len(), 0);
    }
}
