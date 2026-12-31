# API

The machine-readable description is at `/openapi.json` on the client port and the same path on the management port.

## Client API (8787)

Authenticate with `Authorization: Bearer KEY` or `x-api-key: KEY`.

| Endpoint | |
| --- | --- |
| `POST /v1/chat/completions` | OpenAI Chat Completions |
| `POST /v1/responses` | OpenAI Responses, without stored conversations |
| `POST /v1/messages` | Anthropic Messages |
| `POST /v1/embeddings` | Embeddings; exact model names only |
| `GET /v1/models`, `/v1/models/{model}` | Models and aliases this key may use |
| `POST /mcp` | Tool gateway |
| `POST /v1/agent/runs`, `GET /v1/agent/runs/{id}`, `POST .../resume` | Managed agents |
| `GET /health/live`, `/health/ready`, `/version` | No authentication |

Parameters Sluice cannot honour are refused, not ignored: 400 `unsupported_feature`, or 422 when no eligible provider accepts them. That includes fields which would let an upstream choose another model or charge extra (`models`, `plugins`, `best_of`, non-default `service_tier`). `providers.<name>.forward_params` permits further fields for an OpenAI-compatible server.

Response headers: `X-Sluice-Request-ID` always, plus `-Model`, `-Provider`, `-Cache`, `-Routing-Time`, and `-Config-Version` unless `server.diagnostic_headers = false`.

### Errors

```json
{"error": {"code": "budget_exceeded", "type": "insufficient_quota", "message": "...", "param": null, "request_id": "req_...", "retryable": false}}
```

`/v1/messages` uses Anthropic's error shape. Decide on `code` and `retryable`, not on the message.

| Status | Codes |
| --- | --- |
| 400 | `invalid_request`, `context_length_exceeded`, `unsupported_feature` |
| 401, 403, 404, 409, 413 | `unauthenticated`; `permission_denied`, `tool_denied`, `approval_required`; `not_found`; `conflict`; `payload_too_large` |
| 402 | `budget_exceeded`, `spending_frozen` |
| 422 | `no_eligible_model`, `schema_validation_failed`, `agent_limit_reached` |
| 429 | `rate_limited` |
| 502, 504 | `upstream_error`, `stream_interrupted`; `upstream_timeout` |
| 503 | `models_unavailable`, `overloaded`, `storage_unavailable`, `shutting_down` |

## Management API (8788, `/admin/v1`)

| Role | Can |
| --- | --- |
| `super_admin` | Everything |
| `operator` | Operate providers, budgets, configuration; read; approve tools; send requests |
| `tenant_admin` | Manage users and keys, approve tools, and read, within one tenant |
| `developer` | Send requests and call tools |
| `auditor` | Read, and verify the audit log |
| `viewer` | Read |

Only `super_admin` and `operator` see across tenants.

Operations:

