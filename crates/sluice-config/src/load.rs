use crate::{Config, Issue, validate};
use std::path::Path;
use toml::Value;

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("cannot read {0}: {1}")]
    Read(String, std::io::Error),
    #[error("invalid configuration: {0}")]
    Parse(String),
    #[error("configuration rejected:\n{}", .0.iter().map(|i| format!("  - {}: {}", i.path, i.message)).collect::<Vec<_>>().join("\n"))]
    Invalid(Vec<Issue>),
}

#[derive(Debug, Clone)]
pub struct Loaded {
    pub config: Config,
    /// SHA-256 of the effective configuration.
    pub checksum: String,
    pub warnings: Vec<Issue>,
}

/// Loads a file and applies the process environment plus `overrides`.
pub fn load(path: Option<&Path>, overrides: &[String]) -> Result<Loaded, LoadError> {
    let text = match path {
        Some(p) => std::fs::read_to_string(p).map_err(|e| LoadError::Read(p.display().to_string(), e))?,
        None => String::new(),
    };
    let env: Vec<_> = std::env::vars().filter(|(k, _)| k.starts_with("SLUICE__")).collect();
    load_str(&text, &env, overrides)
}

pub fn load_str(text: &str, env: &[(String, String)], overrides: &[String]) -> Result<Loaded, LoadError> {
    let mut root: Value = toml::from_str::<toml::Table>(text).map(Value::Table).map_err(|e| LoadError::Parse(e.to_string()))?;
    let mut env: Vec<_> = env.iter().collect();
    env.sort();
    for (k, v) in env {
        let path: Vec<String> = k.trim_start_matches("SLUICE__").split("__").map(|s| s.to_ascii_lowercase()).collect();
        set(&mut root, &path, v).map_err(|e| LoadError::Parse(format!("{k}: {e}")))?;
    }
    for o in overrides {
        let (k, v) = o.split_once('=').ok_or_else(|| LoadError::Parse(format!("override {o:?} is not key=value")))?;
        let path: Vec<String> = k.split('.').map(String::from).collect();
        set(&mut root, &path, v).map_err(|e| LoadError::Parse(format!("{k}: {e}")))?;
    }
    let config: Config = root.try_into().map_err(|e: toml::de::Error| LoadError::Parse(e.to_string()))?;
    let (errors, warnings): (Vec<_>, Vec<_>) = validate(&config).into_iter().partition(|i| i.fatal);
    if !errors.is_empty() {
        return Err(LoadError::Invalid(errors));
    }
    let json = serde_json::to_value(&config).map_err(|e| LoadError::Parse(e.to_string()))?;
    Ok(Loaded { config, checksum: sluice_core::json::canonical_hash(&json), warnings })
}

/// Money and limits are strings in the schema even though they look numeric.
fn is_decimal_key(key: &str) -> bool {
    key.ends_with("_limit") || key == "limit" || key.ends_with("_cost")
}

fn set(root: &mut Value, path: &[String], raw: &str) -> Result<(), String> {
    let (last, parents) = path.split_last().ok_or("empty key")?;
    let mut at = root;
    for p in parents {
        let t = at.as_table_mut().ok_or_else(|| format!("{p} is not inside a table"))?;
        at = t.entry(p.clone()).or_insert_with(|| Value::Table(Default::default()));
    }
    let value = if is_decimal_key(last) {
        Value::String(raw.into())
    } else {
        // Accept any TOML literal; anything else is a bare string.
        toml::from_str::<toml::Table>(&format!("v = {raw}"))
            .ok()
            .and_then(|mut t| t.remove("v"))
            .unwrap_or_else(|| Value::String(raw.into()))
    };
    at.as_table_mut().ok_or("parent is not a table")?.insert(last.clone(), value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_and_types() {
        let env = vec![
            ("SLUICE__SERVER__LISTEN".to_string(), "0.0.0.0:9000".to_string()),
            ("SLUICE__BUDGET__DAILY_LIMIT".into(), "5.00".into()),
            ("SLUICE__CACHE__ENABLED".into(), "false".into()),
        ];
        let l = load_str("[server]\nlisten='127.0.0.1:1'\n", &env, &["server.listen=127.0.0.1:2".into()]).unwrap();
        assert_eq!(l.config.server.listen, "127.0.0.1:2");
        assert_eq!(l.config.budget.daily_limit.unwrap().to_string(), "5.00");
        assert!(!l.config.cache.enabled);
    }

    #[test]
    fn unknown_keys_and_float_money_are_rejected() {
        assert!(load_str("[server]\nlisten_adress='x'", &[], &[]).is_err());
        assert!(load_str("[budget]\ndaily_limit=5.0", &[], &[]).is_err());
    }

    #[test]
    fn checksum_tracks_effective_values_not_formatting() {
        let a = load_str("[server]\nmax_queue_size=512", &[], &[]).unwrap();
        let b = load_str("# default anyway\n", &[], &[]).unwrap();
        let c = load_str("[server]\nmax_queue_size=1", &[], &[]).unwrap();
        assert_eq!(a.checksum, b.checksum);
        assert_ne!(a.checksum, c.checksum);
    }

    #[test]
    fn duplicate_keys_are_rejected() {
        assert!(load_str("[providers.a]\nbase_url='http://127.0.0.1/v1'\n[providers.a]\n", &[], &[]).is_err());
    }
}
