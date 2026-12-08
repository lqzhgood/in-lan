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
RUN groupadd --system --gid 10001 inlan \
    && useradd --system --uid 10001 --gid inlan --no-create-home inlan
    
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/in-lan /usr/local/bin/in-lan

USER 10001:10001
EXPOSE 8080
ENV PORT=8080

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${PORT}${PATHNAME}?token=${TOKEN}" -o /dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/in-lan"]
