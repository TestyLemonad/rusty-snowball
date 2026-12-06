# ─── Сборка ─────────────────────────────────────────────────────────────────
FROM rust:1-slim AS builder

WORKDIR /app
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

# ─── Рантайм ────────────────────────────────────────────────────────────────
FROM debian:bookworm-slim

# Корневые сертификаты нужны для TLS-соединения с ареной.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/rusty-snowball /usr/local/bin/rusty-snowball

# Токен передаётся в рантайме: docker run -e MCP_TOKEN=...
ENV RUST_LOG=info
ENTRYPOINT ["rusty-snowball"]
