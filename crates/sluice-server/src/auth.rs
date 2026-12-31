//! Authentication and role permissions.

use crate::state::App;
use axum::http::HeaderMap;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Serialize;
use serde_json::Value;
use sluice_config::{Config, Oidc};
use sluice_core::{ErrorKind, GatewayError};
use sluice_router::CallerPolicy;
use sluice_store::{ApiKey, IdentitySnapshot, KeyOptions, Role, key_id};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Perm {
    /// Any valid credential.
    Any,
    Infer,
    Tools,
    /// Read operational state and usage.
    Read,
    /// Read the audit log.
    Audit,
    /// Manage keys, users, and budgets within one's scope.
    Manage,
    ApproveTools,
    /// Change providers, breakers, cache, configuration, and freezes.
    Operate,
    /// Create tenants and grant platform roles.
    Platform,
}

pub fn allows(role: Role, p: Perm) -> bool {
    use Perm::*;
    match role {
        _ if p == Any => true,
        Role::SuperAdmin => true,
        Role::Operator => matches!(p, Infer | Tools | Read | ApproveTools | Operate),
        Role::TenantAdmin => matches!(p, Infer | Tools | Read | Audit | Manage | ApproveTools),
        Role::Developer => matches!(p, Infer | Tools),
        Role::Auditor => matches!(p, Read | Audit),
        Role::Viewer => matches!(p, Read),
    }
}

/// An authenticated caller. Built only from trusted state, never from the
/// request body.
#[derive(Debug, Clone, Serialize)]
pub struct Identity {
    pub tenant: String,
    pub user: Option<String>,
    pub key_id: String,
    pub role: Role,
    pub options: KeyOptions,
}

impl Identity {
    pub fn can(&self, p: Perm) -> bool {
        let scoped = &self.options.scopes;
        let scope_ok = p == Perm::Any
            || scoped.is_empty()
            || scoped.iter().any(|s| match s.as_str() {
                "inference" => p == Perm::Infer,
                "tools" => p == Perm::Tools,
                "admin" => !matches!(p, Perm::Infer | Perm::Tools),
                _ => false,
            });
        scope_ok && allows(self.role, p)
    }
    pub fn require(&self, p: Perm) -> Result<(), GatewayError> {
        if self.can(p) {
            Ok(())
        } else {
            Err(GatewayError::new(ErrorKind::PermissionDenied, "this credential does not permit the operation"))
        }
    }
    /// `None` for platform roles, which see every tenant.
    pub fn tenant_filter(&self) -> Option<String> {
        (!matches!(self.role, Role::SuperAdmin | Role::Operator)).then(|| self.tenant.clone())
    }
    pub fn actor(&self) -> String {
        match &self.user {
            Some(u) => format!("{u} ({})", self.key_id),
            None => self.key_id.clone(),
        }
    }
    pub fn user_or_key(&self) -> &str {
        self.user.as_deref().unwrap_or(&self.key_id)
    }
    pub fn policy(&self, cfg: &Config) -> CallerPolicy {
        let mut p = CallerPolicy::from_tenant(cfg.tenants.get(&self.tenant));
        p.key_models = self.options.allow_models.clone();
        p.free_only |= self.options.free_only;
        p
    }
    /// Unauthenticated local use, only when keys are not required.
    pub fn anonymous() -> Self {
        Self { tenant: "default".into(), user: None, key_id: "anonymous".into(), role: Role::Developer, options: Default::default() }
    }
}

/// Immutable lookup table, replaced whenever identities change.
#[derive(Default)]
pub struct AuthTable {
    keys: HashMap<String, ApiKey>,
    disabled_tenants: Vec<String>,
    users: HashMap<String, (bool, Option<String>)>,
}

impl AuthTable {
    pub fn build(s: IdentitySnapshot, cfg: &Config) -> Self {
        let mut keys: HashMap<String, ApiKey> = s.keys.into_iter().map(|k| (k.id.clone(), k)).collect();
        for k in &cfg.static_keys {
            let Ok(role) = k.role.parse() else { continue };
            // Indexed by digest because static keys may be in any format.
            keys.insert(
                k.sha256.to_ascii_lowercase(),
                ApiKey {
                    id: format!("static:{}", k.id),
                    tenant: k.tenant.clone(),
                    user: k.user.clone(),
                    name: k.id.clone(),
                    role,
                    hash: k.sha256.to_ascii_lowercase(),
                    options: Default::default(),
                    created_at: 0,
                    expires_at: None,
                    revoked_at: None,
                },
            );
        }
        let mut disabled: Vec<String> = s.tenants.iter().filter(|t| !t.enabled).map(|t| t.id.clone()).collect();
        disabled.extend(cfg.tenants.iter().filter(|(_, t)| !t.enabled).map(|(k, _)| k.clone()));
        Self { keys, disabled_tenants: disabled, users: s.users.into_iter().map(|u| (u.id, (u.enabled, u.team))).collect() }
    }

