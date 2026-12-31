# Sluice

*Intelligent routing. Controlled spending. Predictable AI.*

Sluice is a self-hosted gateway that sits between AI clients and model providers. Clients speak the OpenAI or Anthropic API to it; it picks a model, enforces hard spending limits before any request leaves, fails over safely, and records why each decision was made. It is two Rust binaries and a SQLite file: no Redis, PostgreSQL, message broker, or external classifier is needed.

**Status:** 0.1, not yet used in production. No live provider has been tested; see [PROJECT_STATUS.md](PROJECT_STATUS.md) for what is verified and how.

```mermaid
flowchart LR
  C[OpenCode, SDKs, curl] --> A[Auth and limits] --> R[Classify and route] --> B[Reserve budget] --> P[Provider adapter] --> U[(9Router, Ollama, OpenAI, Anthropic, Gemini, ...)]
  P --> S[Stream and validate] --> L[Settle and trace] --> C
  A -. tools .-> G[Policy gate and approvals] --> K[Sandboxed MCP servers]
```

## Quick start

Requires Rust stable and a C compiler.

```sh
cargo build --release
export PATH="$PWD/target/release:$PATH"
mkdir my-gateway && cd my-gateway
sluice init                       # writes sluice.toml and prints the first admin key once
export NINEROUTER_API_KEY=...     # whatever your providers need
sluice doctor
sluice serve
```

```sh
curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $SLUICE_API_KEY" -H "Content-Type: application/json" \
  -d '{"model": "sluice-auto", "messages": [{"role": "user", "content": "Hello"}]}'
```

The dashboard is at <http://127.0.0.1:8788>. Sign in with an admin key.

| Port | Purpose | Default bind |
| --- | --- | --- |
| 8787 | Client API | localhost |
| 8788 | Management API and dashboard | localhost |
| 9091 | Prometheus metrics and health | localhost |

## Documentation

| | |
| --- | --- |
| [Clients](docs/clients.md) | curl, OpenAI SDKs, Anthropic API, embeddings |
| [OpenCode](docs/opencode.md) and [9Router](docs/9router.md) | Coding-agent setup and free-model routing |
| [Configuration](docs/configuration.md) | Every setting and default |
| [Routing](docs/routing.md) | Aliases, strategies, eligibility, canaries |
| [Budgets](docs/budgets.md) | Reservations, unresolved charges, freezing |
| [Reliability](docs/reliability.md) | Retries, failover, breakers, streaming, structured output, cache, context |
| [Tools and agents](docs/mcp.md) | MCP gateway, sandbox, approvals, managed runs |
| [API](docs/api.md) and [CLI](docs/cli.md) | Endpoints, errors, headers, commands |
| [Deployment](docs/deployment.md) and [distributed mode](docs/distributed.md) | systemd, Docker, Kubernetes, Redis |
| [Observability](docs/observability.md) | Metrics, traces, audit, replay, alerts |
| [Benchmarks](docs/benchmarks.md) | Measurements and method |
| [Limitations](docs/limitations.md) | What Sluice deliberately or currently does not do |
| [Security](SECURITY.md), [architecture](ARCHITECTURE.md), [contributing](CONTRIBUTING.md) | |

Licensed under [Apache-2.0](LICENSE).
