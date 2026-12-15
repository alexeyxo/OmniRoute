# syntax=docker/dockerfile:1
FROM --platform=$BUILDPLATFORM node:22-bookworm-slim AS dashboard
WORKDIR /ui
COPY frontend/package.json frontend/package-lock.json frontend/.npmrc ./
RUN --mount=type=cache,target=/root/.npm npm ci --ignore-scripts --no-audit --no-fund
COPY frontend/ ./
RUN npm run build

FROM rust:1-slim-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY backend/ backend/
COPY docs/guides/ docs/guides/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked --bin omniroute -j 3 && \
    install -m 0755 target/release/omniroute /usr/local/bin/omniroute

FROM debian:bookworm-slim
LABEL org.opencontainers.image.source="https://github.com/alexeyxo/OmniRoute" \
      org.opencontainers.image.licenses="MIT"
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -g 10001 omniroute && useradd -u 10001 -g omniroute -d /var/lib/omniroute -M -s /usr/sbin/nologin omniroute \
    && install -d -m 0700 -o omniroute -g omniroute /var/lib/omniroute
WORKDIR /opt/omniroute
COPY LICENSE THIRD_PARTY_NOTICES.md ./
COPY --from=builder /usr/local/bin/omniroute /usr/local/bin/
COPY --from=dashboard /ui/dist ./dashboard
ENV HOME=/var/lib/omniroute DATA_DIR=/var/lib/omniroute/data \
    OMNIROUTE_UI=/opt/omniroute/dashboard OMNIROUTE_CONTAINER=1 \
    API_HOST=0.0.0.0 API_PORT=20128
USER 10001:10001
EXPOSE 20128
HEALTHCHECK --interval=20s --timeout=5s --start-period=30s --retries=3 \
    CMD curl --noproxy '*' -fsS --max-time 4 "http://127.0.0.1:${API_PORT}/api/health" >/dev/null || exit 1
ENTRYPOINT ["/usr/local/bin/omniroute"]
CMD ["--server"]
