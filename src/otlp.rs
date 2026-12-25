use crate::proto::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
use crate::proto::opentelemetry::proto::collector::metrics::v1::metrics_service_client::MetricsServiceClient;
use std::time::Duration;
use tonic::transport::{Channel, Endpoint};

const TCP_KEEPALIVE: Duration = Duration::from_secs(60);
const HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);

/// Lean OTLP/gRPC push exporter.
///
/// Wraps a tonic `MetricsServiceClient` with timeout and non-fatal error logging.
pub struct OtlpExporter {
    client: MetricsServiceClient<Channel>,
    timeout: Duration,
}

impl OtlpExporter {
    /// Configure an OTLP/gRPC collector endpoint.
    ///
    /// Uses TCP and HTTP/2 keep-alive to keep the persistent HTTP/2 channel
    /// healthy across idle periods between scrapes, and `connect_lazy()` so
    /// transient collector outages at startup do not fail initialization.
    #[optimize(size)]
    pub async fn connect(
        endpoint: String,
        timeout: Duration,
    ) -> Result<Self, tonic::transport::Error> {
        let channel = Endpoint::from_shared(endpoint)?
            .connect_timeout(timeout)
            .timeout(timeout)
            .tcp_keepalive(Some(TCP_KEEPALIVE))
            .http2_keep_alive_interval(HTTP2_KEEPALIVE_INTERVAL)
            .keep_alive_timeout(HTTP2_KEEPALIVE_TIMEOUT)
            .keep_alive_while_idle(true)
            .connect_lazy();
        let client = MetricsServiceClient::new(channel);
        Ok(Self { client, timeout })
    }

    /// Push an `ExportMetricsServiceRequest` to the collector.
    ///
    /// Errors are logged but not propagated — the exporter treats all failures
    /// as non-fatal. The caller should continue the collection loop.
    #[inline]
    pub async fn push(&mut self, request: ExportMetricsServiceRequest) {
        match tokio::time::timeout(self.timeout, self.client.export(request)).await {
            Ok(Ok(_response)) => {
                // Success — TODO: log partial success info from response
            }
            Ok(Err(status)) => {
                eprintln!("OTLP export failed: {status}");
            }
            Err(_elapsed) => {
                eprintln!("OTLP export timed out after {:?}", self.timeout);
            }
        }
    }
}
