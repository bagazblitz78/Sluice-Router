# Changelog

## 0.1.0 (unreleased)

First version: gateway, routing, budgets, failover, provider adapters, MCP gateway, managed agents, Redis coordination, CLI, dashboard, deployment files, and documentation.

Fixed during verification:

- Requests could carry upstream-specific fields (`models`, `plugins`, `service_tier`) that changed model or price outside budget control. Forwarded fields are now allowlisted.
- A permanent mismatch returned a retryable 503, so clients retried forever. It is now 422; 503 is kept for temporary conditions.
- `sluice-coder` refused every request unless a model was tagged `coding`.
- Repeated, conflicting MCP routing headers were accepted.
- A freeze set on one replica was enforced everywhere but not shown by the others.
- The dashboard's request rate was capped at about 83 per second.