    fn lookup(&self, presented: &str, now: i64) -> Option<Identity> {
        let digest;
        let id = match key_id(presented) {
            Some(id) => id,
            None => {
                digest = sluice_core::json::sha256_hex(presented.as_bytes());
                &digest
            }
        };
        let k = self.keys.get(id)?;
        if !k.verify(presented) || !k.active(now) || self.disabled_tenants.contains(&k.tenant) {
            return None;
        }
        let mut options = k.options.clone();
        if let Some((enabled, team)) = k.user.as_ref().and_then(|u| self.users.get(u)) {
            if !enabled {
                return None;
            }
            options.team = options.team.or_else(|| team.clone());
        }
        Some(Identity { tenant: k.tenant.clone(), user: k.user.clone(), key_id: k.id.clone(), role: k.role, options })
    }
}

fn presented(h: &HeaderMap) -> Option<&str> {
    let v = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    v("authorization")
        .and_then(|a| a.strip_prefix("Bearer ").or_else(|| a.strip_prefix("bearer ")))
        .or_else(|| v("x-api-key"))
        .map(str::trim)
        .filter(|k| !k.is_empty())
}

fn ip_listed(list: &[String], ip: IpAddr) -> bool {
    let s = ip.to_canonical().to_string();
    list.iter().any(|p| if p.ends_with(['.', ':']) { s.starts_with(p.as_str()) } else { *p == s })
}

/// Client address, honouring X-Forwarded-For only from trusted proxies.
pub fn client_ip(cfg: &Config, peer: IpAddr, h: &HeaderMap) -> IpAddr {
    let trusted = &cfg.security.trusted_proxies;
    if trusted.is_empty() || !ip_listed(trusted, peer) {
        return peer;
    }
    // Rightmost address that is not itself a trusted proxy.
    let chain = h.get_all("x-forwarded-for").iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join(",");
    chain.split(',').rev().filter_map(|s| s.trim().parse().ok()).find(|ip| !ip_listed(trusted, *ip)).unwrap_or(peer)
}

pub async fn authenticate(app: &App, cfg: &Config, h: &HeaderMap, peer: IpAddr, admin: bool) -> Result<Identity, GatewayError> {
    let sec = &cfg.security;
    let ip = client_ip(cfg, peer, h);
    if !sec.ip_allowlist.is_empty() && !ip_listed(&sec.ip_allowlist, ip) {
        return Err(GatewayError::new(ErrorKind::PermissionDenied, "address not allowed"));
    }
    let now = app.clock.now_ms();
    let fail_key = format!("auth:{ip}");
    if app.rate.exhausted(&fail_key, sec.max_failed_auth_per_minute, now) {
        return Err(GatewayError::new(ErrorKind::RateLimited, "too many failed authentication attempts").retry_after(Some(60)));
    }
    let Some(tok) = presented(h) else {
        if admin && !sec.admin_auth_required {
            return Ok(Identity { role: Role::SuperAdmin, ..Identity::anonymous() });
        }
        if !admin && !sec.require_api_key {
            return Ok(Identity::anonymous());
        }
        return Err(GatewayError::new(ErrorKind::Unauthenticated, "missing API key"));
    };
    let id = match (&sec.oidc, tok.matches('.').count()) {
        (Some(o), 2) => app.oidc.verify(app, o, tok).await,
        _ => app.auth.load().lookup(tok, now),
    };
    let Some(id) = id else {
        let _ = app.rate.check(&fail_key, sec.max_failed_auth_per_minute, now);
        app.metrics.auth_failures.inc();
        return Err(GatewayError::new(ErrorKind::Unauthenticated, "invalid, expired, or revoked API key"));
    };
    if !id.options.ip_allowlist.is_empty() && !ip_listed(&id.options.ip_allowlist, ip) {
        return Err(GatewayError::new(ErrorKind::PermissionDenied, "address not allowed for this key"));
    }
    Ok(id)
}

