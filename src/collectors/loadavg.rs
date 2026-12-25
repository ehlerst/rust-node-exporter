use crate::metrics::MetricBatch;

/// Collect load average metrics from /proc/loadavg.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    super::read_proc_with("/proc/loadavg", |content| collect_from(content, batch));
}

#[optimize(speed)]
fn collect_from(content: &str, batch: &mut MetricBatch) {
    let mut fields = content.split_ascii_whitespace();
    let (Some(f0), Some(f1), Some(f2)) = (fields.next(), fields.next(), fields.next()) else {
        return;
    };

    let load1 = f0.parse::<f64>().unwrap_or(0.0);
    let load5 = f1.parse::<f64>().unwrap_or(0.0);
    let load15 = f2.parse::<f64>().unwrap_or(0.0);

    // Running + total threads info (optional, 4th field contains "running/total")
    let (running, total) = match fields.next().and_then(|s| s.split_once('/')) {
        Some((r, t)) => (
            r.parse::<f64>().unwrap_or(0.0),
            t.parse::<f64>().unwrap_or(0.0),
        ),
        None => (0.0, 0.0),
    };

    batch.add_gauge_one(
        "system.cpu.load_average.1m",
        "1-minute load average",
        "1",
        load1,
    );
    batch.add_gauge_one(
        "system.cpu.load_average.5m",
        "5-minute load average",
        "1",
        load5,
    );
    batch.add_gauge_one(
        "system.cpu.load_average.15m",
        "15-minute load average",
        "1",
        load15,
    );

    if total > 0.0 {
        batch.add_gauge_one(
            "system.cpu.threads_running",
            "Currently running threads",
            "{threads}",
            running,
        );
        batch.add_gauge_one(
            "system.cpu.threads_total",
            "Total threads",
            "{threads}",
            total,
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
