# PMP Production Dockerfile
#
# Multi-stage build:
#   1. builder — compile the server binary with pinned toolchain
#   2. runtime — minimal runtime image with non‑root user
#
# Usage:
#   docker build -t pmpd .
#   docker run -v ./server_config.yml:/etc/pmpd/server_config.yml:ro \
#              -v ./data:/var/lib/pmpd/data \
#              -v ./plugins:/var/lib/pmpd/plugins \
#              pmpd

# ── Stage 1: Builder ─────────────────────────────────────────────────────────
FROM rust:1.96.0-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libc-dev \
    # jemalloc-sys and ring build from source and need a C toolchain + make.
    build-essential \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Pre-fetch dependencies for better layer caching.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY phira-mp-plus-server/Cargo.toml phira-mp-plus-server/
COPY phira-mp-plus-server-api/Cargo.toml phira-mp-plus-server-api/
COPY phira-plugin-sdk/Cargo.toml phira-plugin-sdk/
COPY phira-mp/phira-mp-common/Cargo.toml phira-mp/phira-mp-common/
COPY phira-mp/phira-mp-macros/Cargo.toml phira-mp/phira-mp-macros/

RUN mkdir -p phira-mp-plus-server/src && echo "fn main() {}" > phira-mp-plus-server/src/main.rs
RUN mkdir -p phira-mp-plus-server-api/src && echo "// stub" > phira-mp-plus-server-api/src/lib.rs
RUN mkdir -p phira-plugin-sdk/src && echo "// stub" > phira-plugin-sdk/src/lib.rs
RUN mkdir -p phira-mp/phira-mp-common/src && echo "// stub" > phira-mp/phira-mp-common/src/lib.rs
RUN mkdir -p phira-mp/phira-mp-macros/src && echo "// stub" > phira-mp/phira-mp-macros/src/lib.rs

RUN cargo build --locked --release --workspace 2>/dev/null || true

# Now copy the real source and build the actual binary.
COPY . .

# Cargo compares mtimes; the stub sources were just written, while a fresh
# checkout can carry older timestamps. Touch real sources so the stub artifacts
# are rebuilt instead of being reused.
RUN find . -path ./target -prune -o -name '*.rs' -exec touch {} +

RUN cargo build --locked --release --workspace && \
    cp target/release/pmpd /build/pmpd && \
    cp target/release/pmp /build/pmp && \
    cp target/release/pmp-admin /build/pmp-admin && \
    # Strip debug symbols for smaller image
    strip /build/pmpd /build/pmp /build/pmp-admin

# ── Stage 2: Runtime ──────────────────────────────────────────────────────────
FROM debian:bookworm-slim

# pg_dump is required by `pmp-admin backup create` for the PostgreSQL logical
# dump; without it the bundled admin tool fails closed.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libc6 \
    curl \
    postgresql-client \
    && rm -rf /var/lib/apt/lists/*

# Fixed non-root identity: bind-mounted data keeps stable ownership across
# image rebuilds (random system UIDs would change the on-disk owner).
RUN groupadd --system --gid 10001 pmp && \
    useradd --system --uid 10001 --gid pmp --no-create-home --home-dir /var/lib/pmpd pmp && \
    mkdir -p /var/lib/pmpd/data /var/lib/pmpd/plugins /var/lib/pmpd/log /etc/pmpd /run/pmp && \
    chown -R 10001:10001 /var/lib/pmpd /run/pmp && \
    chmod 0700 /run/pmp

COPY --from=builder /build/pmpd /usr/local/bin/pmpd
COPY --from=builder /build/pmp /usr/local/bin/pmp
COPY --from=builder /build/pmp-admin /usr/local/bin/pmp-admin

# Volumes for persistent data.
VOLUME ["/var/lib/pmpd/data", "/var/lib/pmpd/plugins", "/var/lib/pmpd/log", "/etc/pmp"]

# TCP game port + HTTP internal port
EXPOSE 12346 12347

USER pmp
WORKDIR /var/lib/pmpd

# Liveness probe against the real HTTP listener (the old `--version` check
# only proved the binary could start, not that the server was serving).
# Set PM_HTTP_PORT when the configured http_port differs from 12347.
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${PM_HTTP_PORT:-12347}/health/live" || exit 1

ENTRYPOINT ["/usr/local/bin/pmpd"]
CMD ["--config", "/etc/pmpd/server_config.yml"]
