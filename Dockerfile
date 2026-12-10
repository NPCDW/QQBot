FROM rust:1.90-bookworm AS rust-build

WORKDIR /build
COPY src-api/Cargo.toml src-api/Cargo.lock ./
COPY src-api/src ./src
COPY src-api/tests ./tests
RUN cargo test --locked && cargo build --locked --release

FROM debian:bookworm-slim

WORKDIR /app
RUN apt-get update && apt-get install -y openssl ca-certificates
COPY --from=rust-build /build/target/release/QQBot /app/QQBot
CMD ["/app/QQBot"]
