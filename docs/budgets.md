# Budgets

Before any request leaves, Sluice reserves the most it could cost against every limit that applies, in one transaction. If one limit lacks room, nothing is sent and the client gets 402 `budget_exceeded`. Concurrent requests therefore cannot overspend together.

In strict mode the maximum is a real upper bound: input is bounded by its byte length, and output by the cap Sluice sends upstream. This means **a request can be refused although its likely cost would fit**. Lower `max_tokens` or `budget.default_max_output_tokens` to reserve less.

| Outcome | What is charged |
| --- | --- |
| Success with usage reported | Actual cost; the rest is released |
| Refused by the provider (4xx, 503, 529) or never connected | Nothing |
| Timeout, disconnect, 500/502/504, or missing usage on a paid model | **Unresolved**: the full reservation stays counted |
| Free model | Zero |

Unresolved charges are held because the provider may have billed them:

```sh
sluice budget reconcile                         # list
sluice budget reconcile rsv_... --amount 0.0123 # true cost
```

`budget.uncertain = "charge_max"` settles them at the maximum automatically instead.

After a crash, reservations in flight are recovered as unresolved.

## Limits

```toml
[budget]
currency = "USD"
timezone = "Asia/Jakarta"   # decides when a day or month begins
daily_limit = "5.00"
request_limit = "0.10"

[[budget.limits]]
scope = "user"              # "*" gives every user a separate allowance
id = "*"
window = "day"
limit = "1.00"
```

Limits can also cover token metrics, and be warnings only with `hard = false`. `sluice budget set` changes them at run time.

`sluice budget freeze` refuses all paid requests at once, across replicas in Redis mode. Free models keep working.

Prices come from your configuration. Sluice enforces what you tell it; wrong prices give wrong totals. Amounts are integers of a billionth of the currency unit, never floating point.
