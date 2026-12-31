CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;

CREATE TABLE tenants (
  id TEXT PRIMARY KEY, display_name TEXT NOT NULL DEFAULT '', enabled INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE users (
  id TEXT PRIMARY KEY, tenant TEXT NOT NULL REFERENCES tenants(id), display_name TEXT NOT NULL DEFAULT '',
  team TEXT, role TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX users_tenant ON users(tenant);
CREATE TABLE api_keys (
  id TEXT PRIMARY KEY, tenant TEXT NOT NULL REFERENCES tenants(id), user_id TEXT REFERENCES users(id),
  name TEXT NOT NULL DEFAULT '', role TEXT NOT NULL, hash TEXT NOT NULL, options TEXT NOT NULL DEFAULT '{}',
  created_at INTEGER NOT NULL, expires_at INTEGER, revoked_at INTEGER, replaced_by TEXT
) WITHOUT ROWID;
CREATE INDEX api_keys_tenant ON api_keys(tenant);

CREATE TABLE overrides (
  kind TEXT NOT NULL, id TEXT NOT NULL, value TEXT NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY (kind, id)
) WITHOUT ROWID;
CREATE TABLE discovered_models (
  provider TEXT NOT NULL, id TEXT NOT NULL, info TEXT NOT NULL, seen_at INTEGER NOT NULL, PRIMARY KEY (provider, id)
) WITHOUT ROWID;
CREATE TABLE pricing_versions (checksum TEXT PRIMARY KEY, prices TEXT NOT NULL, created_at INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE config_versions (
  version INTEGER PRIMARY KEY AUTOINCREMENT, checksum TEXT NOT NULL, source TEXT NOT NULL, origin TEXT NOT NULL,
  actor TEXT NOT NULL, created_at INTEGER NOT NULL
);

CREATE TABLE budgets (
  id TEXT PRIMARY KEY, scope TEXT NOT NULL, entity TEXT NOT NULL, win TEXT NOT NULL, metric TEXT NOT NULL,
  value INTEGER NOT NULL CHECK (value >= 0), hard INTEGER NOT NULL, created_at INTEGER NOT NULL,
  UNIQUE (scope, entity, win, metric)
) WITHOUT ROWID;

-- One row per dispatched upstream attempt. Never deleted while unresolved.
CREATE TABLE reservations (
  id TEXT PRIMARY KEY,
  request_id TEXT NOT NULL, attempt INTEGER NOT NULL, purpose TEXT NOT NULL,
  tenant TEXT NOT NULL, team TEXT, project TEXT, user_id TEXT, api_key TEXT, session TEXT, conversation TEXT,
  provider TEXT NOT NULL, model TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('held','uncertain','settled','released')),
  pricing TEXT NOT NULL,
  -- Current accounted amounts: the bound while unresolved, the actuals afterwards.
  cost INTEGER NOT NULL, input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
  cached_tokens INTEGER NOT NULL, reasoning_tokens INTEGER NOT NULL, total_tokens INTEGER NOT NULL,
  tool_result_tokens INTEGER NOT NULL,
  reserved_cost INTEGER NOT NULL, estimated INTEGER NOT NULL DEFAULT 0, note TEXT,
  created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, resolved_at INTEGER
) WITHOUT ROWID;
CREATE INDEX reservations_created ON reservations(created_at);
CREATE INDEX reservations_request ON reservations(request_id);
CREATE INDEX reservations_session ON reservations(session) WHERE session IS NOT NULL;
CREATE INDEX reservations_conversation ON reservations(conversation) WHERE conversation IS NOT NULL;
CREATE INDEX reservations_open ON reservations(state, expires_at) WHERE state IN ('held','uncertain');

-- Append-only journal of every state change.
CREATE TABLE ledger (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, reservation_id TEXT NOT NULL REFERENCES reservations(id),
  kind TEXT NOT NULL, cost INTEGER NOT NULL, note TEXT, actor TEXT NOT NULL, at INTEGER NOT NULL
);
CREATE INDEX ledger_reservation ON ledger(reservation_id);
CREATE UNIQUE INDEX ledger_single_final ON ledger(reservation_id) WHERE kind IN ('settle','release');

-- Materialized sums over reservations; always equal to the ledger sum.
CREATE TABLE counters (
  dim TEXT NOT NULL, metric TEXT NOT NULL, win TEXT NOT NULL, win_start INTEGER NOT NULL, win_end INTEGER NOT NULL,
  used INTEGER NOT NULL, held INTEGER NOT NULL, PRIMARY KEY (dim, metric, win, win_start)
) WITHOUT ROWID;

CREATE TABLE requests (
  id TEXT PRIMARY KEY, trace_id TEXT NOT NULL, at INTEGER NOT NULL, tenant TEXT NOT NULL, user_id TEXT, api_key TEXT,
  session TEXT, model TEXT, provider TEXT, status TEXT NOT NULL, error_code TEXT, cost INTEGER NOT NULL,
  input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL, duration_ms INTEGER NOT NULL, ttft_ms INTEGER,
  detail TEXT NOT NULL
) WITHOUT ROWID;
CREATE INDEX requests_at ON requests(at);
CREATE INDEX requests_trace ON requests(trace_id);
CREATE INDEX requests_tenant ON requests(tenant, at);
CREATE TABLE sessions (
  id TEXT NOT NULL, tenant TEXT NOT NULL, first_at INTEGER NOT NULL, last_at INTEGER NOT NULL, requests INTEGER NOT NULL,
  cost INTEGER NOT NULL, tokens INTEGER NOT NULL, model TEXT, state TEXT NOT NULL DEFAULT '{}', PRIMARY KEY (tenant, id)
) WITHOUT ROWID;
CREATE INDEX sessions_last ON sessions(last_at);
CREATE TABLE replay_fixtures (request_id TEXT PRIMARY KEY, tenant TEXT NOT NULL, at INTEGER NOT NULL, sealed BLOB NOT NULL) WITHOUT ROWID;

CREATE TABLE tool_schemas (
  server TEXT NOT NULL, tool TEXT NOT NULL, fingerprint TEXT NOT NULL, definition TEXT NOT NULL, pending_fingerprint TEXT,
  pending_definition TEXT, updated_at INTEGER NOT NULL, PRIMARY KEY (server, tool)
) WITHOUT ROWID;
CREATE TABLE approvals (
  id TEXT PRIMARY KEY, tenant TEXT NOT NULL, user_id TEXT NOT NULL, session TEXT NOT NULL, tool TEXT NOT NULL,
  arguments TEXT NOT NULL, args_hash TEXT NOT NULL, fingerprint TEXT NOT NULL, risk TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending','approved','rejected')),
  max_uses INTEGER NOT NULL DEFAULT 1, uses INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, decided_by TEXT, decided_at INTEGER
) WITHOUT ROWID;
CREATE INDEX approvals_lookup ON approvals(tenant, user_id, session, tool, args_hash);
CREATE TABLE tool_executions (
  id TEXT PRIMARY KEY, tenant TEXT NOT NULL, user_id TEXT NOT NULL, session TEXT NOT NULL, tool TEXT NOT NULL,
  args_hash TEXT NOT NULL, approval_id TEXT, idempotency_key TEXT,
  state TEXT NOT NULL CHECK (state IN ('started','succeeded','failed','uncertain')), result TEXT,
  started_at INTEGER NOT NULL, finished_at INTEGER
) WITHOUT ROWID;
CREATE UNIQUE INDEX tool_idempotency ON tool_executions(tenant, user_id, tool, idempotency_key) WHERE idempotency_key IS NOT NULL;
CREATE INDEX tool_executions_at ON tool_executions(started_at);

CREATE TABLE audit (
  seq INTEGER PRIMARY KEY, at INTEGER NOT NULL, actor TEXT NOT NULL, tenant TEXT NOT NULL, action TEXT NOT NULL,
  target TEXT NOT NULL, detail TEXT NOT NULL, key_id TEXT NOT NULL, mac TEXT NOT NULL
);
CREATE TABLE cache_entries (key TEXT PRIMARY KEY, value BLOB NOT NULL, expires_at INTEGER NOT NULL) WITHOUT ROWID;
CREATE INDEX cache_expiry ON cache_entries(expires_at);

-- Checkpoints of managed agent runs; `sealed` holds the encrypted conversation.
CREATE TABLE agent_runs (
  id TEXT PRIMARY KEY, tenant TEXT NOT NULL, user_id TEXT NOT NULL, status TEXT NOT NULL, detail TEXT NOT NULL,
  sealed BLOB NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX agent_runs_updated ON agent_runs(updated_at);
