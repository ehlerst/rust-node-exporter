use crate::metrics::{DataPoint, MetricBatch};

/// Collect load average metrics from /proc/loadavg.
pub fn collect(batch: &mut MetricBatch) {
    let content = super::read_proc("/proc/loadavg");
    collect_from(&content, batch);
}

fn collect_from(content: &str, batch: &mut MetricBatch) {
    let fields: Vec<&str> = content.split_ascii_whitespace().collect();
    if fields.len() < 3 {
        return;
    }

    let load1 = fields[0].parse::<f64>().unwrap_or(0.0);
    let load5 = fields[1].parse::<f64>().unwrap_or(0.0);
    let load15 = fields[2].parse::<f64>().unwrap_or(0.0);

    // Running + total threads info (optional, fields 3 contains "running/total")
    let (running, total) = if fields.len() >= 4 {
        let parts: Vec<&str> = fields[3].split('/').collect();
        let running = parts[0].parse::<f64>().unwrap_or(0.0);
        let total = parts[1].parse::<f64>().unwrap_or(0.0);
        (running, total)
    } else {
        (0.0, 0.0)
    };

    batch.add_gauge(
        "system.cpu.load_average.1m",
        "1-minute load average",
        "1",
        &[DataPoint {
            value: load1,
            attrs: vec![],
        }],
    );
    batch.add_gauge(
        "system.cpu.load_average.5m",
        "5-minute load average",
        "1",
        &[DataPoint {
            value: load5,
            attrs: vec![],
        }],
    );
    batch.add_gauge(
        "system.cpu.load_average.15m",
        "15-minute load average",
        "1",
        &[DataPoint {
            value: load15,
            attrs: vec![],
        }],
    );

    if total > 0.0 {
        batch.add_gauge(
            "system.cpu.threads_running",
            "Currently running threads",
            "{threads}",
            &[DataPoint {
                value: running,
                attrs: vec![],
            }],
        );
        batch.add_gauge(
            "system.cpu.threads_total",
            "Total threads",
            "{threads}",
            &[DataPoint {
                value: total,
                attrs: vec![],
            }],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    const FIXTURE: &str = "0.12 0.23 0.34 2/456 12345\n";

    #[test]
    fn test_parse_loadavg() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 5); // 3 load averages + running + total

        let load1 = metrics
            .iter()
            .find(|m| m.name == "system.cpu.load_average.1m")
            .expect("load1");
        assert_eq!(load1.description, "1-minute load average");
    }

    #[test]
    fn test_parse_loadavg_short() {
        let mut batch = MetricBatch::new("test".into());
        collect_from("0.12 0.23 0.34", &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 3); // only 3 load averages
    }
}
