# AGENTS.md — working guidelines for rust-node-exporter

A minimal, OTLP/gRPC-only Linux node exporter. `SPEC.md` is the
authoritative design document — read it before making changes. There is
no Prometheus HTTP endpoint, no OTel SDK, and no libsensors FFI
(`SPEC.md` §6 Explicit Exclusions).

## Toolchain & Build Requirements

- **Rust toolchain**: `1.101.0` (edition 2024; pinned in
  `.github/workflows/ci.yml` and `.github/workflows/release.yml`).
- **Build dependency**: `protoc` (`protobuf-compiler`) is required at
  build time for `build.rs` (`tonic-prost-build`).
- Use `~/.cargo/bin/cargo` (or `cargo +1.101.0`) for local verification.

## Repo Layout

```
src/main.rs             CLI (clap) + tokio collection loop + SIGINT flush
src/lib.rs              Library root: collectors, metrics, otlp, generated proto
src/metrics.rs          MetricBatch — pre-allocated, reusable metric accumulator
src/otlp.rs             OtlpExporter — lean tonic gRPC push client
                        (connect_lazy + TCP/HTTP2 keep-alive)
src/collectors/mod.rs   Collector registry: ALL_COLLECTORS, parse_collectors,
                        collect() dispatch, and inline uptime collector
src/collectors/*.rs     One file per subsystem:
                        - Default (in ALL_COLLECTORS, 20 total with inline uptime):
                          btrfs, cpu, cpufreq, diskstats, entropy, filefd,
                          filesystem, hwmon, kernel_stat, loadavg, meminfo,
                          netdev, netstat, pressure, sockstat, thermal_zone,
                          timex, (uptime), vmstat, zfs
                        - Opt-in only (not in ALL_COLLECTORS):
                          smart (--collectors all,smart),
                          process (--collectors all,process)
build.rs                tonic-prost-build codegen from vendored protos
proto/opentelemetry/    Vendored OTLP protobuf files
tests/                  In-process tonic mock server + end-to-end export tests
systemd/                Hardened systemd unit (KillSignal=SIGINT)
packaging/              Debian (deb/), RPM (rpm/), and Arch AUR (aur/) packaging
Dockerfile              Multi-arch Docker Hub image from prebuilt binaries
scripts/deploy-deb.sh   Fleet .deb rollout script (auto-selects musl on old glibc)
dashboards/grafana/     Grafana dashboards (system + processes)
docs/                   GitHub Pages documentation & benchmarks
.github/workflows/      ci.yml (fmt, clippy, test) and release.yml (8-target
                        gnu/musl matrix, .deb/.rpm/tarball, Docker Hub,
                        GitHub Release, crates.io)
```

## Conventions

- **Metric names/units**: follow the OTel system semantic-convention table
  in `SPEC.md` §4. Metric names, descriptions, units, and attribute keys are
  `&'static str`; avoid per-scrape allocations wherever possible.
- **Collectors**:
  - Stateless collectors expose `fn collect(batch: &mut MetricBatch)` (plus
    optional filter arguments like `exclude_devices` / `exclude_mounts`)
    reading `/proc` or `/sys` via `std::fs`.
  - Stateful collectors (`CpuCollector`, `SmartCollector`,
    `ProcessCollector`) are structs instantiated in `src/main.rs` and passed
    into `collectors::collect()`.
  - Keep file *parsing* in pure functions that accept `&str` or a `&Path`
    root so tests can point at fixture strings or temporary directory trees
    instead of the live system (see `src/collectors/hwmon.rs`, `btrfs.rs`,
    `zfs.rs`, and `process.rs` for the fixture-tree pattern).
  - Opt-in collectors (`smart`, `process`) must stay out of `ALL_COLLECTORS`
    so default `--collectors all` does not spawn subprocesses or scan all
    PIDs.
- **Performance (Rust 1.101.0)**:
  - Keep per-scrape heap allocations minimal (reuse scratch buffers, avoid
    collecting intermediate `Vec<&str>` / `HashMap<String, _>` on hot paths).
  - Prefer `#[optimize(speed)]` on hot scrape/parse/batch loops and
    `#[optimize(size)]` on cold CLI/startup/error paths as appropriate.
- **Tests**: zero live-system assumptions. Use fixture strings or temporary
  directory trees; never read real `/proc` or `/sys` in a test.
- **Adding a collector**:
  1. Add `src/collectors/<name>.rs` with fixture-based unit tests.
  2. Register the module, add to `ALL_COLLECTORS` (unless opt-in), and wire
     into `collect()` in `src/collectors/mod.rs`.
  3. Update the `--collectors` help text (and any new CLI flags) in
     `src/main.rs`.
  4. Document the metrics and flags in `SPEC.md` §3–§4 and `README.md`.

## Verification Gates

Run all three gates (matching `.github/workflows/ci.yml`) before opening a
PR or committing:

```sh
~/.cargo/bin/cargo test
~/.cargo/bin/cargo clippy --all-targets -- -D warnings
~/.cargo/bin/cargo fmt --check
```

## Commits & Releases

- Use short imperative commit messages (no conventional-commit prefix).
- **Cutting a release (`vX.Y.Z`)**:
  1. Bump `version` in `Cargo.toml` and update `Cargo.lock`.
  2. Update the default `VERSION` (and usage comments) in
     `scripts/deploy-deb.sh`.
  3. Run the verification gates above.
  4. Commit `Release vX.Y.Z` to `main`, push, and push annotated/lightweight
     tag `vX.Y.Z` — `.github/workflows/release.yml` automatically builds all
     targets, publishes the GitHub Release, pushes the multi-arch Docker Hub
     image, and publishes to crates.io.
