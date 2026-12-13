use clap::Parser;
use std::time::Duration;
use tokio::signal;
use tokio::time;

// Generated protobuf types from build.rs — must mirror the proto package hierarchy
// so that `super::super::super` references resolve correctly.
pub mod proto {
    pub mod opentelemetry {
        pub mod proto {
            pub mod collector {
                pub mod metrics {
                    pub mod v1 {
                        tonic::include_proto!("opentelemetry.proto.collector.metrics.v1");
                    }
                }
            }
            pub mod metrics {
                pub mod v1 {
                    tonic::include_proto!("opentelemetry.proto.metrics.v1");
                }
            }
            pub mod common {
                pub mod v1 {
                    tonic::include_proto!("opentelemetry.proto.common.v1");
                }
            }
            pub mod resource {
                pub mod v1 {
                    tonic::include_proto!("opentelemetry.proto.resource.v1");
                }
            }
        }
    }
}

use proto::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
use proto::opentelemetry::proto::collector::metrics::v1::metrics_service_client::MetricsServiceClient;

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

    eprintln!(
        "rust-node-exporter v{} starting — endpoint={} interval={}s",
        env!("CARGO_PKG_VERSION"),
        cli.endpoint,
        cli.interval,
    );

    // Connect to the OTLP collector
    let mut client = MetricsServiceClient::connect(cli.endpoint.clone()).await?;

    let interval = Duration::from_secs(cli.interval);
    let timeout = Duration::from_secs(cli.timeout);

    // Placeholder: build an empty metrics request until collectors are implemented
    let empty_request = ExportMetricsServiceRequest {
        resource_metrics: Vec::new(),
    };

    let collection_loop = async {
        let mut ticker = time::interval(interval);
        // Skip immediate first tick — wait the full interval before first scrape
        ticker.tick().await;

        loop {
            ticker.tick().await;

            // TODO: run enabled collectors, build MetricBatch, serialize to request
            match time::timeout(timeout, client.export(empty_request.clone())).await {
                Ok(Ok(resp)) => {
                    let _ = resp; // TODO: log partial success info
                }
                Ok(Err(e)) => {
                    eprintln!("Export error: {e}");
                }
                Err(_elapsed) => {
                    eprintln!("Export timed out after {timeout:?}");
                }
            }
        }
    };

    // Wait for either collection loop to end or SIGINT
    tokio::select! {
        _ = collection_loop => {},
        _ = signal::ctrl_c() => {
            eprintln!("SIGINT received, shutting down...");

            // Best-effort final flush
            let _ = time::timeout(timeout, client.export(empty_request.clone())).await;
        }
    }

    eprintln!("Shutdown complete.");
    Ok(())
}
