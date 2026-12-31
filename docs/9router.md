# 9Router

9Router serves an OpenAI-compatible API, normally at `http://127.0.0.1:20128/v1`. Sluice treats it as one provider with many models.

```toml
[providers.ninerouter]
type = "ninerouter"
base_url = "http://127.0.0.1:20128/v1"
api_key_env = "NINEROUTER_API_KEY"
discover_models = true
max_attempts = 1
```

- **`max_attempts = 1`** matters. 9Router retries and rotates accounts itself; three Sluice attempts times its own would multiply load. Sluice still fails over to other models.
- **Prices.** 9Router's model list has none. In strict mode a model with an unknown price is refused, so declare each one:

  ```toml
  [[model_overrides]]
  match = "ninerouter/*-free"
  free = true
  context_window = 128000
  capabilities = ["tools", "streaming"]
  ```

  Only mark a route free if you have confirmed it on your account. Sluice cannot detect a wrong declaration in advance, although it records any cost the provider reports.
- **Quotas.** A 429 or quota error pauses that model for the time the provider states, and routing moves on. Sluice does not work around provider limits.
- **Never paying by surprise.** `budget.free_only = true`, a tenant's `free_only`, or `sluice key create --free-only` refuse paid models even when every free one is exhausted.

| Where they run | `base_url` |
| --- | --- |
| Both on the host | `http://127.0.0.1:20128/v1` |
| Sluice in Docker, 9Router on the host | `http://host.docker.internal:20128/v1`, `allow_insecure_http = true`, and 9Router listening beyond loopback |
| Both in one Compose project | `http://<service>:20128/v1` and `allow_insecure_http = true` |

**Unverified:** no 9Router server was running where Sluice was built, so this has been tested only against a mock with the same API.
