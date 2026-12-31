# Distributed mode

With `coordination.mode = "redis"`, replicas share budgets, rate limits, and freezes. Each keeps its own SQLite file as a local ledger.

## Requirements

- One Redis primary with `appendonly yes`, `appendfsync always`, and `maxmemory-policy noeviction`.
- The same configuration file on every replica, including limits. Limits changed through the API affect one replica only.
- `[[static_keys]]` for clients. Keys created with `sluice key create` exist on one replica only.
- Persistent storage per replica, so crashed reservations can be recovered.

`sluice budget show` and `usage` on a replica report that replica's own share; the shared totals that enforce limits are in Redis.

## Failure behaviour

Sluice prefers refusing requests to overspending.

| Event | Result |
| --- | --- |
| Redis unreachable or slow | Paid requests get 503; `/health/ready` fails |
| Redis restarted empty, or lost data | A missing marker is detected and spending stops until you run `sluice budget adopt-redis` on each replica, after checking recent spend |
| Replica crashes | Its reservations stay counted; it resolves them when it returns |
| Failover to a Redis replica | Redis replication is asynchronous, so the latest reservations can be lost **without the marker being lost**. `coordination.wait_replicas = 1` requires acknowledgement first |
| Network partition with two primaries | Writes acknowledged only by the losing side disappear. `wait_replicas` narrows this; set `min-replicas-to-write 1` in Redis as well |

Redis offers no consensus, so the last two rows cannot be fully excluded. Keep a hard limit at the provider too if an overrun would be serious.

Verified: two replicas in one process against a real Redis 7.4 under contention, freezing, and data loss. Sentinel, Cluster, and partitions were not tested.
