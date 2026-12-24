# syntax=docker/dockerfile:1

# ------------------------------------------------------------------------------
# Stage 1: Build Rust binary
# ------------------------------------------------------------------------------
FROM rust:1-bookworm AS builder
WORKDIR /build

# Cache Cargo dependencies first
COPY Cargo.toml Cargo.lock* ./
RUN mkdir -p src && echo "fn main() {}" > src/main.rs \
    && cargo build --release \
    && rm -rf src

# Build actual application (including compile-time Askama templates)
COPY src ./src
COPY templates ./templates
RUN touch src/main.rs && cargo build --release --locked || cargo build --release

# ------------------------------------------------------------------------------
# Stage 2: Fetch official prebuilt Mozilla PDF.js viewer
# ------------------------------------------------------------------------------
FROM debian:bookworm-slim AS pdfjs
ARG PDFJS_VERSION=4.10.38
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl unzip \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /pdfjs \
    && curl -fsSL "https://github.com/mozilla/pdf.js/releases/download/v${PDFJS_VERSION}/pdfjs-${PDFJS_VERSION}-dist.zip" -o /tmp/pdfjs.zip \
    && unzip -q /tmp/pdfjs.zip -d /pdfjs \
    && rm /tmp/pdfjs.zip

# ------------------------------------------------------------------------------
# Stage 3: Minimal runtime image with C document converters & Cyrillic/math fonts
# ------------------------------------------------------------------------------
FROM debian:bookworm-slim
ARG APP_DIR=/app
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        djvulibre-bin \
        mupdf-tools \
        ghostscript \
        fonts-dejavu-core \
        fonts-liberation2 \
        fonts-noto-core \
    && rm -rf /var/lib/apt/lists/*

WORKDIR ${APP_DIR}
COPY --from=builder /build/target/release/librarian /usr/local/bin/librarian
COPY static ${APP_DIR}/static
COPY --from=pdfjs /pdfjs ${APP_DIR}/static/pdfjs

ENV BIND_HOST=0.0.0.0 \
    PORT=8080 \
    BASE_PATH="" \
    CALIBRE_DIR=/calibre \
    DATA_DIR=/data \
    STATIC_DIR=${APP_DIR}/static \
    PDFJS_DIR=${APP_DIR}/static/pdfjs \
    RUST_LOG=librarian=info,tower_http=info

EXPOSE 8080
VOLUME ["/data"]

ENTRYPOINT ["/usr/local/bin/librarian"]
