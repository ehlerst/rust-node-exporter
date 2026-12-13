# rust-node-exporter — minimal OTLP/gRPC-only Linux node exporter.
#
# This image does NOT compile anything. The build context must contain the
# prebuilt, stripped release binary for each target architecture, e.g. as
# assembled by the "docker" job in .github/workflows/release.yml:
#
#   docker-ctx/Dockerfile                 (this file, copied in)
#   docker-ctx/amd64/rust-node-exporter   (x86_64-unknown-linux-gnu)
#   docker-ctx/arm64/rust-node-exporter   (aarch64-unknown-linux-gnu)
#
# Build the multi-arch image:
#
#   docker buildx build --platform linux/amd64,linux/arm64 \
#     -t ehlers320/rust-node-exporter:latest docker-ctx/
#
FROM debian:bookworm-slim

ARG TARGETARCH

# ca-certificates: TLS trust store for https:// OTLP/gRPC endpoints.
# smartmontools: provides smartctl, required by the opt-in `smart`
# collector (`--collectors all,smart`). Remove it to shrink the image
# if you never use SMART metrics.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates smartmontools \
    && rm -rf /var/lib/apt/lists/*

COPY ${TARGETARCH}/rust-node-exporter /usr/local/bin/rust-node-exporter
RUN chmod 755 /usr/local/bin/rust-node-exporter

ENTRYPOINT ["/usr/local/bin/rust-node-exporter"]
CMD ["--endpoint", "http://127.0.0.1:4317", "--interval", "30", "--collectors", "all"]
