use crate::metrics::{DataPoint, MetricBatch};
use std::collections::HashMap;

/// Collect socket statistics from /proc/net/sockstat and /proc/net/sockstat6.
pub fn collect(batch: &mut MetricBatch) {
    let content = super::read_proc("/proc/net/sockstat");
    let content6 = super::read_proc("/proc/net/sockstat6");
    collect_from(&content, &content6, batch);
}

/// Parse /proc/net/sockstat content into a flat key-value map.
///
/// Each line is "PREFIX: key1 val1 key2 val2 ...". Keys are stored as
/// "PREFIX.key" so TCP inuse becomes "TCP.inuse", etc.
fn parse_sockstat(content: &str) -> HashMap<String, u64> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (prefix, rest) = match line.split_once(':') {
            Some(p) => p,
            None => continue,
        };
        let prefix = prefix.trim().to_lowercase();
        let mut parts = rest.split_ascii_whitespace().peekable();
        while let (Some(key), Some(val)) = (parts.next(), parts.next()) {
            let full_key = format!("{}.{}", prefix, key.to_lowercase());
            if let Ok(v) = val.parse::<u64>() {
                map.insert(full_key, v);
            }
        }
    }
    map
}

fn collect_from(sockstat_content: &str, sockstat6_content: &str, batch: &mut MetricBatch) {
    let mut map = parse_sockstat(sockstat_content);
    // Merge sockstat6 entries (TCP6, UDP6)
    for (k, v) in parse_sockstat(sockstat6_content) {
        map.insert(k, v);
    }

    let mut points: Vec<DataPoint> = Vec::new();

    // sockets_used
    if let Some(used) = map.get("sockets.used") {
        points.push(DataPoint {
            value: *used as f64,
            attrs: vec![("protocol", "all".into()), ("state", "used".into())],
        });
    }

    // TCP metrics
    if let Some(inuse) = map.get("tcp.inuse") {
        points.push(DataPoint {
            value: *inuse as f64,
            attrs: vec![("protocol", "tcp".into()), ("state", "inuse".into())],
        });
    }
    if let Some(orphan) = map.get("tcp.orphan") {
        points.push(DataPoint {
            value: *orphan as f64,
            attrs: vec![("protocol", "tcp".into()), ("state", "orphan".into())],
        });
    }
    if let Some(tw) = map.get("tcp.tw") {
        points.push(DataPoint {
            value: *tw as f64,
            attrs: vec![("protocol", "tcp".into()), ("state", "tw".into())],
        });
    }
    if let Some(alloc) = map.get("tcp.alloc") {
        points.push(DataPoint {
            value: *alloc as f64,
            attrs: vec![("protocol", "tcp".into()), ("state", "alloc".into())],
        });
    }
    if let Some(mem) = map.get("tcp.mem") {
        points.push(DataPoint {
            value: *mem as f64,
            attrs: vec![("protocol", "tcp".into()), ("state", "mem".into())],
        });
    }

    // UDP metrics
    if let Some(inuse) = map.get("udp.inuse") {
        points.push(DataPoint {
            value: *inuse as f64,
            attrs: vec![("protocol", "udp".into()), ("state", "inuse".into())],
        });
    }
    if let Some(mem) = map.get("udp.mem") {
        points.push(DataPoint {
            value: *mem as f64,
            attrs: vec![("protocol", "udp".into()), ("state", "mem".into())],
        });
    }

    // TCP6
    if let Some(inuse) = map.get("tcp6.inuse") {
        points.push(DataPoint {
            value: *inuse as f64,
            attrs: vec![("protocol", "tcp6".into()), ("state", "inuse".into())],
        });
    }

    // UDP6
    if let Some(inuse) = map.get("udp6.inuse") {
        points.push(DataPoint {
            value: *inuse as f64,
            attrs: vec![("protocol", "udp6".into()), ("state", "inuse".into())],
        });
    }

    if !points.is_empty() {
        batch.add_gauge(
            "system.network.sockets",
            "Socket counts by protocol and state",
            "{sockets}",
            &points,
        );
    }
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
