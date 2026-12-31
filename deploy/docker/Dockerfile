# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    cargo build --release --locked -p sluice-cli && cp target/release/sluice target/release/sluiced /usr/local/bin/

FROM debian:bookworm-slim
# bubblewrap isolates MCP tools; most container runtimes must allow user
# namespaces for it to work (docs/mcp.md).
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates bubblewrap && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /var/lib/sluice --create-home sluice && chmod 700 /var/lib/sluice
COPY --from=build /usr/local/bin/sluice /usr/local/bin/sluiced /usr/local/bin/
USER 10001
WORKDIR /var/lib/sluice
VOLUME /var/lib/sluice
EXPOSE 8787 8788 9091
ENV SLUICE_CONFIG=/etc/sluice/sluice.toml
HEALTHCHECK --interval=15s --timeout=4s --start-period=5s CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8787 && printf 'GET /health/ready HTTP/1.0\\r\\n\\r\\n' >&3 && head -1 <&3 | grep -q 200"]
ENTRYPOINT ["sluiced"]
