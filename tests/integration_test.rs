use rust_node_exporter::metrics::{DataPoint, MetricBatch};
use rust_node_exporter::proto::opentelemetry::proto::collector::metrics::v1::metrics_service_server::{
    MetricsService, MetricsServiceServer,
};
use rust_node_exporter::proto::opentelemetry::proto::collector::metrics::v1::{
    ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use rust_node_exporter::proto::opentelemetry::proto::common::v1::any_value::Value as AnyValueVal;
use rust_node_exporter::proto::opentelemetry::proto::metrics::v1::metric::Data as MetricData;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

/// A mock MetricsService that captures the last exported request for inspection.
#[derive(Default)]
struct MockMetricsService {
    last_request: Arc<Mutex<Option<ExportMetricsServiceRequest>>>,
}

#[tonic::async_trait]
impl MetricsService for MockMetricsService {
    async fn export(
        &self,
        request: Request<ExportMetricsServiceRequest>,
    ) -> Result<Response<ExportMetricsServiceResponse>, Status> {
        let mut last = self.last_request.lock().await;
        *last = Some(request.into_inner());
        Ok(Response::new(ExportMetricsServiceResponse {
            partial_success: None,
        }))
    }
}

/// Start a mock gRPC MetricsService on a random port, returning the address
/// and a handle to inspect captured requests.
async fn start_mock_server() -> (SocketAddr, Arc<Mutex<Option<ExportMetricsServiceRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let last_request = Arc::new(Mutex::new(None));
    let svc = MockMetricsService {
        last_request: last_request.clone(),
    };

    tokio::spawn(async move {
        Server::builder()
            .add_service(MetricsServiceServer::new(svc))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    // Give the server a moment to start
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    (addr, last_request)
}

#[tokio::test]
async fn test_end_to_end_export() {
    let (addr, last_request) = start_mock_server().await;
    let endpoint = format!("http://{addr}");

    // Build a metric batch and push it via the OTLP exporter
    let mut batch = MetricBatch::new("test-service".into());

    batch.add_gauge(
        "system.cpu.utilization",
        "CPU utilization",
        "1",
        &[
            DataPoint {
                value: 0.42,
                attrs: vec![("cpu", "cpu0".into())],
            },
            DataPoint {
                value: 0.18,
                attrs: vec![("cpu", "cpu1".into())],
            },
        ],
    );

    batch.add_counter(
        "system.network.io",
        "Network I/O bytes",
        "By",
        &[DataPoint {
            value: 1024.0,
            attrs: vec![("device", "eth0".into()), ("direction", "transmit".into())],
        }],
    );

    let request = batch.build_request();

    // Push via the real OTLP client
    let mut exporter = rust_node_exporter::otlp::OtlpExporter::connect(
        endpoint,
        std::time::Duration::from_secs(5),
    )
    .await
    .expect("connect to mock server");

    exporter.push(request).await;

    // Inspect what the mock server received
    let captured = last_request.lock().await;
    let req = captured
        .as_ref()
        .expect("server should have received a request");

    // Verify resource
    let rm = &req.resource_metrics[0];
    let resource = rm.resource.as_ref().unwrap();
    let service_attr = resource
        .attributes
        .iter()
        .find(|a| a.key == "service.name")
        .expect("service.name attribute");
    let svc_val = service_attr.value.as_ref().unwrap().value.as_ref().unwrap();
    assert!(
        matches!(svc_val, AnyValueVal::StringValue(s) if s == "test-service"),
        "expected StringValue(\"test-service\"), got {svc_val:?}"
    );

    // Verify scope
    let sm = &rm.scope_metrics[0];
    let scope = sm.scope.as_ref().unwrap();
    assert_eq!(scope.name, "rust-node-exporter");

    // Verify metrics
    assert_eq!(sm.metrics.len(), 2);

    // First metric: cpu.utilization (gauge)
    let cpu_metric = &sm.metrics[0];
    assert_eq!(cpu_metric.name, "system.cpu.utilization");
    if let Some(MetricData::Gauge(gauge)) = &cpu_metric.data {
        assert_eq!(gauge.data_points.len(), 2);
        // Check attribute keys
        assert_eq!(gauge.data_points[0].attributes[0].key, "cpu");
    } else {
        panic!("expected Gauge for cpu.utilization");
    }

    // Second metric: network.io (counter/sum)
    let net_metric = &sm.metrics[1];
    assert_eq!(net_metric.name, "system.network.io");
    if let Some(MetricData::Sum(sum)) = &net_metric.data {
        assert_eq!(sum.data_points.len(), 1);
        assert_eq!(sum.data_points[0].attributes.len(), 2);
    } else {
        panic!("expected Sum for network.io");
    }
}

#[tokio::test]
async fn test_empty_batch_export() {
    let (addr, last_request) = start_mock_server().await;
    let endpoint = format!("http://{addr}");

    let mut batch = MetricBatch::new("empty-test".into());
    let request = batch.build_request();

    let mut exporter = rust_node_exporter::otlp::OtlpExporter::connect(
        endpoint,
        std::time::Duration::from_secs(5),
    )
    .await
    .expect("connect to mock server");

    exporter.push(request).await;

    let captured = last_request.lock().await;
    let req = captured
        .as_ref()
        .expect("server should have received a request");
    let rm = &req.resource_metrics[0];
    assert_eq!(rm.scope_metrics[0].metrics.len(), 0);
}

#[tokio::test]
async fn test_lazy_connect_when_server_unreachable() {
    // Bind and immediately drop a listener to get an unused localhost port.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let mut exporter = rust_node_exporter::otlp::OtlpExporter::connect(
        format!("http://{addr}"),
        std::time::Duration::from_secs(2),
    )
    .await
    .expect("lazy connect should succeed even when collector is down");

    // Pushing while unreachable should log and return without panicking.
    let mut batch = MetricBatch::new("lazy-test".into());
    exporter.push(batch.build_request()).await;
}
