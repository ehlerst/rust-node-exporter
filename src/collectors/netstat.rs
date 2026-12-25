use crate::metrics::MetricBatch;

/// Collect network statistics from /proc/net/snmp.
///
/// Parses paired header/value lines for Tcp and Udp. The first occurrence
/// of a protocol prefix provides field names; the second provides values.
#[optimize(speed)]
pub fn collect(batch: &mut MetricBatch) {
    super::read_proc_with("/proc/net/snmp", |content| collect_from(content, batch));
}

#[cfg(test)]
fn parse_snmp(content: &str) -> std::collections::HashMap<String, u64> {
    let mut map = std::collections::HashMap::new();
    let mut tcp_hdr: Option<&str> = None;
    let mut udp_hdr: Option<&str> = None;

    for line in content.lines() {
        let line = line.trim();
        let Some((prefix, rest)) = line.split_once(':') else {
            continue;
        };
        let prefix = prefix.trim();
        let slot = match prefix {
            "Tcp" => &mut tcp_hdr,
            "Udp" => &mut udp_hdr,
            _ => continue,
        };
        if let Some(hdr) = *slot {
            for (field_name, val_str) in hdr
                .split_ascii_whitespace()
                .zip(rest.split_ascii_whitespace())
            {
                if let Ok(v) = val_str.parse::<i64>() {
                    let v = if v < 0 { 0 } else { v as u64 };
                    map.insert(format!("{prefix}.{field_name}"), v);
                }
            }
        } else {
            *slot = Some(rest);
        }
    }
    map
}

#[optimize(speed)]
fn collect_from(content: &str, batch: &mut MetricBatch) {
    let mut tcp_hdr: Option<&str> = None;
    let mut udp_hdr: Option<&str> = None;

    let mut tcp_writer = batch.start_points(10);
    let mut udp_writer = batch.start_points(4);

    for line in content.lines() {
        let line = line.trim();
        let Some((prefix, rest)) = line.split_once(':') else {
            continue;
        };
        match prefix.trim() {
            "Tcp" => {
                if let Some(hdr) = tcp_hdr {
                    for (field, val_str) in hdr
                        .split_ascii_whitespace()
                        .zip(rest.split_ascii_whitespace())
                    {
                        let state = match field {
                            "ActiveOpens" => "active_opens",
                            "PassiveOpens" => "passive_opens",
                            "AttemptFails" => "attempt_fails",
                            "EstabResets" => "estab_resets",
                            "CurrEstab" => "curr_estab",
                            "InSegs" => "in_segs",
                            "OutSegs" => "out_segs",
                            "RetransSegs" => "retrans_segs",
                            "InErrs" => "in_errs",
                            "OutRsts" => "out_rsts",
                            _ => continue,
                        };
                        if let Ok(v) = val_str.parse::<i64>() {
                            let v = if v < 0 { 0 } else { v as u64 };
                            tcp_writer.push(v as f64, &[("protocol", "tcp"), ("state", state)]);
                        }
                    }
                } else {
                    tcp_hdr = Some(rest);
                }
            }
            "Udp" => {
                if let Some(hdr) = udp_hdr {
                    for (field, val_str) in hdr
                        .split_ascii_whitespace()
                        .zip(rest.split_ascii_whitespace())
                    {
                        let state = match field {
                            "InDatagrams" => "in_datagrams",
                            "NoPorts" => "no_ports",
                            "InErrors" => "in_errors",
                            "OutDatagrams" => "out_datagrams",
                            _ => continue,
                        };
                        if let Ok(v) = val_str.parse::<i64>() {
                            let v = if v < 0 { 0 } else { v as u64 };
                            udp_writer.push(v as f64, &[("protocol", "udp"), ("state", state)]);
                        }
                    }
                } else {
                    udp_hdr = Some(rest);
                }
            }
            _ => {}
        }
    }

    batch.finish_counter(
        "system.network.tcp",
        "TCP protocol statistics",
        "{packets}",
        tcp_writer,
    );
    batch.finish_counter(
        "system.network.udp",
        "UDP protocol statistics",
        "{packets}",
        udp_writer,
    );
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
