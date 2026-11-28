# Multi-stage multi-arch (linux/amd64, linux/arm64) Dockerfile for spatialfin-avr
FROM rust:1.94-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    libavformat-dev \
    libavcodec-dev \
    libavutil-dev \
    libasound2-dev \
    libclang-dev \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml LICENSE-ISC LICENSE-APACHE README.md ./
COPY schemas ./schemas
COPY crates ./crates
COPY bins ./bins

RUN cargo build --release -p spatialfin-avr --features ffmpeg-native,alsa-native

FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libasound2 \
    libavformat59 \
    libavcodec59 \
    libavutil57 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -g 1000 spatialfin \
    && useradd -u 1000 -g 1000 -m -s /usr/sbin/nologin spatialfin \
    && mkdir -p /data \
    && chown -R 1000:1000 /data

COPY --from=builder /src/target/release/spatialfin-avr /usr/local/bin/spatialfin-avr

USER 1000:1000
WORKDIR /data
VOLUME ["/data"]

ENV SPATIALFIN_AVR_PORT=1984 \
    SPATIALFIN_AVR_SENDSPIN_PORT=8937 \
    SPATIALFIN_AVR_DATA_DIR=/data \
    SPATIALFIN_AVR_ROOM_NAME="Living Room Theater" \
    SPATIALFIN_AVR_USE_TLS=false \
    SPATIALFIN_AVR_DISABLE_HTTP=false \
    SPATIALFIN_AVR_DISABLE_EAC3_JOC=false \
    SPATIALFIN_AVR_CORS_ORIGINS="" \
    RUST_LOG=info

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/spatialfin-avr", "healthcheck"]

ENTRYPOINT ["/usr/local/bin/spatialfin-avr"]
CMD ["serve"]
