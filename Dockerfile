FROM rust:1.90-bookworm AS rust-build

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY tests ./tests
RUN cargo test --locked && cargo build --locked --release

FROM debian:bookworm-slim

WORKDIR /app
RUN apt-get update && apt-get install -y openssl ca-certificates
COPY --from=rust-build /build/target/release/QQBot /app/QQBot
ENV QQBOT_WEBHOOK_BIND=0.0.0.0:8080
CMD ["/app/QQBot"]
