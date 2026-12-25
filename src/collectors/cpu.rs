use crate::metrics::MetricBatch;
use std::collections::HashMap;

/// Per-CPU-mode counter values from /proc/stat.
#[derive(Debug, Clone, Copy, Default)]
struct CpuTimes {
    user: u64,
    nice: u64,
    system: u64,
    idle: u64,
    iowait: u64,
    irq: u64,
    softirq: u64,
    steal: u64,
}

impl CpuTimes {
    fn total(&self) -> u64 {
        self.user
            + self.nice
            + self.system
            + self.idle
            + self.iowait
            + self.irq
            + self.softirq
            + self.steal
    }
}

/// Stateful CPU collector that computes utilization from deltas between scrapes.
pub struct CpuCollector {
    prev: HashMap<String, CpuTimes>,
    user_hz: f64,
}

impl Default for CpuCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuCollector {
    #[optimize(size)]
    pub fn new() -> Self {
        let raw = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let user_hz = if raw > 0 { raw as f64 } else { 100.0 };
        Self {
            prev: HashMap::new(),
            user_hz,
        }
    }

    /// Collect CPU metrics from /proc/stat and /proc/cpuinfo.
    #[optimize(speed)]
    pub fn collect(&mut self, batch: &mut MetricBatch) {
        super::read_proc_with("/proc/stat", |content| {
            self.collect_from_with_hz(content, self.user_hz, batch);
        });
        self.collect_cpu_count(batch);
    }

    #[allow(dead_code)]
    fn collect_from(&mut self, content: &str, batch: &mut MetricBatch) {
        self.collect_from_with_hz(content, self.user_hz, batch);
    }

    #[optimize(speed)]
    fn collect_from_with_hz(&mut self, content: &str, user_hz: f64, batch: &mut MetricBatch) {
        let inv_hz = 1.0 / user_hz;
        let est_cpus = self.prev.len().max(4);
        let mut time_writer = batch.start_points(est_cpus * 8);
        let mut util_writer = batch.start_points(est_cpus);

        let mut ctx_switches = 0u64;
        let mut interrupts = 0u64;
        let mut processes = 0u64;
        let mut procs_running = 0u64;
        let mut procs_blocked = 0u64;

        for line in content.lines() {
            let mut fields = line.split_ascii_whitespace();
            let Some(key) = fields.next() else {
                continue;
            };
            if key.starts_with("cpu") {
                let Some(user) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let Some(nice) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let Some(system) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let Some(idle) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let Some(iowait) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let Some(irq) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let Some(softirq) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let steal = fields
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);

                let times = CpuTimes {
                    user,
                    nice,
                    system,
                    idle,
                    iowait,
                    irq,
                    softirq,
                    steal,
                };

                for (state, value) in [
                    ("user", times.user),
                    ("nice", times.nice),
                    ("system", times.system),
                    ("idle", times.idle),
                    ("iowait", times.iowait),
                    ("irq", times.irq),
                    ("softirq", times.softirq),
                    ("steal", times.steal),
                ] {
                    time_writer.push(value as f64 * inv_hz, &[("cpu", key), ("state", state)]);
                }

                let util = if let Some(prev) = self.prev.get_mut(key) {
                    let delta_total = times.total().saturating_sub(prev.total()) as f64;
                    let delta_idle = times.idle.saturating_sub(prev.idle) as f64;
                    *prev = times;
                    if delta_total > 0.0 {
                        (delta_total - delta_idle) / delta_total
                    } else {
                        0.0
                    }
                } else {
                    self.prev.insert(key.to_owned(), times);
                    0.0
                };
                util_writer.push(util, &[("cpu", key)]);
            } else {
                match key {
                    "ctxt" => {
                        ctx_switches = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    }
                    "intr" => {
                        interrupts = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    }
                    "processes" => {
                        processes = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    }
                    "procs_running" => {
                        procs_running = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    }
                    "procs_blocked" => {
                        procs_blocked = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    }
                    _ => {}
                }
            }
        }

        batch.finish_counter("system.cpu.time", "CPU time in each mode", "s", time_writer);
        batch.finish_gauge(
            "system.cpu.utilization",
            "CPU utilization (fraction 0-1)",
            "1",
            util_writer,
        );

        // Misc system stats
        batch.add_counter_one(
            "system.cpu.context_switches",
            "Context switches",
            "{switches}",
            ctx_switches as f64,
        );
        batch.add_counter_one(
            "system.cpu.interrupts",
            "Interrupts serviced",
            "{interrupts}",
            interrupts as f64,
        );
        batch.add_counter_one(
            "system.cpu.processes",
            "Processes created",
            "{processes}",
            processes as f64,
        );
        batch.add_gauge_one(
            "system.cpu.processes_running",
            "Currently runnable processes",
            "{processes}",
            procs_running as f64,
        );
        batch.add_gauge_one(
            "system.cpu.processes_blocked",
            "Currently blocked processes",
            "{processes}",
            procs_blocked as f64,
        );
    }

    #[optimize(speed)]
    fn collect_cpu_count(&self, batch: &mut MetricBatch) {
        let (physical, logical) = super::read_proc_with("/proc/cpuinfo", count_cpus);

        batch.add_gauge_one(
            "system.cpu.physical.count",
            "Physical CPU cores",
            "{cpu}",
            physical as f64,
        );
        batch.add_gauge_one(
            "system.cpu.logical.count",
            "Logical CPUs",
            "{cpu}",
            logical as f64,
        );
    }
}

