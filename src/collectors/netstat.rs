use crate::metrics::{DataPoint, MetricBatch};
use std::collections::HashMap;

/// Collect network statistics from /proc/net/snmp.
///
/// Parses paired header/value lines for Tcp and Udp. The first occurrence
/// of a protocol prefix provides field names; the second provides values.
pub fn collect(batch: &mut MetricBatch) {
    let content = super::read_proc("/proc/net/snmp");
    collect_from(&content, batch);
}

/// Parse /proc/net/snmp into a map keyed by "Protocol.FieldName".
///
/// The file contains alternating header/value lines for each protocol:
///   Tcp: Field1 Field2 ...
///   Tcp: val1 val2 ...
/// The first occurrence per protocol is treated as the header; the second
/// as the values.
fn parse_snmp(content: &str) -> HashMap<String, u64> {
    let mut map = HashMap::new();
    // Track seen headers: protocol -> Vec<field_name>
    let mut headers: HashMap<String, Vec<String>> = HashMap::new();

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (prefix, rest) = match line.split_once(':') {
            Some(p) => p,
            None => continue,
        };
        let prefix = prefix.trim();
        // We only care about Tcp and Udp
        if prefix != "Tcp" && prefix != "Udp" {
            continue;
        }
        let fields: Vec<&str> = rest.split_ascii_whitespace().collect();

        if let Some(hdr) = headers.get(prefix) {
            // Value line — pair with stored header
            for (i, val_str) in fields.iter().enumerate() {
                if let Some(field_name) = hdr.get(i)
                    && let Ok(v) = val_str.parse::<i64>()
                {
                    // Some fields like MaxConn may be -1 (unlimited); clamp to 0
                    let v = if v < 0 { 0 } else { v as u64 };
                    map.insert(format!("{}.{}", prefix, field_name), v);
                }
            }
        } else {
            // Header line — store field names
            let hdr: Vec<String> = fields.iter().map(|s| s.to_string()).collect();
            headers.insert(prefix.to_string(), hdr);
        }
    }
    map
}

