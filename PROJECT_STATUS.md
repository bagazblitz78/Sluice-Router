# Project status

Version 0.1.0, last updated 2026-12-31. Nothing has been deployed or used with a live provider. **This is not a claim of production readiness.**

| Status | Meaning |
| --- | --- |
| COMPLETE | Implemented and exercised by tests or a recorded run |
| PARTIAL | Works, with the stated part missing |
| UNVERIFIED | Implemented, never run against the real thing |
| NOT IMPLEMENTED | Absent |

| Area | Status | Evidence and gaps |
| --- | --- | --- |
| Client APIs (chat, responses, messages, models) | COMPLETE | End-to-end tests; unsupported fields refused |
| Embeddings | PARTIAL | Works; no aliases or failover |
| Classification and routing | COMPLETE | Unit and end-to-end tests. Rules only; no external classifier |
| Provider adapters | UNVERIFIED | Wire tests and mocks cover every protocol. No live provider was called |
| OpenCode | COMPLETE with a mock | OpenCode 2.4.2: streaming, tool round trip, sessions |
| 9Router | UNVERIFIED | No server was available |
| Budgets, ledger, recovery | COMPLETE | Contention, crash, and reconciliation tests; chaos run |
| Redis coordination | PARTIAL | Contention, freeze, and data loss tested on real Redis 7.4. Sentinel, Cluster, and partitions untested |
| Retries, failover, breakers, hedging | COMPLETE | Tests and chaos run |
| Context, cache, structured output | COMPLETE | Tests. Semantic cache is word overlap, not embeddings |
| MCP gateway, sandbox, approvals | PARTIAL | Tests with real bubblewrap processes. Network is all or nothing; tools only |
| Managed agents | COMPLETE | Completion, limits, approval, and resume tested |
| Keys, roles, tenants | COMPLETE | Tests |
| OIDC, TLS, mTLS | COMPLETE | Tests with generated keys and a local JWKS; no real identity provider |
| Configuration reload and rollback | COMPLETE | Tests, including SIGHUP and rejected files |
| CLI | COMPLETE | Integration test of most commands |
| Dashboard | COMPLETE | All 20 pages rendered in Chromium with sample data, light, dark, and mobile. Controls are not covered by automated tests |
| Metrics, OTLP, audit, replay | COMPLETE | OTLP checked against a local collector stub |
| Alerts and Grafana dashboards | UNVERIFIED | Metric names and labels checked against the code; never loaded into Prometheus or Grafana |
| Container image and Compose | COMPLETE | Image built; default and two-replica stacks ran healthy as non-root with a read-only root; a freeze crossed replicas. The proxy and observability profiles were not started. The tool sandbox does not work under Docker's default restrictions, so stdio tools need `isolate = false` or a relaxed profile |
| Kubernetes and Helm | UNVERIFIED | YAML parses. No cluster, `kubectl`, or `helm` was available; the chart was never rendered |
| systemd unit, nginx examples | PARTIAL | `systemd-analyze verify` and `nginx -t` accept them; neither has served traffic |
| CI workflow | UNVERIFIED | Never run |
| Dependency advisories and licences | NOT VERIFIED | `cargo-deny` was unavailable; `deny.toml` is included |
| Performance | PARTIAL | All targets met except p50 added latency with durable storage (about 2 ms against 1 ms). See [benchmarks](docs/benchmarks.md) |
| Long-running stability | UNVERIFIED | No soak test |

## Checks

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` | pass |
| `cargo clippy --workspace --all-targets -- -D warnings` | pass |
| `cargo test --workspace` with Redis | 137 passed, 0 failed |
| `sluice chaos test` | 22 passed, 0 failed |
| `scripts/check-configs.sh` | pass, 12 files |

Known gaps are in [docs/limitations.md](docs/limitations.md); next steps in [NEXT_STEPS.md](NEXT_STEPS.md).
