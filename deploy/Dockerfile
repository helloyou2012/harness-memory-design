# Multi-stage build for the Harness memory sidecar + worker.
# Build:  docker build -f deploy/Dockerfile -t harness-memory .
# Run:    docker run -v harness-data:/data -p 127.0.0.1:7331:7331 harness-memory
FROM rust:1.80-bookworm AS build
WORKDIR /src
COPY rust/ ./rust/
COPY migrations/ ./migrations/
WORKDIR /src/rust
RUN cargo build --release --features http-llm --bins

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/rust/target/release/memoryd /usr/local/bin/memoryd
COPY --from=build /src/rust/target/release/memory_worker /usr/local/bin/memory_worker
COPY --from=build /src/rust/target/release/memory_ops /usr/local/bin/memory_ops
COPY --from=build /src/rust/target/release/memoryd-mcp /usr/local/bin/memoryd-mcp
COPY migrations/ /opt/harness/migrations/
ENV HARNESS_MEMORY_DATA_DIR=/data
VOLUME /data
EXPOSE 7331
# TCP requires auth; supply a token + bound actor via env or flags.
ENTRYPOINT ["memoryd"]
CMD ["--db", "/data/memory.db", "--listen", "0.0.0.0:7331", "--with-worker"]