fn collect_from(content: &str, batch: &mut MetricBatch) {
    let map = parse_snmp(content);

    let tcp_fields: &[(&str, &str)] = &[
        ("ActiveOpens", "active_opens"),
        ("PassiveOpens", "passive_opens"),
        ("AttemptFails", "attempt_fails"),
        ("EstabResets", "estab_resets"),
        ("CurrEstab", "curr_estab"),
        ("InSegs", "in_segs"),
        ("OutSegs", "out_segs"),
        ("RetransSegs", "retrans_segs"),
        ("InErrs", "in_errs"),
        ("OutRsts", "out_rsts"),
    ];

    let udp_fields: &[(&str, &str)] = &[
        ("InDatagrams", "in_datagrams"),
        ("NoPorts", "no_ports"),
        ("InErrors", "in_errors"),
        ("OutDatagrams", "out_datagrams"),
    ];

    let mut tcp_points: Vec<DataPoint> = Vec::new();
    for (field, state) in tcp_fields {
        let key = format!("Tcp.{}", field);
        if let Some(val) = map.get(&key) {
            tcp_points.push(DataPoint {
                value: *val as f64,
                attrs: vec![("protocol", "tcp".into()), ("state", (*state).into())],
            });
        }
    }

    let mut udp_points: Vec<DataPoint> = Vec::new();
    for (field, state) in udp_fields {
        let key = format!("Udp.{}", field);
        if let Some(val) = map.get(&key) {
            udp_points.push(DataPoint {
                value: *val as f64,
                attrs: vec![("protocol", "udp".into()), ("state", (*state).into())],
            });
        }
    }

    if !tcp_points.is_empty() {
        batch.add_counter(
            "system.network.tcp",
            "TCP protocol statistics",
            "{packets}",
            &tcp_points,
        );
    }
    if !udp_points.is_empty() {
        batch.add_counter(
            "system.network.udp",
            "UDP protocol statistics",
            "{packets}",
            &udp_points,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MetricBatch;

    const FIXTURE: &str = "\
Ip: Forwarding DefaultTTL InReceives InHdrErrors InAddrErrors ForwDatagrams InUnknownProtos InDiscards InDelivers OutRequests OutDiscards OutNoRoutes ReasmTimeout ReasmReqds ReasmOKs ReasmFails FragOKs FragFails FragCreates
Ip: 2 64 12345 0 0 0 0 0 12340 12350 0 0 0 0 0 0 0 0 0
Icmp: InMsgs InErrors InCsumErrors InDestUnreachs InTimeExcds InParmProbs InSrcQuenchs InRedirects InEchos InEchoReps InTimestamps InTimestampReps InAddrMasks InAddrMaskReps OutMsgs OutErrors OutDestUnreachs OutTimeExcds OutParmProbs OutSrcQuenchs OutRedirects OutEchos OutEchoReps OutTimestamps OutTimestampReps OutAddrMasks OutAddrMaskReps
Icmp: 1234 0 0 10 0 0 0 0 500 500 0 0 0 0 1235 0 0 0 0 0 0 500 500 0 0 0 0
IcmpMsg: InType0 InType3 InType8 OutType0 OutType3 OutType8
IcmpMsg: 500 10 500 500 10 500
Tcp: RtoAlgorithm RtoMin RtoMax MaxConn ActiveOpens PassiveOpens AttemptFails EstabResets CurrEstab InSegs OutSegs RetransSegs InErrs OutRsts InCsumErrors
Tcp: 1 200 120000 -1 1234 567 89 12 34 123456 123457 67 5 10 0
Udp: InDatagrams NoPorts InErrors OutDatagrams RcvbufErrors SndbufErrors InCsumErrors IgnoredMulti
Udp: 12345 67 5 12346 0 0 0 0
UdpLite: InDatagrams NoPorts InErrors OutDatagrams RcvbufErrors SndbufErrors InCsumErrors IgnoredMulti
UdpLite: 0 0 0 0 0 0 0 0
";

    #[test]
    fn test_parse_snmp() {
        let map = parse_snmp(FIXTURE);
        assert_eq!(map.get("Tcp.ActiveOpens"), Some(&1234));
        assert_eq!(map.get("Tcp.PassiveOpens"), Some(&567));
        assert_eq!(map.get("Tcp.AttemptFails"), Some(&89));
        assert_eq!(map.get("Tcp.EstabResets"), Some(&12));
        assert_eq!(map.get("Tcp.CurrEstab"), Some(&34));
        assert_eq!(map.get("Tcp.InSegs"), Some(&123456));
        assert_eq!(map.get("Tcp.OutSegs"), Some(&123457));
        assert_eq!(map.get("Tcp.RetransSegs"), Some(&67));
        assert_eq!(map.get("Tcp.InErrs"), Some(&5));
        assert_eq!(map.get("Tcp.OutRsts"), Some(&10));
        // MaxConn is -1, should be clamped to 0
        assert_eq!(map.get("Tcp.MaxConn"), Some(&0));

        assert_eq!(map.get("Udp.InDatagrams"), Some(&12345));
        assert_eq!(map.get("Udp.NoPorts"), Some(&67));
        assert_eq!(map.get("Udp.InErrors"), Some(&5));
        assert_eq!(map.get("Udp.OutDatagrams"), Some(&12346));
    }

    #[test]
    fn test_collect_netstat() {
        let mut batch = MetricBatch::new("test".into());
        collect_from(FIXTURE, &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 2); // system.network.tcp, system.network.udp

        // Check TCP metric
        let tcp = metrics
            .iter()
            .find(|m| m.name == "system.network.tcp")
            .expect("network.tcp");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &tcp.data
        {
            assert_eq!(sum.data_points.len(), 10);
            // Find ActiveOpens
            let ao = sum
                .data_points
                .iter()
                .find(|dp| {
                    dp.attributes.iter().any(|a| {
                        a.key == "state"
                            && a.value.as_ref().is_some_and(|v| {
                                matches!(
                                    &v.value,
                                    Some(
                                        crate::proto::opentelemetry::proto::common::v1::any_value::Value::StringValue(s),
                                    ) if s == "active_opens"
                                )
                            })
                    })
                })
                .expect("active_opens");
            if let Some(
                crate::proto::opentelemetry::proto::metrics::v1::number_data_point::Value::AsDouble(
                    v,
                ),
            ) = ao.value
            {
                assert_eq!(v as u64, 1234);
            } else {
                panic!("expected double");
            }
        } else {
            panic!("expected Sum");
        }

        // Check UDP metric
        let udp = metrics
            .iter()
            .find(|m| m.name == "system.network.udp")
            .expect("network.udp");
        if let Some(crate::proto::opentelemetry::proto::metrics::v1::metric::Data::Sum(sum)) =
            &udp.data
        {
            assert_eq!(sum.data_points.len(), 4);
        } else {
            panic!("expected Sum");
        }
    }

    #[test]
    fn test_collect_netstat_empty() {
        let mut batch = MetricBatch::new("test".into());
        collect_from("", &mut batch);

        let req = batch.build_request();
        let metrics = &req.resource_metrics[0].scope_metrics[0].metrics;
        assert!(metrics.is_empty());
    }
}
