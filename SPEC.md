# rust-node-exporter — Specification

A minimal, maximum-efficiency OTLP/gRPC-only Linux node exporter.  
No Prometheus HTTP server, no Prometheus text format, no HTTP scrape endpoint.

---

## 1. OTLP/gRPC Dependency Choice

### Options evaluated

| Approach | Crates | Binary size impact | Abstraction layers |
|---|---|---|---|
| **A. tonic + prost + vendored proto** | `tonic`, `prost`, `tonic-build` | Smallest possible | Zero — just generated protobuf types + tonic client stub |
| **B. opentelemetry-proto (gen-tonic) + tonic** | `opentelemetry-proto`, `tonic`, `prost` | Medium | Generated types + tonic client, but `collector::metrics` module gated behind `metrics` feature |
| **C. opentelemetry-otlp SDK** | `opentelemetry`, `opentelemetry_sdk`, `opentelemetry-otlp`, `http`, `axum`/`hyper`, … | Largest | 4+ layers (API → SDK → OTLP exporter → HTTP transport) |

### Decision: **Approach A — vendored proto files + `tonic-build`**

Rationale:
- `opentelemetry-proto` v0.33 gates the `collector::metrics::v1` module (which contains
  `ExportMetricsServiceRequest` and `MetricsServiceClient`) behind its `metrics` feature.
  That feature pulls in `opentelemetry` + `opentelemetry_sdk` — the exact SDK bloat we
  must avoid per project rules.
- By vendoring only the 4 proto files we need (`common.proto`, `resource.proto`,
  `metrics.proto`, `metrics_service.proto`) and generating code via `tonic-build` in
  `build.rs`, we get **exactly** the types and client stub we need with **zero** SDK
  dependency. No `opentelemetry`, no `opentelemetry_sdk`.
- Approach C (the full SDK) adds multiple layers we don't need. We only push metrics to
  a single gRPC endpoint; we don't need SDK-span-scope managers, baggage propagators,
  or pluggable exporters.

**Cargo.toml dependencies:**
```toml
[dependencies]
tokio = { version = "1", features = ["rt-multi-thread", "macros", "signal", "time"] }
tonic = { version = "0.14", features = ["transport"] }
prost = "0.14"
clap = { version = "4", features = ["derive"] }

[build-dependencies]
tonic-build = "0.14"
```

**Vendored proto files** (in `proto/opentelemetry/proto/`):
- `common/v1/common.proto` — `AnyValue`, `KeyValue`, `InstrumentationScope`
- `resource/v1/resource.proto` — `Resource`
- `metrics/v1/metrics.proto` — `ResourceMetrics`, `Metric`, `NumberDataPoint`, etc.
- `collector/metrics/v1/metrics_service.proto` — `ExportMetricsServiceRequest`, `MetricsService`

---

## 2. Reusable Typed MetricBatch Design

### Goals
- **Zero per-scrape `String` formatting allocations.** All metric names, descriptions, units,
  and attribute keys are `&'static str`.
- **Pre-allocated vectors.** Each collector allocates its batch once (or reuses a pooled batch)
  with known capacities, then fills typed data points directly into the protobuf structures.
- **No intermediate text format.** Data flows from `/proc` and `/sys` into prost-generated
  structs without string interpolation.

### Architecture

```
┌─────────────┐     ┌──────────────────┐     ┌────────────────────────────┐
│  Collector   │────▸│  MetricBatch      │────▸│  ExportMetricsServiceReq   │
│  (per-subsys)│     │  (typed, reusable)│     │  (prost-encoded gRPC body) │
└─────────────┘     └──────────────────┘     └────────────────────────────┘
```

#### `MetricBatch` struct (conceptual)
```rust
struct MetricBatch {
    resource_metrics: ResourceMetrics,           // pre-allocated
    scope_metrics: ScopeMetrics,                 // single instrumentation scope
    metrics: Vec<Metric>,                        // re-used, cleared each scrape
    // Per-metric-type accumulator arrays
    gauges: Vec<Gauge>,
    sums: Vec<Sum>,
    number_data_points: Vec<NumberDataPoint>,
    attributes: Vec<KeyValue>,                   // re-used attribute vecs
}
```

