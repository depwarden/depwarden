# ── Stage 1: builder ──────────────────────────────────────────────────────────
FROM rust:1.97-alpine AS builder

# On Alpine, rustc already targets musl natively.
# We need: musl-dev (headers/libc), gcc (C compiler for build scripts
# such as ring, libsqlite3-sys, zstd-sys), and pkgconfig.
# No OpenSSL is required — the project uses rustls-tls throughout
# (reqwest rustls-tls + sea-orm runtime-tokio-rustls).
RUN apk add --no-cache musl-dev gcc pkgconfig

WORKDIR /build

# Copy manifests first so Docker can cache the dependency compilation layer.
COPY Cargo.toml Cargo.lock ./
COPY migration/Cargo.toml migration/Cargo.toml

# Create stub sources that satisfy every [[bin]] / [lib] entry so that
# `cargo build --release` can compile all dependencies without the real code.
# src/lib.rs must also be stubbed — the [[bin]] crate links against it.
RUN mkdir -p src/bin migration/src && \
    echo 'fn main() {}' > src/bin/main.rs && \
    echo '' > src/lib.rs && \
    echo '' > migration/src/lib.rs

# Pre-build all dependencies (this layer is cached as long as Cargo.lock is unchanged).
RUN cargo build --release --locked && \
    # Remove ALL artefacts produced from the stub sources so that Cargo will
    # fully recompile the application crates once the real sources arrive.
    # This includes the .rlib, .d, and fingerprint directories for both the
    # library and binary targets of depwarden and migration.
    rm -rf \
        target/release/deps/depwarden* \
        target/release/deps/migration* \
        target/release/deps/libdepwarden* \
        target/release/deps/libmigration* \
        target/release/.fingerprint/depwarden* \
        target/release/.fingerprint/migration*

# Copy the real source tree and rebuild (only application code recompiles).
COPY src ./src
COPY migration/src ./migration/src

RUN cargo build --release --locked

# Strip debug symbols to minimise the binary size.
RUN strip target/release/depwarden-cli

# ── Stage 2: runtime ──────────────────────────────────────────────────────────
FROM alpine:3.21

# Create a non-root user for the service.
RUN addgroup -S proxy && adduser -S -G proxy proxy

# Directories for SQLite persistence and mounted config.
RUN mkdir -p /app/data /app/config && \
    chown -R proxy:proxy /app

WORKDIR /app

COPY --chown=proxy:proxy --from=builder \
     /build/target/release/depwarden-cli \
     /app/depwarden-cli

ENV RUST_LOG=info

USER proxy

# Production port (matches config/production.yaml default).
EXPOSE 5150

ENTRYPOINT ["/app/depwarden-cli"]
CMD ["start"]
