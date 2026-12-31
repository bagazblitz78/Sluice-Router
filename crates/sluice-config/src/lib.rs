//! Configuration schema, loading, and validation.
//!
//! Precedence, lowest to highest: built-in defaults, TOML file, `SLUICE__*`
//! environment variables, `--set key=value` CLI overrides. Unknown keys are
//! errors. Secrets are referenced by environment variable name only.

mod load;
mod schema;
mod validate;

pub use load::{LoadError, Loaded, load, load_str};
pub use schema::*;
pub use validate::{Issue, validate};

/// `*` matches any run of characters; everything else is literal.
pub fn glob_match(pattern: &str, s: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = s.strip_prefix(first) else { return false };
    let mut parts = parts.peekable();
    if parts.peek().is_none() {
        return rest.is_empty();
    }
    while let Some(p) = parts.next() {
        if parts.peek().is_none() {
            return rest.ends_with(p);
        }
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::glob_match;

    #[test]
    fn globs() {
        for (p, s, want) in [
            ("*", "x/y", true),
            ("a/*-free", "a/b-free", true),
            ("a/*-free", "a/b-freeze", false),
            ("a/*-free", "b/b-free", false),
            ("exact", "exact", true),
            ("exact", "exactly", false),
            ("*mid*", "a mid b", true),
            ("a*a", "a", false),
        ] {
            assert_eq!(glob_match(p, s), want, "{p} {s}");
        }
    }
}