#### Allocation strategy
1. On first scrape, allocate with generous capacity (e.g. 256 metrics, 1024 data points).
2. On subsequent scrapes, **clear** vectors (`.clear()`) without deallocating.
3. If a scrape exceeds capacity, vectors grow naturally; they won't shrink.
4. All metric **names** (`cpu.utilization`, `system.memory.usage`, etc.) are `&'static str`.
5. All attribute **keys** (`cpu`, `state`, `device`, etc.) are `&'static str`.
6. Attribute **values** use the prost `AnyValue` enum (`IntValue(i64)`, `StringValue(String)`).
   Dynamic strings (device names, mount points) are the only allocations; these are
   unavoidable and typically small/short-lived.

---

## 3. CLI Flags

```
rust-node-exporter [OPTIONS]

OPTIONS:
  -e, --endpoint <URL>       OTLP/gRPC collector endpoint [default: http://localhost:4317]
  -i, --interval <SECS>      Collection interval in seconds [default: 30]
      --timeout <SECS>       Per-collection timeout in seconds [default: 10]
      --service-name <NAME>  service.name resource attribute [default: hostname]
      --collectors <LIST>    Comma-separated collector list [default: all]
                             Options: cpu, loadavg, uptime, meminfo, vmstat,
                                      netdev, diskstats, filesystem, hwmon,
                                      netstat, sockstat, kernel_stat, timex,
                                      pressure, filefd, entropy, cpufreq,
                                      thermal_zone, zfs
                             Opt-in only (not in 'all'): smart, process
      --smart-interval <SECS>
                             Seconds between smartctl invocations [default: 600]
      --process-names <PATTERNS>  Comma-separated wildcard patterns of
                             process names (comm) to monitor with the
                             opt-in process collector, e.g. systemd*,dockerd;
                             * matches any run of characters; empty = top N
                             by total RSS [default: (empty)]
      --process-top <N>      Number of process groups (by total RSS,
                             descending) to track when --process-names is
                             empty [default: 25]
      --exclude-devices <PATTERNS>  Comma-separated device name patterns to
                             exclude from diskstats (trailing * = prefix match)
                             [default: loop*]
      --exclude-mounts <PATTERNS>   Comma-separated wildcard patterns to
                             exclude from filesystem metrics. A mount is
                             skipped when its device or mountpoint matches;
                             * matches any run of characters at any position
                             (e.g. *loop* matches /dev/loop0, tmp* is a
                             prefix match, *.snap is a suffix match);
                             empty string disables filtering
                             [default: *loop*,*snap*,/run/user/*,/sys/*]
  -h, --help                 Print help
  -V, --version              Print version
```

Implementation: `clap` derive macros (`#[derive(Parser)]`).

---

## 4. OpenTelemetry System Semantic Convention Metric Names