/// Verifies OIDC access tokens against a cached JWKS.
#[derive(Default)]
pub struct OidcVerifier {
    keys: Mutex<Option<(i64, Value)>>,
}

impl OidcVerifier {
    async fn jwks(&self, app: &App, o: &Oidc, refresh: bool) -> Option<Value> {
        let now = app.clock.now_ms();
        if let Some((at, v)) = &*self.keys.lock().unwrap_or_else(|p| p.into_inner()) {
            // Unknown key IDs may force a refresh at most every 30 seconds.
            if now - at < if refresh { 30_000 } else { 3_600_000 } {
                return Some(v.clone());
            }
        }
        let get = async |url: &str| app.http.get(url).send().await.ok()?.error_for_status().ok()?.json::<Value>().await.ok();
        let url = match &o.jwks_url {
            Some(u) => u.clone(),
            None => get(&format!("{}/.well-known/openid-configuration", o.issuer.trim_end_matches('/'))).await?["jwks_uri"]
                .as_str()?
                .to_string(),
        };
        let v = get(&url).await?;
        *self.keys.lock().unwrap_or_else(|p| p.into_inner()) = Some((now, v.clone()));
        Some(v)
    }

    async fn verify(&self, app: &App, o: &Oidc, tok: &str) -> Option<Identity> {
        let head = jsonwebtoken::decode_header(tok).ok()?;
        // Asymmetric algorithms only; HMAC would turn a public key into a secret.
        if !matches!(
            head.alg,
            Algorithm::RS256
                | Algorithm::RS384
                | Algorithm::RS512
                | Algorithm::ES256
                | Algorithm::ES384
                | Algorithm::PS256
                | Algorithm::EdDSA
        ) {
            return None;
        }
        let kid = head.kid?;
        let mut jwk = None;
        for refresh in [false, true] {
            let set = self.jwks(app, o, refresh).await?;
            jwk = set["keys"].as_array()?.iter().find(|k| k["kid"] == kid).cloned();
            if jwk.is_some() {
                break;
            }
        }
        let key = DecodingKey::from_jwk(&serde_json::from_value(jwk?).ok()?).ok()?;
        let mut v = Validation::new(head.alg);
        v.set_issuer(&[&o.issuer]);
        v.set_audience(&[&o.audience]);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        let c = jsonwebtoken::decode::<Value>(tok, &key, &v).ok()?.claims;
        let sub = c["sub"].as_str()?;
        let tenant = c[&o.tenant_claim].as_str().map(String::from).or_else(|| o.default_tenant.clone())?;
        let table = app.auth.load();
        if table.disabled_tenants.contains(&tenant) || table.users.get(sub).is_some_and(|u| !u.0) {
            return None;
        }
        let role = c[&o.role_claim].as_str().and_then(|r| r.parse().ok()).unwrap_or(Role::Viewer);
        Some(Identity { tenant, user: Some(sub.into()), key_id: format!("oidc:{sub}"), role, options: Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_are_least_privilege() {
        assert!(!allows(Role::Developer, Perm::Read) && !allows(Role::Viewer, Perm::Infer));
        assert!(!allows(Role::TenantAdmin, Perm::Operate) && !allows(Role::Operator, Perm::Platform));
        let id = Identity {
            role: Role::SuperAdmin,
            options: KeyOptions { scopes: vec!["inference".into()], ..Default::default() },
            ..Identity::anonymous()
        };
        assert!(id.can(Perm::Infer) && !id.can(Perm::Operate));
    }

    #[test]
    fn forwarded_header_needs_a_trusted_peer() {
        let mut c = Config::default();
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "6.6.6.6, 1.2.3.4, 10.0.0.2".parse().unwrap());
        let peer: IpAddr = "10.0.0.1".parse().unwrap();
        assert_eq!(client_ip(&c, peer, &h), peer);
        c.security.trusted_proxies = vec!["10.0.0.".into()];
        assert_eq!(client_ip(&c, peer, &h).to_string(), "1.2.3.4");
        assert_eq!(client_ip(&c, "9.9.9.9".parse().unwrap(), &h).to_string(), "9.9.9.9");
    }
}
