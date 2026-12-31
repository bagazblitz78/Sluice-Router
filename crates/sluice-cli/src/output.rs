use serde_json::Value;
use std::io::IsTerminal;

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Table,
    Json,
}

#[derive(Clone, Copy)]
pub struct Out {
    pub format: Format,
    pub quiet: bool,
    pub color: bool,
}

impl Out {
    pub fn new(format: Format, quiet: bool) -> Self {
        let color = std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal();
        Self { format, quiet, color }
    }

    /// Prints a result. `cols` selects table columns as JSON pointers without
    /// the leading slash; empty prints key/value pairs.
    pub fn show(&self, v: &Value, cols: &[&str]) {
        if self.format == Format::Json {
            println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
            return;
        }
        let rows = v.get("data").and_then(Value::as_array).or_else(|| v.as_array());
        match rows {
            Some(r) if !cols.is_empty() => self.table(r, cols),
            _ => pairs(v, 0),
        }
    }

    fn table(&self, rows: &[Value], cols: &[&str]) {
        if rows.is_empty() {
            if !self.quiet {
                println!("(none)");
            }
            return;
        }
        let cell = |r: &Value, c: &str| r.pointer(&format!("/{c}")).map(text).unwrap_or_default();
        let body: Vec<Vec<String>> = rows.iter().map(|r| cols.iter().map(|c| cell(r, c)).collect()).collect();
        let heads: Vec<String> = cols.iter().map(|c| c.rsplit('/').next().unwrap_or(c).to_uppercase()).collect();
        let w: Vec<usize> =
            (0..cols.len()).map(|i| body.iter().map(|r| r[i].chars().count()).chain([heads[i].len()]).max().unwrap_or(0).min(60)).collect();
        let line = |cells: &[String]| {
            cells
                .iter()
                .zip(&w)
                .map(|(c, w)| format!("{:w$}", c.chars().take(*w).collect::<String>(), w = *w))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_string()
        };
        if !self.quiet {
            let h = line(&heads);
            println!("{}", if self.color { format!("\x1b[1m{h}\x1b[0m") } else { h });
        }
        body.iter().for_each(|r| println!("{}", line(r)));
    }

    pub fn note(&self, s: &str) {
        if !self.quiet {
            eprintln!("{s}");
        }
    }
    pub fn mark(&self, ok: bool) -> String {
        let (t, c) = if ok { ("ok  ", 32) } else { ("FAIL", 31) };
        if self.color { format!("\x1b[{c}m{t}\x1b[0m") } else { t.into() }
    }
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        // Milliseconds since the epoch are unreadable in a table.
        Value::Number(n) if n.as_i64().is_some_and(|n| (1_500_000_000_000..4_000_000_000_000).contains(&n)) => {
            time(n.as_i64().unwrap_or(0))
        }
        Value::Number(n) if n.is_f64() => format!("{:.3}", n.as_f64().unwrap_or(0.0)),
        Value::Array(a) => a.iter().map(text).collect::<Vec<_>>().join(","),
        o => o.to_string(),
    }
}

/// UTC timestamp from epoch milliseconds (civil-from-days algorithm).
pub fn time(ms: i64) -> String {
    let s = ms.div_euclid(1000);
    let (days, sec) = (s.div_euclid(86_400), s.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", sec / 3600, sec % 3600 / 60, sec % 60)
}

fn pairs(v: &Value, depth: usize) {
    let pad = "  ".repeat(depth);
    match v {
        Value::Object(o) => {
            for (k, v) in o {
                match v {
                    Value::Object(x) if !x.is_empty() => {
                        println!("{pad}{k}:");
                        pairs(v, depth + 1);
                    }
                    Value::Array(a) if a.iter().any(Value::is_object) => {
                        println!("{pad}{k}:");
                        for x in a {
                            println!(
                                "{pad}  - {}",
                                x.as_object()
                                    .map(|o| o.iter().map(|(k, v)| format!("{k}={}", text(v))).collect::<Vec<_>>().join(" "))
                                    .unwrap_or_default()
                            );
                        }
                    }
                    _ => println!("{pad}{k}: {}", text(v)),
                }
            }
        }
        other => println!("{pad}{}", text(other)),
    }
}

/// RFC 4180 output for spreadsheets.
pub fn csv(rows: &[Value]) -> String {
    let Some(Value::Object(first)) = rows.first() else { return String::new() };
    let keys: Vec<&String> = first.keys().collect();
    let esc = |v: &Value| {
        let s = match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            o => o.to_string(),
        };
        // A leading formula character would execute in spreadsheets.
        let s = if s.starts_with(['=', '+', '-', '@']) && s.parse::<f64>().is_err() { format!("'{s}") } else { s };
        if s.contains([',', '"', '\n']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s }
    };
    let mut out = keys.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(",") + "\n";
    for r in rows {
        out += &(keys.iter().map(|k| esc(&r[k.as_str()])).collect::<Vec<_>>().join(",") + "\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn formats() {
        assert_eq!(time(0), "1970-01-01T00:00:00Z");
        assert_eq!(time(1_709_164_799_000), "2024-02-28T23:59:59Z");
        assert_eq!(time(1_709_164_800_000), "2024-02-29T00:00:00Z");
        assert_eq!(csv(&[json!({"a": "x,\"y", "b": 1}), json!({"a": "=1+1", "b": null})]), "a,b\n\"x,\"\"y\",1\n'=1+1,\n");
    }
}
