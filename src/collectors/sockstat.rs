use crate::metrics::MetricBatch;

/// Collect socket statistics from /proc/net/sockstat and /proc/net/sockstat6.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    let mut writer = batch.start_points(10);
    super::read_proc_with("/proc/net/sockstat", |content| {
        parse_sockstat_into(content, &mut writer);
    });
    super::read_proc_with("/proc/net/sockstat6", |content6| {
        parse_sockstat_into(content6, &mut writer);
    });
    batch.finish_gauge(
        "system.network.sockets",
        "Socket counts by protocol and state",
        "{sockets}",
        writer,
    );
}

#[cfg(test)]
fn parse_sockstat(content: &str) -> std::collections::HashMap<String, u64> {
    let mut map = std::collections::HashMap::new();
    for line in content.lines() {
        let line = line.trim();
        let Some((prefix, rest)) = line.split_once(':') else {
            continue;
        };
        let prefix = prefix.trim().to_lowercase();
        let mut parts = rest.split_ascii_whitespace();
        while let (Some(key), Some(val)) = (parts.next(), parts.next()) {
            if let Ok(v) = val.parse::<u64>() {
                map.insert(format!("{prefix}.{}", key.to_lowercase()), v);
            }
        }
    }
    map
}

#[optimize(speed)]
fn parse_sockstat_into(content: &str, writer: &mut crate::metrics::PointWriter) {
    for line in content.lines() {
        let line = line.trim();
        let Some((prefix, rest)) = line.split_once(':') else {
            continue;
        };
        let prefix = prefix.trim();
        let mut parts = rest.split_ascii_whitespace();

        if prefix.eq_ignore_ascii_case("sockets") {
            while let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                if k.eq_ignore_ascii_case("used")
                    && let Ok(val) = v.parse::<u64>()
                {
                    writer.push(val as f64, &[("protocol", "all"), ("state", "used")]);
                }
            }
        } else if prefix.eq_ignore_ascii_case("tcp") {
            while let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                let state = if k.eq_ignore_ascii_case("inuse") {
                    "inuse"
                } else if k.eq_ignore_ascii_case("orphan") {
                    "orphan"
                } else if k.eq_ignore_ascii_case("tw") {
                    "tw"
                } else if k.eq_ignore_ascii_case("alloc") {
                    "alloc"
                } else if k.eq_ignore_ascii_case("mem") {
                    "mem"
                } else {
                    continue;
                };
                if let Ok(val) = v.parse::<u64>() {
                    writer.push(val as f64, &[("protocol", "tcp"), ("state", state)]);
                }
            }
        } else if prefix.eq_ignore_ascii_case("udp") {
            while let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                let state = if k.eq_ignore_ascii_case("inuse") {
                    "inuse"
                } else if k.eq_ignore_ascii_case("mem") {
                    "mem"
                } else {
                    continue;
                };
                if let Ok(val) = v.parse::<u64>() {
                    writer.push(val as f64, &[("protocol", "udp"), ("state", state)]);
                }
            }
        } else if prefix.eq_ignore_ascii_case("tcp6") {
            while let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                if k.eq_ignore_ascii_case("inuse")
                    && let Ok(val) = v.parse::<u64>()
                {
                    writer.push(val as f64, &[("protocol", "tcp6"), ("state", "inuse")]);
                }
            }
        } else if prefix.eq_ignore_ascii_case("udp6") {
            while let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                if k.eq_ignore_ascii_case("inuse")
                    && let Ok(val) = v.parse::<u64>()
                {
                    writer.push(val as f64, &[("protocol", "udp6"), ("state", "inuse")]);
                }
            }
        }
    }
}

#[cfg(test)]
fn collect_from(sockstat_content: &str, sockstat6_content: &str, batch: &mut MetricBatch) {
    let mut writer = batch.start_points(10);
    parse_sockstat_into(sockstat_content, &mut writer);
    parse_sockstat_into(sockstat6_content, &mut writer);
    batch.finish_gauge(
        "system.network.sockets",
        "Socket counts by protocol and state",
        "{sockets}",
        writer,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    const FIXTURE_SOCKSTAT: &str = "\
sockets: used 294
TCP: inuse 45 orphan 0 tw 12 alloc 50 mem 1234
UDP: inuse 6 mem 3
UDPLITE: inuse 0
RAW: inuse 0
FRAG: inuse 0 memory 0
";

    const FIXTURE_SOCKSTAT6: &str = "\
TCP6: inuse 10
UDP6: inuse 3
UDPLITE6: inuse 0
RAW6: inuse 0
FRAG6: inuse 0 memory 0
";

    #[test]
    fn test_parse_sockstat() {
        let map = parse_sockstat(FIXTURE_SOCKSTAT);
        assert_eq!(map.get("sockets.used"), Some(&294));
        assert_eq!(map.get("tcp.inuse"), Some(&45));
        assert_eq!(map.get("tcp.orphan"), Some(&0));
        assert_eq!(map.get("tcp.tw"), Some(&12));
        assert_eq!(map.get("tcp.alloc"), Some(&50));
        assert_eq!(map.get("tcp.mem"), Some(&1234));
        assert_eq!(map.get("udp.inuse"), Some(&6));
        assert_eq!(map.get("udp.mem"), Some(&3));
        // UDPLITE, RAW, FRAG are parsed but not emitted
        assert_eq!(map.get("udplite.inuse"), Some(&0));
    }

    #[test]
    fn test_collect_sockstat() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE_SOCKSTAT, FIXTURE_SOCKSTAT6, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 1); // system.network.sockets

        let m = &metrics[0];
        assert_eq!(m.name, "system.network.sockets");

        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Gauge(gauge)) =
            &m.data
        {
            // sockets.used + tcp(5) + udp(2) + tcp6(1) + udp6(1) = 10
            assert_eq!(gauge.data_points.len(), 10);
        } else {
            panic!("expected Gauge");
        }
    }

    #[test]
    fn test_collect_sockstat_empty() {
        let mut batch = MetricBatch::new("test".into());
        collect_from("", "", &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert!(metrics.is_empty());
    }
}
