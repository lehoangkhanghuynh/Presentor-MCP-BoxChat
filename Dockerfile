FROM rust:1.88-slim AS builder

WORKDIR /app
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY bot_setup.html ./bot_setup.html
COPY .agents ./.agents
RUN cargo build --release --locked

FROM debian:bookworm-slim

RUN useradd --system --uid 10001 --create-home mcp \
    && mkdir -p /run/mcp \
    && mkdir -p /data \
    && touch /run/mcp/task-context.json \
    && chown -R mcp:mcp /run/mcp /data
COPY --from=builder /app/target/release/presentor_mcp_boxchat /usr/local/bin/presentor-mcp-boxchat
USER 10001:10001

ENTRYPOINT ["/usr/local/bin/presentor-mcp-boxchat"]
