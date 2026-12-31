# Architecture

## Request path

```mermaid
sequenceDiagram
  participant C as Client
  participant G as Gateway
  participant D as SQLite or Redis
  participant P as Provider
  C->>G: request
  G->>G: authenticate, validate, admit, classify, compact, check cache, rank
  loop until content arrives, at most 3 attempts
    G->>D: reserve maximum cost (durable)
    G->>P: dispatch
    P-->>G: first content, or a failure to fail over from
  end
  G-->>C: normalized stream
  G->>D: settle actual cost, or keep as unresolved
```

One spawned task owns each request with its permits and reservation. A disconnect cancels it, and it still settles. Every request keeps the configuration snapshot it started with.

## Crates

| Crate | Responsibility |
| --- | --- |
| `sluice-core` | Money, tokens, request model, errors, clock |
| `sluice-config` | Schema, loading, validation |
| `sluice-store` | SQLite: ledger, keys, audit, traces, migrations |
| `sluice-router` | Classification, registry, health, selection, sessions |
| `sluice-provider` | Wire formats, adapters, HTTP client, failure classes |
| `sluice-context` | Compaction, repair, response cache |
| `sluice-tools` | MCP client, policy gate, sandbox broker |
| `sluice-server` | Pipeline, APIs, agents, telemetry, dashboard, Redis coordination |
| `sluice-cli` | `sluice` and `sluiced`, chaos and benchmark commands |
| `sluice-testkit` | Mock provider, load generator, demo MCP server. Used by tests, chaos, and benchmarks only |

## Decisions

| Decision | Reason | Cost |
| --- | --- | --- |
| Reserve the worst case before sending | The only way a limit holds under concurrency and crashes | Refuses some requests that would have fit |
| `synchronous = full` | A reservation survives power loss | About 1.2 ms per request against `normal` on the test machine |
| Settlement is queued, not awaited | It frees budget; losing it leaves the reservation counted, which is safe | Reports wait for the queue |
| One SQLite writer thread with group commit | Serializes budget checks; batches share a disk sync | Ceiling on write throughput |
| Money as integer billionths | Exact and ordered | None noticeable |
| Unknown billing stays counted | A timeout may have been billed | Needs reconciliation |
| No model switch after first content | Two half-answers are worse than an error | Interruptions reach the client |
| Forwarded parameters use an allowlist | Some upstreams accept fields that change model or price | New parameters need `forward_params` |
| Redis loss stops spending | An empty Redis looks like an unused budget | Operator must confirm |
| Tools run in a separate process under bubblewrap | A tool cannot read gateway memory or its environment | Linux only |
| SHA-256 for API keys, not a password hash | Keys are random 256-bit values, so guessing is infeasible | None |
| `ring` for TLS | Builds with only a C compiler | No post-quantum key exchange |
| Dashboard without a framework or build step | Embedded in the binary; strict CSP | Hand-written JavaScript |

## Extending

To add a provider protocol, implement `Adapter` in `crates/sluice-provider/src/adapter.rs`, add its `ProviderKind`, and add cases to `crates/sluice-provider/tests/wire.rs`. After changing the configuration schema, run `scripts/gen-config-docs.py`.
