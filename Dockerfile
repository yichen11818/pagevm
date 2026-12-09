# syntax=docker/dockerfile:1.7

FROM rust:1.89-slim-bookworm AS builder

WORKDIR /build

COPY Cargo.toml ./
COPY src ./src

RUN cargo build --release

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 --system pagevm \
    && useradd --uid 10001 --gid 10001 --system --no-create-home --shell /usr/sbin/nologin pagevm \
    && mkdir -p /data /store \
    && chown -R pagevm:pagevm /data /store

COPY --from=builder /build/target/release/pagevm /usr/local/bin/pagevm

LABEL org.opencontainers.image.title="pagevm" \
      org.opencontainers.image.description="Virtual Memory for LLMs — zero-chunk, zero-vector FM-Index knowledge engine and MCP server" \
      org.opencontainers.image.source="https://github.com/yichen11818/pagevm" \
      org.opencontainers.image.url="https://yichen11818.github.io/pagevm/" \
      org.opencontainers.image.licenses="MIT" \
      io.modelcontextprotocol.server.name="io.github.yichen11818/pagevm"

ENV PAGEVM_STORE=/store \
    PAGEVM_MMAP=1

VOLUME ["/data", "/store"]

USER 10001:10001
WORKDIR /data

ENTRYPOINT ["pagevm"]
CMD ["--store", "/store", "--mmap", "mcp", "--watch", "/data", "--budget", "16384"]
