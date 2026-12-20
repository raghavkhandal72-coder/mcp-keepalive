# syntax=docker/dockerfile:1
# Multi-stage build. NOTE: not build-tested in the dev sandbox (no
# docker daemon there); verify with `docker build .` before publishing.
FROM rust:1-slim AS builder
WORKDIR /src
COPY . .
RUN cargo build --release --locked

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 app
COPY --from=builder /src/target/release/mcp-keepalive /usr/local/bin/mcp-keepalive
USER app
WORKDIR /home/app
ENTRYPOINT ["mcp-keepalive"]
CMD ["--help"]