/// Parse /proc/stat into per-CPU CpuTimes.
#[cfg(test)]
fn parse_cpu_times(content: &str) -> HashMap<String, CpuTimes> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(key) = fields.next() else {
            continue;
        };
        if !key.starts_with("cpu") {
            continue;
        }
        let Some(user) = fields.next().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Some(nice) = fields.next().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Some(system) = fields.next().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Some(idle) = fields.next().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Some(iowait) = fields.next().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Some(irq) = fields.next().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Some(softirq) = fields.next().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let steal = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        map.insert(
            key.to_owned(),
            CpuTimes {
                user,
                nice,
                system,
                idle,
                iowait,
                irq,
                softirq,
                steal,
            },
        );
    }
    map
}

/// Parse a single u64 field from /proc/stat (e.g. "ctxt 12345").
#[cfg(test)]
fn parse_field(content: &str, key: &str) -> u64 {
    for line in content.lines() {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() == Some(key) {
            return fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
    }
    0
}

/// Count physical and logical CPUs from /proc/cpuinfo.
#[optimize(speed)]
fn count_cpus(content: &str) -> (u64, u64) {
    let mut logical = 0u64;
    let mut seen_sockets: [u64; 16] = [0; 16];
    let mut seen_len = 0usize;
    let mut extra_sockets: Vec<u64> = Vec::new();
    let mut cores_per_socket = 0u64;

    for line in content.lines() {
        if line.starts_with("processor") {
            logical += 1;
        } else if line.starts_with("physical id")
            && let Some((_, val)) = line.split_once(':')
            && let Ok(id) = val.trim().parse::<u64>()
        {
            let exists = seen_sockets[..seen_len].contains(&id) || extra_sockets.contains(&id);
            if !exists {
                if seen_len < seen_sockets.len() {
                    seen_sockets[seen_len] = id;
                    seen_len += 1;
                } else {
                    extra_sockets.push(id);
                }
            }
        } else if line.starts_with("cpu cores")
            && cores_per_socket == 0
            && let Some((_, val)) = line.split_once(':')
        {
            cores_per_socket = val.trim().parse().unwrap_or(0);
        }
    }

    let socket_count = (seen_len + extra_sockets.len()).max(1) as u64;
    let physical = if cores_per_socket > 0 {
        cores_per_socket * socket_count
    } else {
        socket_count
    };

    (physical, logical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    const FIXTURE_STAT: &str = "\
cpu  4705 0 3421 12045678 890 0 234 0 0 0
cpu0 234 0 167 6023456 45 0 12 0 0 0
cpu1 345 0 189 6021345 56 0 15 0 0 0
intr 1234567890 12 34 56
ctxt 2345678901
btime 1700000000
processes 123456
procs_running 2
procs_blocked 0
softirq 987654321 1 2 3
";

    const FIXTURE_CPUINFO: &str = "\
processor	: 0
vendor_id	: GenuineIntel
cpu family	: 6
model		: 142
physical id	: 0
siblings	: 8
core id		: 0
cpu cores	: 4

processor	: 1
vendor_id	: GenuineIntel
cpu family	: 6
model		: 142
physical id	: 0
siblings	: 8
core id		: 1
cpu cores	: 4

processor	: 2
vendor_id	: GenuineIntel
cpu family	: 6
model		: 142
physical id	: 1
siblings	: 8
core id		: 0
cpu cores	: 4
";

    #[test]
    fn test_parse_cpu_times() {
        let map = parse_cpu_times(FIXTURE_STAT);
        assert_eq!(map.len(), 3); // cpu, cpu0, cpu1

        let total = &map["cpu"];
        assert_eq!(total.user, 4705);
        assert_eq!(total.system, 3421);
        assert_eq!(total.idle, 12045678);
        assert_eq!(total.iowait, 890);

        let cpu0 = &map["cpu0"];
        assert_eq!(cpu0.user, 234);
    }

    #[test]
    fn test_parse_field() {
        assert_eq!(parse_field(FIXTURE_STAT, "ctxt"), 2345678901);
        assert_eq!(parse_field(FIXTURE_STAT, "processes"), 123456);
        assert_eq!(parse_field(FIXTURE_STAT, "procs_running"), 2);
        assert_eq!(parse_field(FIXTURE_STAT, "nonexistent"), 0);
    }

    #[test]
    fn test_count_cpus() {
        let (physical, logical) = count_cpus(FIXTURE_CPUINFO);
        assert_eq!(logical, 3); // 3 processor entries
        assert_eq!(physical, 8); // 2 physical IDs * 4 cores each
    }

    #[test]
    fn test_collect_cpu_from_fixture() {
        let mut cpu = CpuCollector::new();
        let mut batch = MetricBatch::new("test".into());
        let user_hz = 100.0;

        cpu.collect_from_with_hz(FIXTURE_STAT, user_hz, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        // Should have: cpu.time, cpu.utilization, context_switches, interrupts, processes, procs_running, procs_blocked
        assert!(metrics.len() >= 5);

        // Check cpu.time exists and has data points
        let time_metric = metrics
            .iter()
            .find(|m| m.name == "system.cpu.time")
            .expect("cpu.time metric");
        // 3 CPUs * 8 modes = 24 data points
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &time_metric.data
        {
            assert_eq!(sum.data_points.len(), 24);

            // Verify exact seconds conversion: aggregate cpu.user = 4705 jiffies / 100 = 47.05 s
            let cpu_user = sum
                .data_points
                .iter()
                .find(|dp| {
                    dp.attributes.iter().any(|a| a.key == "cpu" && a.value.as_ref().is_some_and(|v| matches!(&v.value, Some(crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s)) if s == "cpu")))
                        && dp.attributes.iter().any(|a| a.key == "state" && a.value.as_ref().is_some_and(|v| matches!(&v.value, Some(crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s)) if s == "user")))
                })
                .expect("cpu user time point");
            if let Some(
                crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(
                    v,
                ),
            ) = cpu_user.value
            {
                assert!((v - 47.05).abs() < 0.001, "expected 47.05 s, got {}", v);
            } else {
                panic!("expected AsDouble");
            }

            // Verify cpu0.idle = 6023456 jiffies / 100 = 60234.56 s
            let cpu0_idle = sum
                .data_points
                .iter()
                .find(|dp| {
                    dp.attributes.iter().any(|a| a.key == "cpu" && a.value.as_ref().is_some_and(|v| matches!(&v.value, Some(crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s)) if s == "cpu0")))
                        && dp.attributes.iter().any(|a| a.key == "state" && a.value.as_ref().is_some_and(|v| matches!(&v.value, Some(crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s)) if s == "idle")))
                })
                .expect("cpu0 idle time point");
            if let Some(
                crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(
                    v,
                ),
            ) = cpu0_idle.value
            {
                assert!(
                    (v - 60234.56).abs() < 0.01,
                    "expected 60234.56 s, got {}",
                    v
                );
            } else {
                panic!("expected AsDouble");
            }
        } else {
            panic!("expected Sum");
        }

        // Check context_switches
        let ctxt_metric = metrics
            .iter()
            .find(|m| m.name == "system.cpu.context_switches")
            .expect("context_switches metric");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &ctxt_metric.data
        {
            assert_eq!(sum.data_points.len(), 1);
        } else {
            panic!("expected Sum");
        }
    }

    #[test]
    fn test_collect_cpu_utilization_delta() {
        let mut cpu = CpuCollector::new();
        let mut batch = MetricBatch::new("test".into());
        let user_hz = 100.0;

        // First scrape
        cpu.collect_from_with_hz(FIXTURE_STAT, user_hz, &mut batch);
        let req1 = batch.build_request();
        let util1 = find_utilization(&req1);
        // First scrape: utilization should be 0 (no delta available)
        for v in util1 {
            assert!((v - 0.0).abs() < f64::EPSILON);
        }

        // Second scrape — simulate CPU activity by increasing non-idle time
        let fixture2 = "\
cpu  4805 0 3521 12045700 895 0 240 0 0 0
cpu0 334 0 167 6023460 45 0 12 0 0 0
cpu1 345 0 189 6021350 56 0 15 0 0 0
ctxt 2345678902
processes 123457
procs_running 1
procs_blocked 0
";
        cpu.collect_from_with_hz(fixture2, user_hz, &mut batch);
        let req2 = batch.build_request();
        let util2 = find_utilization(&req2);

        // Utilization is a ratio of deltas and is unaffected by USER_HZ division.
        // cpu total delta: (4805+3521+12045700+895+240) - (4705+3421+12045678+890+234) = 233
        // cpu idle delta: 12045700 - 12045678 = 22
        // utilization = (233-22)/233 ≈ 0.905579...
        assert!(
            util2.iter().any(|&v| v > 0.0),
            "expected some non-zero utilization"
        );

        // Verify specific utilization values
        let total_util = util2
            .iter()
            .find(|v| (**v - 0.905579).abs() < 0.01)
            .expect("expected ~0.906 utilization for cpu total");
        assert!((total_util - 0.905579).abs() < 0.01);
    }

    fn find_utilization(
        req: &crate::proto::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest,
    ) -> Vec<f64> {
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        if let Some(m) = metrics.iter().find(|m| m.name == "system.cpu.utilization")
            && let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Gauge(g)) =
                &m.data
        {
            return g
                .data_points
                .iter()
                .filter_map(|dp| {
                    if let Some(crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(v)) = dp.value {
                        Some(v)
                    } else {
                        None
                    }
                })
                .collect();
        }
        vec![]
    }
}
