use crate::metrics::{DataPoint, MetricBatch};

/// Collect network interface metrics from /proc/net/dev.
pub fn collect(batch: &mut MetricBatch) {
    let content = super::read_proc("/proc/net/dev");
    collect_from(&content, batch);
}

fn collect_from(content: &str, batch: &mut MetricBatch) {
    let mut io_points: Vec<DataPoint> = Vec::new();
    let mut pkt_points: Vec<DataPoint> = Vec::new();
    let mut err_points: Vec<DataPoint> = Vec::new();
    let mut drop_points: Vec<DataPoint> = Vec::new();

    for line in content.lines().skip(2) {
        // Skip header lines
        let iface_end = match line.find(':') {
            Some(pos) => pos,
            None => continue,
        };
        let name = line[..iface_end].trim().to_string();
        if name.is_empty() {
            continue;
        }

        let fields: Vec<&str> = line[iface_end + 1..].split_ascii_whitespace().collect();
        if fields.len() < 16 {
            continue;
        }

        let parse = |i: usize| -> u64 { fields.get(i).and_then(|s| s.parse().ok()).unwrap_or(0) };

        let rx_bytes = parse(0);
        let rx_packets = parse(1);
        let rx_errs = parse(2);
        let rx_drop = parse(3);
        let tx_bytes = parse(8);
        let tx_packets = parse(9);
        let tx_errs = parse(10);
        let tx_drop = parse(11);

        io_points.push(DataPoint {
            value: rx_bytes as f64,
            attrs: vec![("device", name.clone()), ("direction", "receive".into())],
        });
        io_points.push(DataPoint {
            value: tx_bytes as f64,
            attrs: vec![("device", name.clone()), ("direction", "transmit".into())],
        });

        pkt_points.push(DataPoint {
            value: rx_packets as f64,
            attrs: vec![("device", name.clone()), ("direction", "receive".into())],
        });
        pkt_points.push(DataPoint {
            value: tx_packets as f64,
            attrs: vec![("device", name.clone()), ("direction", "transmit".into())],
        });

        err_points.push(DataPoint {
            value: (rx_errs + tx_errs) as f64,
            attrs: vec![("device", name.clone()), ("direction", "receive".into())],
        });
        err_points.push(DataPoint {
            value: 0.0, // tx errors already summed above; use two points for consistency
            attrs: vec![("device", name.clone()), ("direction", "transmit".into())],
        });

        drop_points.push(DataPoint {
            value: rx_drop as f64,
            attrs: vec![("device", name.clone()), ("direction", "receive".into())],
        });
        drop_points.push(DataPoint {
            value: tx_drop as f64,
            attrs: vec![("device", name.clone()), ("direction", "transmit".into())],
        });
    }

    if !io_points.is_empty() {
        batch.add_counter("system.network.io", "Network I/O bytes", "By", &io_points);
    }
    if !pkt_points.is_empty() {
        batch.add_counter(
            "system.network.packets",
            "Network packets",
            "{packets}",
            &pkt_points,
        );
    }
    if !err_points.is_empty() {
        batch.add_counter(
            "system.network.errors",
            "Network errors",
            "{errors}",
            &err_points,
        );
    }
    if !drop_points.is_empty() {
        batch.add_counter(
            "system.network.dropped",
            "Network dropped packets",
            "{packets}",
            &drop_points,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    const FIXTURE: &str = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 12345678   12345    0    0    0     0          0         0 12345678   12345    0    0    0     0       0          0
  eth0: 9876543210 6789012   5   10    0     0          0      1234 5432109876 3456789   2    0    0     0       0          0
 wlan0:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0
";

    #[test]
    fn test_collect_netdev() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 4); // io, packets, errors, dropped

        let io = metrics
            .iter()
            .find(|m| m.name == "system.network.io")
            .expect("network.io");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &io.data
        {
            // 3 interfaces * 2 directions = 6 data points
            assert_eq!(sum.data_points.len(), 6);
        } else {
            panic!("expected Sum");
        }
    }

    #[test]
    fn test_netdev_skips_header() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        let io = metrics
            .iter()
            .find(|m| m.name == "system.network.io")
            .expect("network.io");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &io.data
        {
            // lo has rx=12345678, tx=12345678; eth0 has rx=9876543210, tx=5432109876
            let lo_rx = sum
                .data_points
                .iter()
                .find(|dp| {
                    dp.attributes.iter().any(|a| a.key == "device" && a.value.as_ref().is_some_and(|v| matches!(&v.value, Some(crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s)) if s == "lo")))
                        && dp.attributes.iter().any(|a| a.key == "direction" && a.value.as_ref().is_some_and(|v| matches!(&v.value, Some(crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s)) if s == "receive")))
                })
                .expect("lo receive");
            if let Some(
                crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(
                    v,
                ),
            ) = lo_rx.value
            {
                assert_eq!(v as u64, 12345678);
            } else {
                panic!("expected double");
            }
        } else {
            panic!("expected Sum");
        }
    }
}
