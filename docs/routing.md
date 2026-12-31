# Routing

Each request is classified locally in microseconds (category, complexity 0-6, risk), ineligible models are removed, and the rest are ranked. Nothing is sent to an external classifier.

```sh
sluice route test "Refactor this module and fix the race"   # calls no provider, spends nothing
sluice route simulate requests.jsonl
```

## Aliases

| Alias | Behaviour |
| --- | --- |
| `sluice-auto` | The default strategy |
| `sluice-fast`, `sluice-cheap`, `sluice-smart`, `sluice-balanced` | Lowest latency, cheapest, highest quality, weighted |
| `sluice-coder` | Best value among models tagged `coding`, or all models if none is tagged |
| `sluice-reasoning`, `sluice-agent` | Requires reasoning, or tool support |
| `sluice-long-context` | At least 128,000 tokens |
| `sluice-free`, `sluice-local`, `sluice-private` | Only free, only local, or at least `no_training` privacy |

Redefine any of these, or add your own, under `[aliases.<name>]`.

## Eligibility

These are absolute; no strategy overrides them: tenant and key permissions, provider and model enabled, required capabilities, privacy and residency, free-only rules, known price in strict mode, output size, context window, minimum quality for the task's level, the per-request limit, and open breakers or cooldowns.

`allow_capability_downgrade` stays off by default, so a request for tools or JSON Schema never lands on a model without them, including during failover.

## When nothing is eligible

| Status | Code | Meaning |
| --- | --- | --- |
| 422 | `no_eligible_model` | Configuration cannot serve this. Retrying will not help |
| 503 | `models_unavailable` | Suitable models exist but are paused or disabled. `Retry-After` is set when known |
| 429 | `rate_limited` | Every suitable model is out of quota |

`sluice route test` and the dashboard's simulator list each exclusion and its reason.

## Ranking

`balanced` uses `[routing.weights]`: cost, quality, latency, reliability, availability. Quality scores are yours to set (`quality`, `coding`, `reasoning_score`); an unset one counts as 0.5. Latency and reliability are measured. The other strategies are listed under `routing.strategy` in the [configuration reference](configuration.md).

Naming a model directly uses only that model unless `fallback_for_explicit_model` is on.

## Canaries

`[[routing.canaries]]` sends a percentage of an alias to a new model, consistently per session, user, or tenant. It switches itself off on a high error rate, slow first token, or reaching `max_cost`.
