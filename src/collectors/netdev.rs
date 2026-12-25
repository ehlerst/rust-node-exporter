use crate::metrics::MetricBatch;

/// Collect network interface metrics from /proc/net/dev.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    super::read_proc_with("/proc/net/dev", |content| collect_from(content, batch));
}

#[optimize(speed)]
fn collect_from(content: &str, batch: &mut MetricBatch) {
    let mut io_writer = batch.start_points(16);
    let mut pkt_writer = batch.start_points(16);
    let mut err_writer = batch.start_points(16);
    let mut drop_writer = batch.start_points(16);

    for line in content.lines().skip(2) {
        let Some((name_part, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name_part.trim();
        if name.is_empty() {
            continue;
        }

        let mut fields = rest.split_ascii_whitespace();
        let Some(f0) = fields.next() else { continue };
        let Some(f1) = fields.next() else { continue };
        let Some(f2) = fields.next() else { continue };
        let Some(f3) = fields.next() else { continue };
        // Skip rx fields 4..=7
        let Some(f8) = fields.nth(4) else { continue };
        let Some(f9) = fields.next() else { continue };
        let Some(f10) = fields.next() else { continue };
        let Some(f11) = fields.next() else { continue };
        // Verify at least 16 fields total (fields 12..=15)
        if fields.nth(3).is_none() {
            continue;
        }

        let rx_bytes = f0.parse::<u64>().unwrap_or(0);
        let rx_packets = f1.parse::<u64>().unwrap_or(0);
        let rx_errs = f2.parse::<u64>().unwrap_or(0);
        let rx_drop = f3.parse::<u64>().unwrap_or(0);
        let tx_bytes = f8.parse::<u64>().unwrap_or(0);
        let tx_packets = f9.parse::<u64>().unwrap_or(0);
        let tx_errs = f10.parse::<u64>().unwrap_or(0);
        let tx_drop = f11.parse::<u64>().unwrap_or(0);

        io_writer.push(
            rx_bytes as f64,
            &[("device", name), ("direction", "receive")],
        );
        io_writer.push(
            tx_bytes as f64,
            &[("device", name), ("direction", "transmit")],
        );

        pkt_writer.push(
            rx_packets as f64,
            &[("device", name), ("direction", "receive")],
        );
        pkt_writer.push(
            tx_packets as f64,
            &[("device", name), ("direction", "transmit")],
        );

        err_writer.push(
            (rx_errs + tx_errs) as f64,
            &[("device", name), ("direction", "receive")],
        );
        err_writer.push(0.0, &[("device", name), ("direction", "transmit")]);

        drop_writer.push(
            rx_drop as f64,
            &[("device", name), ("direction", "receive")],
        );
        drop_writer.push(
            tx_drop as f64,
            &[("device", name), ("direction", "transmit")],
        );
    }

    batch.finish_counter("system.network.io", "Network I/O bytes", "By", io_writer);
    batch.finish_counter(
        "system.network.packets",
        "Network packets",
        "{packets}",
        pkt_writer,
    );
    batch.finish_counter(
        "system.network.errors",
        "Network errors",
        "{errors}",
        err_writer,
    );
    batch.finish_counter(
        "system.network.dropped",
        "Network dropped packets",
        "{packets}",
        drop_writer,
    );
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
