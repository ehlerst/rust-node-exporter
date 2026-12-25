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

Requires Rust `1.101.0` or newer (edition 2024) and `protoc`
(`protobuf-compiler`). The protobuf types are generated at build time by
`build.rs` from the vendored protos in `proto/opentelemetry/proto/`:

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
                                     (plus opt-in: smart, process)
      --process-names <PATTERNS>     Comma-separated wildcard patterns of process
                                     names for the opt-in process collector
                                     (e.g. systemd*,dockerd); empty = top N by
                                     total RSS [default: (empty)]
      --process-top <N>              Process groups (by total RSS) to track when
                                     --process-names is empty [default: 25]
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

## TrueNAS SCALE (Docker / Custom App)

Prebuilt multi-arch images (`linux/amd64`, `linux/arm64`) are published to
Docker Hub on every `v*` tag: `ehlers320/rust-node-exporter:<version>` (and
`:latest`).

On TrueNAS SCALE, go to **Apps → Discover Apps → Custom App → Install via
YAML** and paste:

```yaml
services:
  rust-node-exporter:
    image: ehlers320/rust-node-exporter:latest
    container_name: rust-node-exporter
    pid: host
    network_mode: host
    restart: unless-stopped
    volumes:
      - /sys:/sys:ro
      # Optional — only needed for the SMART collector
      # (--collectors all,smart). smartctl ships in the image.
      # Requires privileged: true so Docker's device cgroup allows
      # raw block/NVMe ioctls (CAP_SYS_RAWIO alone is not enough).
      #- /dev:/dev:ro
    #privileged: true
    command: --endpoint http://127.0.0.1:4317 --interval 30 --collectors all
```

Notes:

- Do **not** bind-mount `/proc:/proc:ro` on TrueNAS SCALE (25.10.8+): `runc`
  fails during container init with
  `open /proc/thread-self/attr/apparmor/exec: read-only file system` (even
  with `apparmor:unconfined`). With `pid: host` + `network_mode: host`, the
  container already gets a host-scoped procfs mount (CPU, memory, diskstats,
  netdev, ZFS, etc.), though `/proc/mounts` reflects the container's mount
  namespace rather than the host's.
- `network_mode: host` + `pid: host` let the container reach a collector
  running on the host at `http://127.0.0.1:4317`. For a collector in a
  different network, point `--endpoint` at it instead (e.g.
  `http://otel-collector:4317`).
- The default command runs every collector; enable SMART metrics with
  `--collectors all,smart` **and** uncomment the `cap_add` / `/dev` lines
  above.
- Plain Docker without TrueNAS works too:

  ```sh
  docker run -d --name rust-node-exporter --pid host --network host \
    -v /sys:/sys:ro \
    ehlers320/rust-node-exporter:latest \
    --endpoint http://127.0.0.1:4317 --interval 30 --collectors all
  ```

## Benchmarks

Measured on x86-64 Linux (AMD Ryzen 7 5800H, 16 threads, 28 GiB RAM),
`cargo build --release` (Rust 1.101.0: `opt-level = "s"`, fat LTO,
`trim-paths = "all"`, `#[optimize(speed)]` on hot scrape/parse paths,
single-threaded Tokio runtime), all 20 default collectors:

| Metric | Value |
|---|---|
| Binary size (stripped by Cargo) | 1,396,048 bytes (~1.33 MiB) |
| Live process RSS (`VmRSS` / `VmHWM`) | ~3.9 MiB (`3,968 KiB`) |
| OS threads | 1 |
| Per-scrape heap churn | 189 KiB (3,555 allocs; -88.6% vs v0.4.3) |
