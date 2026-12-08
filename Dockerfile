# Build stage
FROM rust:1-bookworm AS builder
WORKDIR /app

COPY Cargo.lock Cargo.toml ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked

COPY src ./src
RUN touch src/main.rs && cargo build --release --locked

# Runtime stage
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends curl ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/in-lan /usr/local/bin/in-lan

# Certificates live here: mount a host directory to keep or supply them.
# Runs as root so a freshly created bind mount (owned by root) is writable
# without a chown step on the NAS. No VOLUME: no anonymous volume when unmounted.
RUN mkdir /data

EXPOSE 8080
ENV PORT=8080

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${PORT}${PATHNAME}?token=${TOKEN}" -o /dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/in-lan"]
