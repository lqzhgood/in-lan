# Build stage
FROM rust:1-bookworm AS builder
WORKDIR /app

COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

# Runtime stage
FROM debian:bookworm-slim AS runtime
RUN groupadd --system --gid 10001 inlan \
    && useradd --system --uid 10001 --gid inlan --no-create-home inlan

COPY --from=builder /app/target/release/in-lan /usr/local/bin/in-lan

USER 10001:10001
EXPOSE 8080
ENV PORT=8080

ENTRYPOINT ["/usr/local/bin/in-lan"]
