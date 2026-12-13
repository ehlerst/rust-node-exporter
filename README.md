# rust-node-exporter

**[Documentation & Benchmarks →](https://ehlerst.github.io/rust-node-exporter/)**

A minimal, maximum-efficiency Linux node exporter that pushes metrics
**only** via OTLP/gRPC. No Prometheus HTTP server, no text-format scrape
endpoint, no OTel SDK — just vendored OTLP protobuf types plus a tonic
client. See `SPEC.md` for the design document.

## Metrics

CPU, load, uptime, memory, paging, network, disk I/O, filesystem, and
hwmon thermal/fan/voltage sensors (pure `/sys/class/hwmon`, no
libsensors). Metric names follow the OpenTelemetry system semantic
conventions where defined (`SPEC.md` §4).

## Build

Tested with `cargo 1.100.0` (Rust stable). The protobuf types are
generated at build time by `build.rs` from the vendored protos in
`proto/opentelemetry/proto/`:

```sh
~/.cargo/bin/cargo build --release
# → target/release/rust-node-exporter
```

## Usage

```
Minimal OTLP/gRPC-only Linux node exporter

Usage: rust-node-exporter [OPTIONS]

Options:
  -e, --endpoint <ENDPOINT>          OTLP/gRPC collector endpoint [default: http://localhost:4317]
  -i, --interval <INTERVAL>          Collection interval in seconds [default: 30]
      --timeout <TIMEOUT>            Per-collection timeout in seconds [default: 10]
      --service-name <SERVICE_NAME>  service.name resource attribute (defaults to hostname)
      --collectors <COLLECTORS>      Comma-separated list of collectors [default: all]
      --exclude-devices <PATTERNS>   Comma-separated device name patterns to exclude
                                     from diskstats (trailing * = prefix match)
                                     [default: loop*]
      --exclude-mounts <PATTERNS>    Comma-separated wildcard patterns to exclude
                                     from filesystem metrics (device or mountpoint
                                     match; * = any characters)
                                     [default: *loop*,*snap*,/run/user/*,/sys/*]
  -h, --help                         Print help
  -V, --version                      Print version
```

Example — a subset of collectors at a different cadence:

```sh
rust-node-exporter -e http://otel-collector:4317 -i 30 --collectors cpu,meminfo,hwmon
```

## OTLP collector configuration

Minimal `otelcol` config that accepts the exporter's gRPC push:

```yaml
receivers:
  otlp:
    protocols:
      grpc:
        endpoint: 0.0.0.0:4317

processors:
  batch:

exporters:
  debug:
    verbosity: basic

service:
  pipelines:
    metrics:
      receivers: [otlp]
      processors: [batch]
      exporters: [debug]
```

Run a collector with that config (e.g.
`docker run -p 4317:4317 otel/opentelemetry-collector-contrib` with a
mounted config, or your own pipeline) and point the exporter at its
gRPC endpoint.

## Running as a systemd service

```sh
install -Dm755 target/release/rust-node-exporter /usr/local/bin/rust-node-exporter
install -Dm644 systemd/rust-node-exporter.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now rust-node-exporter
```

The unit sets `KillSignal=SIGINT`; on stop, systemd sends SIGINT, which
triggers one final scrape + export flush before a clean exit
(`SPEC.md` §5). `Restart=on-failure` restarts the service if the
process exits non-zero.

## Benchmarks

Measured on x86-64 Linux (AMD Ryzen 7 5800H, 16 threads, 28 GiB RAM),
`cargo build --release` (cargo 1.100.0), all 18 collectors pushing to
`http://127.0.0.1:4317`:

| Metric | Value |
|---|---|
| Binary size (unstripped) | 4,093,672 bytes (~3.9 MiB) |
| Binary size (stripped) | 2,832,488 bytes (~2.7 MiB) |
| Live process RSS (`VmRSS` / `VmHWM`) | ~7.0 MiB (`7,188 KiB`) |
| CPU (10 scrapes @ 1s, incl. startup) | 50 ms (~≤ 0.033% avg @ 15s) |
