# Observability

**Metrics** are at `http://127.0.0.1:9091/metrics`, all prefixed `sluice_`. [Prometheus configuration and alerts](../deploy/prometheus) and ten [Grafana dashboards](../deploy/grafana/dashboards) are included; edit the dashboards through `scripts/gen-dashboards.py`. Tenants, users, and sessions are never metric labels.

**Traces.** Each response carries `X-Sluice-Request-ID`. `sluice trace inspect ID` shows classification, exclusions, every attempt, costs, and timings. Set `telemetry.otlp_endpoint` to export spans as OTLP over HTTP. An incoming `traceparent` is continued.

**Logs** are JSON on standard error. Prompts and responses are never logged.

**Audit.** Administrative actions, tool calls, and approvals form a signed chain. `sluice audit verify` detects edits and removals. Someone who holds both the database and `audit.key` can forge it, so for stronger evidence ship `telemetry.audit_export_path` elsewhere.

**Replay.** With `telemetry.capture_prompts = true`, requests are stored encrypted and `sluice replay ID` re-runs routing and validation, optionally against the current configuration. It never contacts a provider or tool.
