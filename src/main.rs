use clap::Parser;
use rust_node_exporter::metrics::{DataPoint, MetricBatch};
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
    #[arg(short = 'i', long, default_value = "15")]
    interval: u64,

    /// Per-collection timeout in seconds
    #[arg(long, default_value = "10")]
    timeout: u64,

    /// service.name resource attribute (defaults to hostname)
    #[arg(long = "service-name")]
    service_name: Option<String>,

    /// Comma-separated list of collectors: cpu,loadavg,uptime,meminfo,vmstat,netdev,diskstats,filesystem,hwmon
    #[arg(long, default_value = "all")]
    collectors: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    let service_name = cli
        .service_name
        .unwrap_or_else(|| hostname().unwrap_or_else(|| "unknown".into()));

    eprintln!(
        "rust-node-exporter v{} starting — endpoint={} interval={}s service={service_name}",
        env!("CARGO_PKG_VERSION"),
        cli.endpoint,
        cli.interval,
    );

    let timeout = Duration::from_secs(cli.timeout);
    let interval = Duration::from_secs(cli.interval);

    // Connect to the OTLP collector
    let mut exporter = OtlpExporter::connect(cli.endpoint.clone(), timeout).await?;

    // Pre-allocated metric batch, reused every scrape
    let mut batch = MetricBatch::new(service_name);

    let collection_loop = async {
        let mut ticker = time::interval(interval);
        // Skip immediate first tick — wait the full interval before first scrape
        ticker.tick().await;

        loop {
            ticker.tick().await;
            collect_metrics(&mut batch);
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
            collect_metrics(&mut batch);
            let request = batch.build_request();
            exporter.push(request).await;
        }
    }

    eprintln!("Shutdown complete.");
    Ok(())
}

/// Run all enabled collectors and populate the metric batch.
///
/// This is a placeholder — individual collectors will be implemented in
/// subsequent beads. Currently emits a single `system.uptime` gauge to
/// validate the end-to-end pipeline.
fn collect_metrics(batch: &mut MetricBatch) {
    // Placeholder: a single uptime metric to validate the pipeline
    let uptime = read_uptime_secs().unwrap_or(0.0);
    batch.add_gauge(
        "system.uptime",
        "System uptime",
        "s",
        &[DataPoint {
            value: uptime,
            attrs: vec![],
        }],
    );
}

/// Read system uptime from /proc/uptime.
fn read_uptime_secs() -> Option<f64> {
    let content = std::fs::read_to_string("/proc/uptime").ok()?;
    let first_field = content.split_ascii_whitespace().next()?;
    first_field.parse::<f64>().ok()
}

/// Get the system hostname.
fn hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
}
