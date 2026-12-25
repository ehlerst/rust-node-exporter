use clap::Parser;
use rust_node_exporter::collectors::{self, CpuCollector, ProcessCollector, SmartCollector};
use rust_node_exporter::metrics::MetricBatch;
use rust_node_exporter::otlp::OtlpExporter;
use std::time::Duration;
use tokio::signal;
use tokio::time;

/// Minimal OTLP/gRPC-only Linux node exporter.
#[derive(Parser)]
#[command(name = "rust-node-exporter", version = env!("CARGO_PKG_VERSION"))]
struct Cli {
    /// OTLP/gRPC collector endpoint
    #[arg(short = 'e', long, default_value = "http://localhost:4317")]
    endpoint: String,

    /// Collection interval in seconds
    #[arg(short = 'i', long, default_value = "30")]
    interval: u64,

    /// Per-collection timeout in seconds
    #[arg(long, default_value = "10")]
    timeout: u64,

    /// service.name resource attribute (defaults to hostname)
    #[arg(long = "service-name")]
    service_name: Option<String>,

    /// Comma-separated list of collectors: btrfs,cpu,loadavg,uptime,meminfo,vmstat,netdev,diskstats,filesystem,hwmon,netstat,sockstat,kernel_stat,timex,pressure,filefd,entropy,cpufreq,thermal_zone,zfs (plus opt-in: smart, process)
    #[arg(long, default_value = "all")]
    collectors: String,

    /// Interval between smartctl invocations in seconds (0 = every scrape)
    #[arg(long, default_value = "600")]
    smart_interval: u64,

    /// Comma-separated wildcard patterns matched against the *normalized*
    /// process group name (derived from /proc/<pid>/cmdline argv[0] basename,
    /// with Firefox/LibreOffice/Chrome helpers rolled up to canonical names;
    /// falls back to /proc/<pid>/comm when cmdline is empty).
    /// Empty = top N by total RSS (see --process-top)
    #[arg(long, default_value = "")]
    process_names: String,

    /// Number of process groups (by total RSS, descending) to track when
    /// --process-names is empty
    #[arg(long, default_value = "25")]
    process_top: usize,

    /// Comma-separated device name patterns to exclude from diskstats (trailing * = prefix match)
    #[arg(long, default_value = "loop*")]
    exclude_devices: String,

    /// Comma-separated wildcard patterns to exclude from filesystem metrics; a
    /// mount is skipped when its device or mountpoint matches (* = any characters,
    /// empty string disables filtering)
    #[arg(long, default_value = "*loop*,*snap*,/run/user/*,/sys/*")]
    exclude_mounts: String,
}

#[optimize(size)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    let service_name = cli
        .service_name
        .unwrap_or_else(|| hostname().unwrap_or_else(|| "unknown".into()));

    eprintln!(
        "rust-node-exporter v{} starting — endpoint={} interval={}s service={service_name} collectors={}",
        env!("CARGO_PKG_VERSION"),
        cli.endpoint,
        cli.interval,
        cli.collectors,
    );

    let timeout = Duration::from_secs(cli.timeout);
    let interval = Duration::from_secs(cli.interval);
    let enabled = collectors::parse_collectors(&cli.collectors);

    // Connect to the OTLP collector
    let mut exporter = OtlpExporter::connect(cli.endpoint.clone(), timeout).await?;

    // Pre-allocated metric batch, reused every scrape
    let mut batch = MetricBatch::new(service_name);

    // Stateful CPU collector (computes utilization from deltas)
    let mut cpu_collector = CpuCollector::new();

    // Stateful SMART collector (cached polling, opt-in only)
    let mut smart_collector = SmartCollector::new(Duration::from_secs(cli.smart_interval));

    // Opt-in per-process collector (grouped by comm; only active with
    // --collectors all,process or --collectors process)
    let mut process_collector = ProcessCollector::new(&cli.process_names, cli.process_top);

    let collection_loop = async {
        let mut ticker = time::interval(interval);
        // Skip immediate first tick — wait the full interval before first scrape
        ticker.tick().await;

        loop {
            ticker.tick().await;
            collectors::collect(
                &enabled,
                &mut batch,
                &mut cpu_collector,
                &mut smart_collector,
                &mut process_collector,
                &cli.exclude_devices,
                &cli.exclude_mounts,
            );
            let request = batch.build_request();
            exporter.push(request).await;
        }
    };

    // Wait for either collection loop to end or SIGINT
    tokio::select! {
        _ = collection_loop => {},
        _ = signal::ctrl_c() => {
            eprintln!("SIGINT received, shutting down...");

            // Best-effort final flush
            collectors::collect(
                &enabled,
                &mut batch,
                &mut cpu_collector,
                &mut smart_collector,
                &mut process_collector,
                &cli.exclude_devices,
                &cli.exclude_mounts,
            );
            let request = batch.build_request();
            exporter.push(request).await;
        }
    }

    eprintln!("Shutdown complete.");
    Ok(())
}

/// Get the system hostname.
#[optimize(size)]
fn hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
}