| Operation | Permission | |
| --- | --- | --- |
| `GET /overview` | Read | Dashboard summary |
| `GET /system` | Read | Process, storage, and coordination health |
| `GET /whoami` | Any | The calling identity |
| `GET /providers` | Read | List providers |
| `POST /providers` | Operate | Add a provider to the configuration file |
| `GET /providers/{name}` | Read | Inspect a provider |
| `POST /providers/{name}/test` | Operate | Check connectivity by listing models; no tokens are spent |
| `POST /providers/{name}/discover` | Operate | Refresh the provider's model list |
| `POST /providers/{name}/enable` | Operate | Allow requests to a provider |
| `POST /providers/{name}/disable` | Operate | Stop sending requests to a provider |
| `GET /models` | Read | List models with live statistics |
| `GET /models/inspect` | Read | Inspect one model (?id=) |
| `POST /models/enable` | Operate | Allow requests to a model |
| `POST /models/disable` | Operate | Stop sending requests to a model |
| `POST /models/benchmark` | Operate | Send small prompts to a model. Spends budget |
| `GET /keys` | Manage | List API keys (never their secrets) |
| `POST /keys` | Manage | Create an API key; the secret is shown once |
| `POST /keys/{id}/revoke` | Manage | Revoke an API key immediately |
| `POST /keys/{id}/rotate` | Manage | Issue a replacement key; the old one lasts for grace_seconds |
| `GET /users` | Manage | List users |
| `POST /users` | Manage | Create or update a user |
| `GET /tenants` | Read | List tenants |
| `POST /tenants` | Platform | Create or update a tenant |
| `GET /routing` | Read | Routing settings, aliases, and canary results |
| `POST /routing/simulate` | Read | Explain routing for a prompt or request without calling a provider |
| `POST /routing/canaries/{name}/reset` | Operate | Re-enable a canary that was disabled automatically |
| `GET /policies` | Read | Tenant policies and security settings in force |
| `GET /budgets` | Read | Budget limits with current use |
| `POST /budgets` | Operate | Create or replace a limit |
| `DELETE /budgets/{id}` | Operate | Remove a limit created through the API |
| `POST /budgets/freeze` | Operate | Refuse all paid requests at once |
| `POST /budgets/unfreeze` | Operate | Allow paid requests again |
| `GET /budgets/unresolved` | Operate | Reservations whose final cost is unknown |
| `POST /budgets/reconcile/{id}` | Operate | Set the true cost of an unresolved reservation; omit amount to release it |
| `POST /budgets/verify` | Operate | Compare budget counters with the ledger |
| `POST /budgets/adopt-redis` | Platform | Accept Redis state after data loss, once reviewed |
| `GET /pricing` | Read | Prices in force |
| `GET /pricing/history` | Read | Every price list ever in force |
| `GET /usage` | Read | Ledger totals (?group=model or provider or tenant or user or api_key or purpose or day or total&from&to in ms) |
| `GET /costs` | Read | Cost report by model, provider, tenant, and purpose |
| `GET /sessions` | Read | Recent sessions |
| `GET /requests` | Read | Recent requests (?status&before&limit) |
| `GET /requests/live` | Read | Requests in progress |
| `GET /traces/{id}` | Read | Full trace of one request, by request ID |
| `GET /replay` | Read | Requests that can be replayed |
| `POST /replay/{id}` | Read | Re-run routing for a recorded request without contacting providers (?against=current or recorded) |
| `GET /cache` | Read | Response cache statistics |
| `POST /cache/clear` | Operate | Empty the response cache |
| `GET /circuits` | Read | Circuit breakers and cooldowns |
| `POST /circuits/reset` | Operate | Close a breaker and clear its cooldown (body: key) |
| `GET /mcp/servers` | Read | Configured MCP servers |
| `GET /mcp/servers/{name}` | Operate | Connect to an MCP server and list its tools |
| `POST /mcp/servers/{name}/accept` | Operate | Accept a tool's changed schema after review (body: tool) |
| `GET /mcp/approvals` | ApproveTools | Tool calls awaiting or past approval |
| `POST /mcp/approvals/{id}/approve` | ApproveTools | Approve one exact invocation |
| `POST /mcp/approvals/{id}/reject` | ApproveTools | Reject an invocation |
| `GET /config` | Operate | Active configuration with sensitive values masked |
| `GET /config/history` | Operate | Configuration versions |
| `POST /config/validate` | Operate | Validate TOML without applying it (body: toml) |
| `PUT /config` | Operate | Validate, save, and apply new TOML (body: toml) |
| `POST /config/reload` | Operate | Re-read the configuration file |
| `POST /config/rollback/{version}` | Operate | Restore an earlier configuration version |
| `GET /audit` | Audit | Audit log (?before&limit) |
| `POST /audit/verify` | Audit | Verify the audit chain's signatures |
| `POST /audit/rotate-key` | Platform | Start signing with a new audit key |
