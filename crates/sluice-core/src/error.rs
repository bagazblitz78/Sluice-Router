//! Client-facing errors and the provider failure taxonomy.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    InvalidRequest,
    Unauthenticated,
    PermissionDenied,
    NotFound,
    Conflict,
    PayloadTooLarge,
    RateLimited,
    Overloaded,
    BudgetExceeded,
    SpendingFrozen,
    /// Nothing configured can serve this; retrying will not help.
    NoEligibleModel,
    /// Suitable models exist but are paused, disabled, or failing.
    ModelsUnavailable,
    ContextLengthExceeded,
    UnsupportedFeature,
    SchemaValidationFailed,
    ApprovalRequired,
    ToolDenied,
    AgentLimitReached,
    UpstreamError,
    UpstreamTimeout,
    StreamInterrupted,
    StorageUnavailable,
    ShuttingDown,
    Internal,
}

impl ErrorKind {
    pub fn status(self) -> u16 {
        use ErrorKind::*;
        match self {
            InvalidRequest | ContextLengthExceeded | UnsupportedFeature => 400,
            Unauthenticated => 401,
            BudgetExceeded | SpendingFrozen => 402,
            PermissionDenied | ToolDenied | ApprovalRequired => 403,
            NotFound => 404,
            Conflict => 409,
            PayloadTooLarge => 413,
            SchemaValidationFailed | AgentLimitReached | NoEligibleModel => 422,
            RateLimited => 429,
            Internal => 500,
            UpstreamError | StreamInterrupted => 502,
            ModelsUnavailable | Overloaded | StorageUnavailable | ShuttingDown => 503,
            UpstreamTimeout => 504,
        }
    }

    pub fn code(self) -> String {
        serde_json::to_value(self).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
    }

    /// Error `type`, following the OpenAI vocabulary where one exists.
    pub fn type_name(self) -> &'static str {
        match self.status() {
            400 | 404 | 409 | 413 | 422 => "invalid_request_error",
            401 => "authentication_error",
            402 => "insufficient_quota",
            403 => "permission_error",
            429 => "rate_limit_error",
            _ => "server_error",
        }
    }

    pub fn retryable(self) -> bool {
        use ErrorKind::*;
        matches!(
            self,
            RateLimited
                | Overloaded
                | ModelsUnavailable
                | UpstreamError
                | UpstreamTimeout
                | StreamInterrupted
                | StorageUnavailable
                | ShuttingDown
        )
    }
}

/// An error safe to show to clients. Never put secrets or prompt text in it.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct GatewayError {
    pub kind: ErrorKind,
    pub message: String,
    pub retry_after_s: Option<u64>,
    pub details: Option<Box<Value>>,
}

impl GatewayError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), retry_after_s: None, details: None }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidRequest, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, message)
    }
    pub fn not_found(what: impl std::fmt::Display) -> Self {
        Self::new(ErrorKind::NotFound, format!("{what} not found"))
    }
    pub fn retry_after(mut self, s: Option<u64>) -> Self {
        self.retry_after_s = s;
        self
    }
    pub fn details(mut self, v: Value) -> Self {
        self.details = Some(Box::new(v));
        self
    }
    pub fn body(&self, request_id: &str) -> Value {
        let mut e = json!({
            "code": self.kind.code(),
            "type": self.kind.type_name(),
            "message": self.message,
            "param": null,
            "request_id": request_id,
            "retryable": self.kind.retryable(),
        });
        if let Some(s) = self.retry_after_s {
            e["retry_after_seconds"] = json!(s);
        }
        if let Some(d) = &self.details {
            e["details"] = (**d).clone();
        }
        json!({ "error": e })
    }
}

/// Why an upstream attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    MissingCredential,
    InvalidCredential,
    ModelUnavailable,
    Outage,
    ConnectFailed,
    DnsFailed,
    TlsFailed,
    Timeout,
    RateLimited,
    QuotaExhausted,
    CreditExhausted,
    UnsupportedCapability,
    ContextExceeded,
    BadRequest,
    Malformed,
    Interrupted,
    Cancelled,
}

impl FailureClass {
    /// Whether another model or a later attempt could reasonably succeed.
    pub fn failover(self) -> bool {
        !matches!(self, Self::BadRequest | Self::Cancelled)
    }
    /// Whether this says something about the health of the provider or model.
    pub fn trips_breaker(self) -> bool {
        use FailureClass::*;
        matches!(self, Outage | ConnectFailed | DnsFailed | TlsFailed | Timeout | Malformed | Interrupted)
    }
    pub fn as_str(self) -> &'static str {
        use FailureClass::*;
        match self {
            MissingCredential => "missing_credential",
            InvalidCredential => "invalid_credential",
            ModelUnavailable => "model_unavailable",
            Outage => "outage",
            ConnectFailed => "connect_failed",
            DnsFailed => "dns_failed",
            TlsFailed => "tls_failed",
            Timeout => "timeout",
            RateLimited => "rate_limited",
            QuotaExhausted => "quota_exhausted",
            CreditExhausted => "credit_exhausted",
            UnsupportedCapability => "unsupported_capability",
            ContextExceeded => "context_exceeded",
            BadRequest => "bad_request",
            Malformed => "malformed",
            Interrupted => "interrupted",
            Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{}: {message}", class.as_str())]
pub struct ProviderFailure {
    pub class: FailureClass,
    pub status: Option<u16>,
    pub message: String,
    /// How long the provider asked us to wait.
    pub retry_after_ms: Option<u64>,
    /// True when the provider may have billed for the attempt.
    pub maybe_billed: bool,
}

impl ProviderFailure {
    pub fn new(class: FailureClass, message: impl Into<String>, maybe_billed: bool) -> Self {
        Self { class, status: None, message: message.into(), retry_after_ms: None, maybe_billed }
    }

    pub fn to_gateway(&self) -> GatewayError {
        use FailureClass::*;
        let kind = match self.class {
            Timeout => ErrorKind::UpstreamTimeout,
            RateLimited | QuotaExhausted => ErrorKind::RateLimited,
            ContextExceeded => ErrorKind::ContextLengthExceeded,
            BadRequest => ErrorKind::InvalidRequest,
            UnsupportedCapability => ErrorKind::UnsupportedFeature,
            Interrupted => ErrorKind::StreamInterrupted,
            _ => ErrorKind::UpstreamError,
        };
        GatewayError::new(kind, format!("upstream {}: {}", self.class.as_str(), self.message))
            .retry_after(self.retry_after_ms.map(|ms| ms.div_ceil(1000)))
    }
}
