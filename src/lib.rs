pub mod collectors;
pub mod metrics;
pub mod otlp;

// Generated protobuf types — must mirror the proto package hierarchy
// so that `super::super::super` references resolve correctly.
#[allow(clippy::all, warnings)]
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
