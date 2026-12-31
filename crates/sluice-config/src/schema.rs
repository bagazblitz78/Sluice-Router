use serde::{Deserialize, Serialize};
use sluice_core::{Money, Pricing};
use std::collections::BTreeMap;

macro_rules! section {
    ($(#[$m:meta])* $name:ident { $($(#[$fm:meta])* $f:ident : $t:ty = $d:expr),* $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
        #[serde(deny_unknown_fields, default)]
        pub struct $name { $($(#[$fm])* pub $f: $t),* }
        impl Default for $name {
            fn default() -> Self { Self { $($f: $d),* } }
        }
    };
}

section!(Config {
    server: Server = Default::default(),
    storage: Storage = Default::default(),
    routing: Routing = Default::default(),
    budget: Budget = Default::default(),
    retry: Retry = Default::default(),
    circuit_breaker: Breaker = Default::default(),
    context: Context = Default::default(),
    cache: Cache = Default::default(),
    structured_output: Structured = Default::default(),
    agent: Agent = Default::default(),
    telemetry: Telemetry = Default::default(),
    security: Security = Default::default(),
    coordination: Coordination = Default::default(),
    mcp: Mcp = Default::default(),
    dashboard: Dashboard = Default::default(),
    providers: BTreeMap<String, Provider> = Default::default(),
    models: Vec<ModelRule> = vec![],
    model_overrides: Vec<ModelRule> = vec![],
    aliases: BTreeMap<String, Alias> = Default::default(),
    tenants: BTreeMap<String, Tenant> = Default::default(),
    static_keys: Vec<StaticKey> = vec![],
});

section!(Server {
    listen: String = "127.0.0.1:8787".into(),
    admin_listen: String = "127.0.0.1:8788".into(),
    metrics_listen: String = "127.0.0.1:9091".into(),
    request_timeout_ms: u64 = 120_000,
    max_body_bytes: usize = 8 << 20,
    max_concurrent_requests: usize = 256,
    max_queue_size: usize = 512,
    queue_timeout_ms: u64 = 10_000,
    max_connections: usize = 4096,
    header_read_timeout_ms: u64 = 10_000,
    graceful_shutdown_seconds: u64 = 30,
    /// A client that accepts no data for this long is disconnected.
    slow_client_timeout_ms: u64 = 30_000,
    stream_buffer_events: usize = 64,
    keepalive_seconds: u64 = 15,
    /// 0 selects min(cores, 4).
    worker_threads: usize = 0,
    /// Send X-Sluice-Model/Provider/... response headers.
    diagnostic_headers: bool = true,
    tls: Option<Tls> = None,
});

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    pub cert_path: String,
    pub key_path: String,
    /// When set, clients must present a certificate signed by this CA.
    #[serde(default)]
    pub client_ca_path: Option<String>,
}

section!(Storage {
    backend: String = "sqlite".into(),
    path: String = "./data/sluice.db".into(),
    wal: bool = true,
    /// `full` survives power loss; `normal` survives process crashes only.
    synchronous: Synchronous = Synchronous::Full,
    busy_timeout_ms: u64 = 5_000,
    retention_days: u32 = 30,
    /// Settled ledger rows are kept at least this long.
    ledger_retention_days: u32 = 400,
});

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Synchronous {
    Full,
    Normal,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    Balanced,
    Cheapest,
    LowestLatency,
    HighestQuality,
    BestValue,
    HighestAvailability,
    WeightedRandom,
    WeightedRoundRobin,
    LeastActive,
    LeastCompletionTime,
    SessionAffinity,
    LocalFirst,
    FreeFirst,
    PrivacyFirst,
    Priority,
}

section!(Routing {
    default_model: String = "sluice-auto".into(),
    strategy: Strategy = Strategy::Balanced,
    local_classifier: bool = true,
    allow_capability_downgrade: bool = false,
    session_affinity: bool = true,
    session_affinity_ttl_seconds: u64 = 1800,
    /// Classifications below this confidence are treated one level harder.
    min_confidence: f64 = 0.55,
    /// Minimum quality score per complexity level 0..=6 for alias routing.
    min_quality_by_level: [f64; 7] = [0.0, 0.0, 0.0, 0.3, 0.45, 0.6, 0.7],
    /// Allow a request naming one model to fail over to a different one.
    fallback_for_explicit_model: bool = false,
    weights: Weights = Default::default(),
    canaries: Vec<Canary> = vec![],
});

section!(Weights { cost: f64 = 0.35, quality: f64 = 0.30, latency: f64 = 0.15, reliability: f64 = 0.15, availability: f64 = 0.05 });

section!(Canary {
    name: String = String::new(),
    /// Requests addressed to this alias are eligible.
    alias: String = String::new(),
    model: String = String::new(),
    percent: f64 = 5.0,
    /// tenant | user | session
    hash_by: String = "session".into(),
    min_samples: u64 = 20,
    max_error_rate: f64 = 0.2,
    max_mean_ttft_ms: Option<u64> = None,
    /// Disable after spending this much in total.
    max_cost: Option<Money> = None,
    enabled: bool = true,
});

section!(Alias {
    strategy: Option<Strategy> = None,
    /// Glob patterns over `provider/model`. Empty means every model.
    models: Vec<String> = vec![],
    tags: Vec<String> = vec![],
    min_quality: f64 = 0.0,
    min_context: u64 = 0,
    require: Vec<Capability> = vec![],
    free_only: bool = false,
    local_only: bool = false,
    min_privacy: Option<Privacy> = None,
});

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Tools,
    ParallelTools,
    Streaming,
    JsonMode,
    JsonSchema,
    Vision,
    Audio,
    Reasoning,
    Embeddings,
}

/// How data sent to the model is treated, from weakest to strongest guarantee.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[serde(rename_all = "snake_case")]
pub enum Privacy {
    /// May be retained or used for training.
    #[default]
    Public,
    /// Contractually not used for training.
    NoTraining,
    /// Zero data retention.
    ZeroRetention,
    /// Never leaves infrastructure the operator controls.
    Local,
}

section!(Budget {
    enabled: bool = true,
    currency: String = "USD".into(),
    timezone: String = "UTC".into(),
    hourly_limit: Option<Money> = None,
    daily_limit: Option<Money> = None,
    weekly_limit: Option<Money> = None,
    monthly_limit: Option<Money> = None,
    request_limit: Option<Money> = None,
    session_limit: Option<Money> = None,
    warn_percent: u8 = 80,
    /// Reserve against a provable token bound instead of an estimate.
    strict: bool = true,
    allow_unknown_pricing: bool = false,
    free_only: bool = false,
    /// Output cap sent upstream when the client does not specify one.
    default_max_output_tokens: u64 = 4096,
    /// Billing ceiling assumed per image in strict mode.
    image_token_bound: u64 = 6_000,
    reservation_ttl_seconds: u64 = 900,
    uncertain: UncertainPolicy = UncertainPolicy::Hold,
    limits: Vec<LimitRule> = vec![],
});

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UncertainPolicy {
    /// Keep the reservation until an operator reconciles it.
    Hold,
    /// Convert expired uncertain reservations into charges for the full amount.
    ChargeMax,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Global,
    Tenant,
    Team,
    Project,
    User,
    ApiKey,
    Session,
    Conversation,
    Provider,
    Model,
    Request,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Window {
    Hour,
    Day,
    Week,
    Month,
    Total,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    Cost,
    InputTokens,
    OutputTokens,
    CachedTokens,
    ReasoningTokens,
    TotalTokens,
    ToolResultTokens,
}

/// `limit` is a decimal amount for `cost` and an integer for token metrics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LimitRule {
    pub scope: Scope,
    /// Specific entity, or `*` to give every entity its own allowance.
    #[serde(default = "star")]
    pub id: String,
    pub window: Window,
    #[serde(default = "cost")]
    pub metric: Metric,
    pub limit: String,
    /// Soft limits only warn.
    #[serde(default = "yes")]
    pub hard: bool,
}
fn star() -> String {
    "*".into()
}
fn cost() -> Metric {
    Metric::Cost
}
fn yes() -> bool {
    true
}

section!(Retry {
    max_attempts: u32 = 3,
    initial_backoff_ms: u64 = 250,
    max_backoff_ms: u64 = 5_000,
    jitter: bool = true,
    respect_retry_after: bool = true,
    /// Wait at most this long for a Retry-After when nothing else is eligible.
    max_retry_after_wait_ms: u64 = 5_000,
    /// Retries may not exceed this share of recent requests (plus a small floor).
    budget_ratio: f64 = 0.2,
    hedging_enabled: bool = false,
    hedge_delay_ms: u64 = 2_000,
    /// Never hedge when one attempt could cost more than this.
    hedge_max_cost: Money = Money(10_000_000),
});

section!(Breaker {
    enabled: bool = true,
    failure_threshold: u32 = 5,
    window_seconds: u64 = 60,
    cooldown_seconds: u64 = 30,
    /// Consecutive trips double the cooldown up to this ceiling.
    max_cooldown_seconds: u64 = 600,
    half_open_requests: u32 = 2,
    /// Completed streams slower than this count as failures. 0 disables.
    min_tokens_per_second: f64 = 0.0,
});

section!(Context {
    enabled: bool = true,
    deduplicate: bool = true,
    dedupe_threshold: f64 = 0.60,
    compact_threshold: f64 = 0.75,
    summarize_threshold: f64 = 0.85,
    emergency_threshold: f64 = 0.95,
    /// Most recent messages that are never altered.
    keep_recent_messages: usize = 8,
    external_summarization: bool = false,
    summarization_model: String = "sluice-cheap".into(),
});

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CacheBackend {
    Memory,
    Sqlite,
    Redis,
}

section!(Cache {
    enabled: bool = true,
    /// `sqlite` and `redis` add a second level behind the memory cache.
    backend: CacheBackend = CacheBackend::Memory,
    max_memory_mb: usize = 32,
    max_entry_bytes: usize = 256 << 10,
    ttl_seconds: u64 = 300,
    /// Only cache requests with temperature = 0 unless the client opts in.
    require_deterministic: bool = true,
    coalesce: bool = true,
    semantic_enabled: bool = false,
    semantic_threshold: f64 = 0.97,
});

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StructuredStream {
    /// Hold output until it validates, then stream it.
    Buffer,
    /// Stream immediately; end with an error event if validation fails.
    ValidateAtEnd,
}

section!(Structured {
    validate: bool = true,
    deterministic_repair: bool = true,
    max_model_repairs: u32 = 1,
    stream_mode: StructuredStream = StructuredStream::ValidateAtEnd,
    validate_tool_arguments: bool = true,
});

section!(Agent {
    session_headers: Vec<String> = ["x-sluice-session-id", "x-session-id", "x-opencode-session", "x-session-affinity"].map(String::from).to_vec(),
    max_tracked_sessions: usize = 10_000,
    escalate_after_failures: u32 = 2,
    escalation_cooldown_seconds: u64 = 120,
    /// Identical consecutive tool calls that count as no progress.
    repeated_tool_call_limit: u32 = 5,
    /// Gateway-mode limits are off (0) unless configured.
    gateway_max_tool_calls: u32 = 0,
    gateway_block_on_no_progress: bool = false,
    /// Managed agent mode: Sluice owns a bounded loop.
    managed_enabled: bool = false,
    max_iterations: u32 = 16,
    max_tool_calls: u32 = 64,
    max_run_seconds: u64 = 900,
    max_run_cost: Money = Money(500_000_000),
    /// Alias used per task phase in managed mode, and for auto routing hints.
    phase_models: BTreeMap<String, String> = Default::default(),
});

section!(Telemetry {
    enabled: bool = true,
    prometheus: bool = true,
    log_format: String = "json".into(),
    log_level: String = "info".into(),
    capture_prompts: bool = false,
    capture_responses: bool = false,
    /// OTLP/HTTP base endpoint, e.g. http://127.0.0.1:4318
    otlp_endpoint: Option<String> = None,
    otlp_sample_ratio: f64 = 1.0,
    span_queue: usize = 2048,
    /// Append audit entries as JSON lines for SIEM collection.
    audit_export_path: Option<String> = None,
});

section!(Security {
    require_api_key: bool = true,
    allow_insecure_tls: bool = false,
    admin_auth_required: bool = true,
    /// CIDR-free exact IPs or prefixes ending in `.`/`:`; empty allows all.
    ip_allowlist: Vec<String> = vec![],
    /// Peers whose X-Forwarded-For header is believed.
    trusted_proxies: Vec<String> = vec![],
    requests_per_minute_per_key: u32 = 0,
    requests_per_minute_per_user: u32 = 0,
    requests_per_minute_per_tenant: u32 = 0,
    max_concurrency_per_key: u32 = 0,
    max_failed_auth_per_minute: u32 = 60,
    oidc: Option<Oidc> = None,
});

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Oidc {
    pub issuer: String,
    pub audience: String,
    /// Defaults to `<issuer>/.well-known/openid-configuration` discovery.
    #[serde(default)]
    pub jwks_url: Option<String>,
    #[serde(default = "claim_tenant")]
    pub tenant_claim: String,
    #[serde(default = "claim_role")]
    pub role_claim: String,
    #[serde(default)]
    pub default_tenant: Option<String>,
}
fn claim_tenant() -> String {
    "tenant".into()
}
fn claim_role() -> String {
    "sluice_role".into()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CoordinationMode {
    /// One gateway process owns the SQLite file.
    Single,
    /// Replicas share budgets, rate limits, and freezes through Redis.
    Redis,
}

section!(Coordination {
    mode: CoordinationMode = CoordinationMode::Single,
    redis_url_env: String = "SLUICE_REDIS_URL".into(),
    key_prefix: String = "sluice".into(),
    timeout_ms: u64 = 500,
    /// Stable replica name; defaults to the hostname.
    replica_id: Option<String> = None,
    /// Require this many Redis replicas to acknowledge each reservation.
    wait_replicas: u32 = 0,
});

section!(Dashboard { enabled: bool = true });

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    OpenaiCompatible,
    Openai,
    OpenaiResponses,
    Anthropic,
    Gemini,
    Ollama,
    Openrouter,
    Ninerouter,
    LlamaCpp,
    Vllm,
}

section!(Provider {
    r#type: ProviderKind = ProviderKind::OpenaiCompatible,
    base_url: String = String::new(),
    /// Name of the environment variable holding the key. Never the key itself.
    api_key_env: Option<String> = None,
    /// Additional credentials used when the first is exhausted.
    api_key_envs: Vec<String> = vec![],
    /// Require a credential even if `api_key_env` is unset in the environment.
    api_key_optional: bool = false,
    enabled: bool = true,
    discover_models: bool = false,
    discovery_ttl_seconds: u64 = 900,
    /// Only discovered IDs matching one of these globs are registered.
    discover_include: Vec<String> = vec!["*".into()],
    /// Accept prices reported by the discovery endpoint as authoritative.
    trust_discovered_pricing: bool = false,
    timeout_ms: u64 = 120_000,
    connect_timeout_ms: u64 = 5_000,
    ttft_timeout_ms: u64 = 60_000,
    idle_timeout_ms: u64 = 60_000,
    max_concurrency: usize = 32,
    max_idle_connections: usize = 16,
    /// Attempts Sluice makes against this provider per request. Set to 1 when
    /// the upstream (such as 9Router) already retries internally.
    max_attempts: u32 = 2,
    headers: BTreeMap<String, String> = Default::default(),
    /// Extra request fields passed to an OpenAI-compatible server unchecked.
    /// Do not list fields that select models or paid features.
    forward_params: Vec<String> = vec![],
    ca_cert_path: Option<String> = None,
    proxy_url: Option<String> = None,
    allow_insecure_http: bool = false,
    http2_prior_knowledge: bool = false,
    local: bool = false,
    residency: Option<String> = None,
    privacy: Privacy = Privacy::Public,
    /// Cheap authenticated GET used for health checks; defaults to the model list.
    health_check_seconds: u64 = 0,
});

/// Declares a model (`[[models]]`, exact id) or patches matching ones
/// (`[[model_overrides]]`, glob id). Later rules win.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct ModelRule {
    /// `provider/upstream-model-id`, or a glob over that form.
    #[serde(alias = "match")]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Alternative client-visible names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Pricing>,
    /// Shorthand for all-zero pricing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free: Option<bool>,
    /// Replaces the full capability set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<Capability>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coding: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reliability: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy: Option<Privacy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

section!(Tenant {
    display_name: String = String::new(),
    enabled: bool = true,
    /// Globs over `provider/model`; deny wins.
    allow_models: Vec<String> = vec!["*".into()],
    deny_models: Vec<String> = vec![],
    min_privacy: Privacy = Privacy::Public,
    residency: Vec<String> = vec![],
    free_only: bool = false,
    requests_per_minute: Option<u32> = None,
    cache: bool = true,
    /// Categories of high-risk work this tenant may not send.
    max_risk: Option<String> = None,
});

/// Key declared in configuration by hash, for replicas that share a config.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StaticKey {
    pub id: String,
    /// Output of `sluice key hash`, the SHA-256 of the full key.
    pub sha256: String,
    #[serde(default = "default_tenant")]
    pub tenant: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default)]
    pub user: Option<String>,
}
fn default_tenant() -> String {
    "default".into()
}
fn default_role() -> String {
    "developer".into()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum McpDefault {
    Deny,
    Allow,
}

section!(Mcp {
    enabled: bool = false,
    default_policy: McpDefault = McpDefault::Deny,
    require_destructive_approval: bool = true,
    approval_ttl_seconds: u64 = 900,
    /// Path of the `sluiced` binary to run as the isolated broker.
    broker_path: Option<String> = None,
    servers: BTreeMap<String, McpServer> = Default::default(),
});

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    Stdio,
    StreamableHttp,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ToolRisk {
    ReadOnly,
    LowRiskMutation,
    Sensitive,
    Destructive,
    Privileged,
}

section!(McpServer {
    transport: McpTransport = McpTransport::Stdio,
    command: Vec<String> = vec![],
    url: Option<String> = None,
    enabled: bool = true,
    allow_tools: Vec<String> = vec![],
    deny_tools: Vec<String> = vec![],
    /// Risk per tool. Undeclared tools are treated as `sensitive`; hints
    /// supplied by the server are untrusted and ignored.
    risk: BTreeMap<String, ToolRisk> = Default::default(),
    /// Tenants and roles that may call this server. Empty means all.
    tenants: Vec<String> = vec![],
    users: Vec<String> = vec![],
    roles: Vec<String> = vec![],
    timeout_ms: u64 = 30_000,
    max_result_bytes: usize = 256 << 10,
    /// Environment variable names copied from the gateway into the tool.
    env_from: Vec<String> = vec![],
    /// Environment variable holding a bearer token for HTTP servers.
    bearer_env: Option<String> = None,
    sandbox: Sandbox = Default::default(),
});

section!(Sandbox {
    /// Run under bubblewrap. Disabling this keeps resource limits only.
    isolate: bool = true,
    network: bool = false,
    working_dir: Option<String> = None,
    read_only_paths: Vec<String> = vec![],
    writable_paths: Vec<String> = vec![],
    cpu_seconds: u64 = 60,
    memory_mb: u64 = 512,
    max_processes: u64 = 64,
    max_file_mb: u64 = 64,
});