All metrics follow [OTel system semantic conventions](https://github.com/open-telemetry/semantic-conventions/blob/main/docs/system/README.md)
where defined, with conservative fallbacks for Linux-specific metrics not yet standardized.

### CPU
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.cpu.utilization` | Gauge | 1 | `/proc/stat` | Per-core and aggregate; attribute `cpu="cpuN"` or `cpu="total"` |
| `system.cpu.time` | Sum (delta) | s | `/proc/stat` | Per-mode breakdown; attribute `state` ∈ {user,nice,system,idle,iowait,irq,softirq,steal} |
| `system.cpu.physical.count` | Gauge | {cpu} | `/proc/cpuinfo` | Total physical cores |
| `system.cpu.logical.count` | Gauge | {cpu} | `/proc/cpuinfo` | Total logical CPUs |

### Load Average
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.cpu.load_average.1m` | Gauge | 1 | `/proc/loadavg` | 1-minute load average |
| `system.cpu.load_average.5m` | Gauge | 1 | `/proc/loadavg` | 5-minute load average |
| `system.cpu.load_average.15m` | Gauge | 1 | `/proc/loadavg` | 15-minute load average |

### Uptime
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.uptime` | Gauge | s | `/proc/uptime` | System uptime in seconds |

### Memory (meminfo)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.memory.usage` | Gauge | By | `/proc/meminfo` | Used memory; attribute `state` ∈ {total,free,available,used,cached,buffers} |
| `system.memory.utilization` | Gauge | 1 | `/proc/meminfo` | Fraction of memory used (used/total) |
| `system.memory.swap.usage` | Gauge | By | `/proc/meminfo` | Swap usage; attribute `state` ∈ {total,free,used} |

### VMStat (paging / swapping)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.paging.operations` | Sum (delta) | {ops} | `/proc/vmstat` | Paging ops; attribute `direction` ∈ {in,out} |
| `system.paging.faults` | Sum (delta) | {faults} | `/proc/vmstat` | Page faults; attribute `type` ∈ {major,minor} |

### Network (net/dev)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.network.io` | Sum (delta) | By | `/proc/net/dev` | Bytes; attribute `device`, `direction` ∈ {transmit,receive} |
| `system.network.packets` | Sum (delta) | {packets} | `/proc/net/dev` | Packets; attribute `device`, `direction` |
| `system.network.errors` | Sum (delta) | {errors} | `/proc/net/dev` | Errors; attribute `device`, `direction` |
| `system.network.dropped` | Sum (delta) | {packets} | `/proc/net/dev` | Drops; attribute `device`, `direction` |

### Disk I/O (diskstats)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.disk.io` | Sum (delta) | By | `/proc/diskstats` | Bytes read/written; attribute `device`, `direction` |
| `system.disk.operations` | Sum (delta) | {ops} | `/proc/diskstats` | I/O ops; attribute `device`, `direction` |
| `system.disk.io_time` | Sum (delta) | ms | `/proc/diskstats` | Time spent on I/O; attribute `device` |
| `system.disk.pending_operations` | Gauge | {ops} | `/proc/diskstats` | In-flight I/O; attribute `device` |

### Network Sockets (sockstat / sockstat6)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.network.sockets` | Gauge | {sockets} | `/proc/net/sockstat`, `/proc/net/sockstat6` | Socket counts; attribute `protocol` ∈ {all,tcp,udp,tcp6,udp6}, `state` ∈ {used,inuse,orphan,tw,alloc,mem} |

### Network SNMP (netstat)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.network.tcp` | Sum (delta) | {packets} | `/proc/net/snmp` | TCP stats; attribute `protocol`=`tcp`, `state` ∈ {active_opens,passive_opens,attempt_fails,estab_resets,curr_estab,in_segs,out_segs,retrans_segs,in_errs,out_rsts} |
| `system.network.udp` | Sum (delta) | {packets} | `/proc/net/snmp` | UDP stats; attribute `protocol`=`udp`, `state` ∈ {in_datagrams,no_ports,in_errors,out_datagrams} |

### Clock / NTP (adjtimex)
| Metric | Type | Unit | Source | Notes |
|---|---|---|---|---|
| `system.clock.offset` | Gauge | s | `adjtimex(2)` | Time offset between local and reference clock |
| `system.clock.max_error` | Gauge | s | `adjtimex(2)` | Maximum clock error |
| `system.clock.estimated_error` | Gauge | s | `adjtimex(2)` | Estimated clock error |
| `system.clock.frequency_offset` | Gauge | ppm | `adjtimex(2)` | Clock frequency offset |
| `system.clock.status` | Gauge | 1 | `adjtimex(2)` | 1 if synchronized, 0 otherwise |

### Kernel Statistics (/proc/stat)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.cpu.context_switches` | Sum (delta) | {switches} | `/proc/stat` | Total context switches |
| `system.cpu.interrupts` | Sum (delta) | {interrupts} | `/proc/stat` | Total interrupts serviced |
| `system.boot_time` | Gauge | s | `/proc/stat` | Boot time as Unix epoch seconds |
| `system.processes.created` | Sum (delta) | {processes} | `/proc/stat` | Processes created since boot |
| `system.processes.running` | Gauge | {processes} | `/proc/stat` | Currently runnable processes |
| `system.processes.blocked` | Gauge | {processes} | `/proc/stat` | Currently blocked processes |

### Filesystem (statvfs)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.filesystem.usage` | Gauge | By | `/proc/mounts` + `statvfs(2)` | Bytes used/free/total; attribute `device`, `mountpoint`, `fstype` |
| `system.filesystem.inodes.usage` | Gauge | {inodes} | `statvfs(2)` | Inodes used/free/total; attribute `device`, `mountpoint`, `fstype` |
| `system.filesystem.utilization` | Gauge | 1 | `statvfs(2)` | Fraction used (used/total); attribute `device`, `mountpoint`, `fstype` |

### HWMon Sensors (thermal / fan / voltage)
| Metric | Type | Unit | `/sys` source | Notes |
|---|---|---|---|---|
| `system.physical_entity.temperature` | Gauge | Cel | `/sys/class/hwmon/hwmonN/temp*_input` | Attribute `sensor`, `chip` |
| `system.physical_entity.fan_speed` | Gauge | RPM | `/sys/class/hwmon/hwmonN/fan*_input` | Attribute `sensor`, `chip` |
| `system.physical_entity.voltage` | Gauge | V | `/sys/class/hwmon/hwmonN/in*_input` | Attribute `sensor`, `chip` |

### Pressure Stall Information (PSI)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.pressure.avg` | Gauge | 1 | `/proc/pressure/{cpu,memory,io}` | Average fraction of time tasks were stalled; attributes `resource` ∈ {cpu,memory,io}, `mode` ∈ {some,full}, `window` ∈ {10s,60s,300s} |
| `system.pressure.total` | Sum (cumulative) | us | `/proc/pressure/{cpu,memory,io}` | Cumulative time tasks were stalled; attributes `resource`, `mode` |

### File Descriptors (file-nr)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.file.descriptors` | Gauge | {fds} | `/proc/sys/fs/file-nr` | File descriptor counts; attribute `state` ∈ {allocated,unused,max} |

### Entropy (CRNG)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.entropy.available` | Gauge | bit | `/proc/sys/kernel/random/entropy_avail` | Available entropy in bits |

### CPU Frequency (cpufreq)
| Metric | Type | Unit | `/sys` source | Notes |
|---|---|---|---|---|
| `system.cpu.frequency` | Gauge | Hz | `/sys/devices/system/cpu/cpu*/cpufreq/scaling_{cur,min,max}_freq` | CPU frequency; attributes `cpu` (e.g. `cpu0`), `kind` ∈ {current,min,max} |

### Thermal Zones
| Metric | Type | Unit | `/sys` source | Notes |
|---|---|---|---|---|
| `system.thermal_zone.temperature` | Gauge | Cel | `/sys/class/thermal/thermal_zone*/temp` | Thermal zone temperature; attributes `zone` (e.g. `thermal_zone0`), `type` |

### Btrfs
| Metric | Type | Unit | `/sys` source | Notes |
|---|---|---|---|---|
| `system.btrfs.allocation.bytes` | Gauge | By | `/sys/fs/btrfs/<uuid>/allocation/{data,metadata,system}/{total_bytes,bytes_used}` | Allocation bytes; attributes `uuid`, `label`, `type` (data,metadata,system), `state` (total,used) |
| `system.btrfs.device.errors` | Sum (cumulative) | {errors} | `/sys/fs/btrfs/<uuid>/devinfo/*/error_stats` | Per-device error counters; attributes `uuid`, `label`, `device`, `type` (write_errs,read_errs,flush_errs,corruption_errs,generation_errs) |

### SMART (opt-in only; requires `smartctl`)
| Metric | Type | Unit | Source | Notes |
|---|---|---|---|---|
| `system.disk.smart.healthy` | Gauge | 1 | `smartctl -a -n standby` | 1 = PASSED, 0 = FAILED; attribute `device` |
| `system.disk.smart.temperature` | Gauge | Cel | `smartctl -a -n standby` | Drive temperature; attribute `device` |
| `system.disk.smart.power_on_hours` | Gauge | h | `smartctl -a -n standby` | Power-on hours; attribute `device` |
| `system.disk.smart.reallocated_sectors` | Gauge | {sectors} | `smartctl -a -n standby` | Reallocated sector count; attribute `device` |
| `system.disk.smart.pending_sectors` | Gauge | {sectors} | `smartctl -a -n standby` | Pending sector count; attribute `device` |
| `system.disk.smart.uncorrectable_errors` | Gauge | {errors} | `smartctl -a -n standby` | Uncorrectable sector errors; attribute `device` |

### ZFS (OpenZFS kstat)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.zfs.arc.size` | Gauge | By | `/proc/spl/kstat/zfs/arcstats` | ARC size; attribute `state` ∈ {size,c_max} |
| `system.zfs.arc.hits` | Sum (cumulative) | {hits} | `/proc/spl/kstat/zfs/arcstats` | ARC hit count (field `hits`) |
| `system.zfs.arc.misses` | Sum (cumulative) | {misses} | `/proc/spl/kstat/zfs/arcstats` | ARC miss count (field `miss`) |
| `system.zfs.pool.io` | Sum (cumulative) | By | `/proc/spl/kstat/zfs/<pool>/io` | Pool bytes read/written (`nread`/`nwritten`); attributes `pool`, `direction` ∈ {read,write} |
| `system.zfs.pool.operations` | Sum (cumulative) | {operations} | `/proc/spl/kstat/zfs/<pool>/io` | Pool read/write operations (`reads`/`writes`); attributes `pool`, `direction` ∈ {read,write} |
| `system.zfs.pool.state` | Gauge | 1 | `/proc/spl/kstat/zfs/<pool>/state` | Pool state (value 1); attributes `pool`, `state` (e.g. `ONLINE`, `DEGRADED`) |

The collector is a graceful no-op when `/proc/spl/kstat/zfs` is absent (ZFS not loaded).

### Process (opt-in only; `--collectors all,process`)
| Metric | Type | Unit | `/proc` source | Notes |
|---|---|---|---|---|
| `system.process.cpu.time` | Sum (cumulative) | s | `/proc/<pid>/stat` | CPU time per process group; attributes `process_name`, `state` ∈ {user,system,user_children,system_children}; clock ticks converted to seconds via USER_HZ |
| `system.process.memory.usage` | Gauge | By | `/proc/<pid>/status` | VmRSS bytes summed across the PIDs in the group; attribute `process_name` |
| `system.process.memory.virtual` | Gauge | By | `/proc/<pid>/status` | VmSize bytes summed; attribute `process_name` |
| `system.process.memory.swap` | Gauge | By | `/proc/<pid>/status` | VmSwap bytes summed; attribute `process_name` |
| `system.process.disk.io` | Sum (cumulative) | By | `/proc/<pid>/io` | `read_bytes`/`write_bytes` summed; attributes `process_name`, `direction` ∈ {read,write} |
| `system.process.disk.operations` | Sum (cumulative) | {ops} | `/proc/<pid>/io` | `syscr`/`syscw` summed; attributes `process_name`, `direction` ∈ {read,write} |
| `system.process.open_file_descriptors` | Gauge | {fds} | `/proc/<pid>/fd` | Directory-entry count summed; attribute `process_name` |
| `system.process.threads` | Gauge | {threads} | `/proc/<pid>/status` | `Threads` summed; attribute `process_name` |
| `system.process.count` | Gauge | {processes} | `/proc` scan | Number of PIDs aggregated into the group; attribute `process_name` |

Processes are grouped by a *normalized* name derived from the basename of
argv[0] in `/proc/<pid>/cmdline`. Firefox, LibreOffice, and
Chromium/Chrome helper processes are rolled up under canonical names
(e.g. `"Isolated Web Co"` + `firefox` in argv[0] → `"firefox"`).
When `/proc/<pid>/cmdline` is empty (kernel threads), the raw `comm`
value is used as-is. The `pid` is
intentionally **not** an attribute, so worker processes sharing a name
produce a single aggregate set of data points. Groups are selected by the
`--process-names` wildcard patterns; when that flag is empty, the top
`--process-top` (default 25) groups by aggregated RSS are emitted.
`/proc/<pid>/io` and `/proc/<pid>/fd` are readable only by the process
owner (or root); a non-root exporter treats EACCES as a zero contribution
for that process rather than an error.

---

## 5. Graceful SIGINT Shutdown Contract

- Use `tokio::signal::ctrl_c()` to await SIGINT (or SIGTERM via `tokio::signal::unix::signal`).
- On signal receipt:
  1. Stop the collection timer.
  2. Run one final scrape + export (best-effort flush).
  3. Drop the gRPC client (which closes the HTTP/2 connection cleanly).
  4. Exit with code 0.
- **No dummy TCP connect hack.** The shutdown is purely signal-driven.
- Compatible with systemd `KillSignal=SIGINT` — systemd sends SIGINT, we catch it, clean
  shutdown within `TimeoutStopSec`.

### Shutdown sequence
```
tokio::select! {
    _ = collection_loop => { /* normal exit */ }
    _ = ctrl_c() => {
        tracing::info!("SIGINT received, shutting down...");
        // final scrape + export
        // drop client
    }
}
```

---

## 6. Explicit Exclusions

| Excluded | Reason |
|---|---|
| **Prometheus HTTP server** | OTLP/gRPC-only design; no `/metrics` endpoint |
| **Prometheus text format** | Binary protobuf only; no text exposition format |
| **`libsensors` FFI/bindgen** | Use pure `/sys/class/hwmon`; no C library linkage |
| **NZXT Kraken / `hidapi`** | Vendor-specific USB HID not in scope |
| **`udev`** | Not needed; `/sys/class/hwmon` is stable without udev events |
| **`opentelemetry` / `opentelemetry_sdk`** | Only proto types + tonic client; no SDK layers |
| **HTTP/1.1 or HTTP/JSON OTLP** | gRPC binary transport only |
