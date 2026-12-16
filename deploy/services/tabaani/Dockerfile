# Tabaani — Rust axum + io_uring transit-tracking service.
#
# Multi-stage image:
#   builder   — cargo build --release -p api -p matcher
#   runtime   — minimal Debian image carrying the two binaries; the `api`
#               binary is the container entrypoint, `matcher` is a separate
#               worker started by docker-compose.
#
# The runtime image exposes port 8080 (the api's BIND_ADDR) but does not
# itself run postgres: a running postgres is required only for the API's
# /readyz (degraded) and the `db` tool. See docker-compose.yaml.
#
# Build from the repository root:
#   docker build -f deploy/services/tabaani/Dockerfile -t tabaani:deploy .
#
# Run (see docker-compose.yaml):
#   docker compose -f deploy/services/tabaani/docker-compose.yaml up
#
# Environment exposed to the api container (all optional, see README):
#   BIND_ADDR        0.0.0.0:8080
#   REDIS_URL        redis://127.0.0.1:6379
#   DATABASE_URL     postgres://tabaani:***@127.0.0.1:55432/tabaani
#   RUST_LOG         info
FROM rust:1-bookworm AS builder
WORKDIR /build

# Copy the workspace; the builder needs the whole tree to resolve
# `transit-core`, `proto` (prost), and any local crates.
COPY Cargo.toml Cargo.lock* ./
COPY crates crates
COPY deploy deploy
COPY proto proto
COPY services services
COPY tools tools

RUN cargo build --release -p api -p matcher

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates wget \
    && rm -rf /var/lib/apt/lists
WORKDIR /app
COPY --from=builder /build/target/release/api /app/api
COPY --from=builder /build/target/release/matcher /app/matcher
ENV RUST_LOG=info
EXPOSE 8080
ENTRYPOINT ["/app/api"]
