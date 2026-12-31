# Reliability

## Retries and failover

At most `retry.max_attempts` (3) attempts per request, including failover, under one overall deadline. Waits use exponential backoff with full jitter and honour `Retry-After`. A shared retry allowance (20% of traffic) stops retries from amplifying an outage. Every attempt reserves budget separately.

Failover is invisible only until the first content reaches the client. After that Sluice never switches models: it sends a structured `stream_interrupted` error event, and the partial text is not presented as complete.

Hedging, a second attempt when the first is slow, is off by default because it can cost twice.

## Circuit breakers

Kept per provider, model, and credential. Five failures in a minute open one for 30 seconds, doubling up to ten minutes. Rate limits, quota errors, and rejected credentials start a cooldown instead of counting as failures. `sluice circuit list` shows them.

## Structured output

Responses to `json_schema` requests are validated. Sluice first tries deterministic repair (fences, trailing commas), then at most `max_model_repairs` paid repair calls (1; never more than 2). If it still fails, the client gets an error, never invalid data marked as valid. When streaming, validation happens at the end and a failure replaces the finish event; `stream_mode = "buffer"` holds output until it is valid.

## Response cache

Only exact, deterministic requests (`temperature = 0`) without tools are cached, separately for each tenant, model, and policy version. Identical concurrent requests share one upstream call. Clients can send `Cache-Control: no-store`. Semantic matching exists but is off: it compares word overlap locally and can return an answer to a merely similar question.

## Context

As a conversation approaches the model's window, Sluice removes duplicate content (60%), shortens old tool output (75%), summarizes if you enabled it (85%), and drops the oldest exchanges (95%). System messages, recent messages, and tool call/result pairs are preserved. If the request still does not fit, it is refused rather than cut silently.

## Reloads

`sluice config reload`, `SIGHUP`, or saving the file applies a new configuration. An invalid one is rejected and the old one stays. Streams in progress keep the configuration they started with. Listener addresses, TLS, storage, and coordination need a restart. `sluice config rollback VERSION` restores an earlier version.
