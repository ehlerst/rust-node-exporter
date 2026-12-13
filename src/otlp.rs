use crate::proto::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
use crate::proto::opentelemetry::proto::collector::metrics::v1::metrics_service_client::MetricsServiceClient;
use std::time::Duration;
use tonic::transport::Channel;

/// Lean OTLP/gRPC push exporter.
///
/// Wraps a tonic `MetricsServiceClient` with timeout and non-fatal error logging.
pub struct OtlpExporter {
    client: MetricsServiceClient<Channel>,
    timeout: Duration,
}

impl OtlpExporter {
    /// Connect to an OTLP/gRPC collector endpoint.
    pub async fn connect(
        endpoint: String,
        timeout: Duration,
    ) -> Result<Self, tonic::transport::Error> {
        let client = MetricsServiceClient::connect(endpoint).await?;
        Ok(Self { client, timeout })
    }

    /// Push an `ExportMetricsServiceRequest` to the collector.
    ///
    /// Errors are logged but not propagated — the exporter treats all failures
    /// as non-fatal. The caller should continue the collection loop.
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
