# Security

Please report vulnerabilities privately to the maintainers, not in a public issue.

## Assets and boundaries

Provider credentials, the budget, prompts and responses, tenant separation, and the machine itself.

```mermaid
flowchart LR
  C[Clients: untrusted] -->|API key, OIDC, mTLS| G[Gateway process]
  O[Operators] -->|admin key, loopback| G
  G -->|credentials attached here only| P[Providers: untrusted output]
  G -->|empty environment| B[Tool broker] --> T[Sandboxed tools: untrusted]
  G --- D[(SQLite and key files)]
```

## Threats and controls

| Threat | Control | Remaining risk |
| --- | --- | --- |
| Stolen client key | 256-bit keys stored as SHA-256 hashes, with expiry, immediate revocation, rotation, limits, scopes, IP allowlist | Usable until revoked |
| Tenant reads another's data | Tenant comes only from the credential; included in cache keys, sessions, traces, approvals | Defects; tests cover the cache, traces, and management API |
| Overspending | Worst-case reservation before dispatch, bounded retries, price-changing fields refused | Wrong prices in configuration; see [distributed mode](docs/distributed.md) |
| Provider key leaks | Read from the environment, never logged or shown, not passed to tools, removed from errors | Anyone who can read the process environment |
| Prompt injection triggers a tool | Default deny, allowlists, configured risk, approval bound to exact arguments, changed schemas blocked | An approved or low-risk tool can still be misused |
| Malicious tool server | Sandbox without network, resource and output limits | Kernel exploits; `isolate = false` |
| Request forgery against providers or MCP | Destinations come only from configuration; redirects are not followed; plain HTTP needs opt-in off loopback | Operators can configure internal addresses |
| Attack on the dashboard through a browser | Loopback bind, bearer token instead of cookies, strict CSP, origin and host checks | Malware on the operator's machine |
| Resource exhaustion | Limits on bodies, headers, connections, concurrency, queues, buffers, and slow clients | Volumetric attacks need upstream protection |
| Log or audit tampering | Signed chain | Attacker holding the database and its key |

## Defaults

API keys are required, listeners bind to loopback, and prompt capture and MCP are off. There is no default password: `sluice init` prints a random admin key once.

## Hardening

Expose only port 8787, through TLS. Use separate keys per client and give each the lowest role. Set limits at the provider as well. Keep the data directory at mode 0700. Restrict who can change the configuration, because it decides where credentials are sent.

Not done: an external audit, fuzzing, and a dependency advisory scan (`cargo deny` runs in CI but was not available where this was built).
