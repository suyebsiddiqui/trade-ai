//! Settings: config/settings.toml (yours) + config/universe.toml (tickers, research lists)
//! + config/auto_books.toml (books the bots add or retire), merged into one JSON value.
//! Same rules as src/config.py: a key in two files is an error; an [equity.*] book's
//! `candidates_from = "research.x"` is resolved into `candidates`; [[retired]] books get trade = false.
use serde_json::{Map, Value};
use std::path::Path;

#[derive(Debug)]
pub enum ConfigError {
    Io(String),
    Toml(String),
    Clash(String),
    BadRef(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "config: cannot read {e}"),
            ConfigError::Toml(e) => write!(f, "config: invalid TOML: {e}"),
            ConfigError::Clash(k) => write!(f, "config: '{k}' is set in two config files"),
            ConfigError::BadRef(r) => write!(f, "config: candidates_from '{r}' does not point at a candidates list"),
        }
    }
}

impl std::error::Error for ConfigError {}

fn toml_to_json(v: toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => Value::from(i),
        toml::Value::Float(f) => serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => Value::Object(t.into_iter().map(|(k, v)| (k, toml_to_json(v))).collect()),
    }
}

fn read_toml(path: &Path) -> Result<Value, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|e| ConfigError::Io(format!("{}: {e}", path.display())))?;
    let v: toml::Value = toml::from_str(&text).map_err(|e| ConfigError::Toml(format!("{}: {e}", path.display())))?;
    Ok(toml_to_json(v))
}

/// Merge `add` into `into`: tables merge recursively, any other repeated key is an error.
pub fn merge(into: &mut Map<String, Value>, add: Map<String, Value>, where_: &str) -> Result<(), ConfigError> {
    for (k, v) in add {
        match (into.get_mut(&k), v) {
            (Some(Value::Object(a)), Value::Object(b)) => merge(a, b, &format!("{where_}{k}."))?,
            (Some(_), _) => return Err(ConfigError::Clash(format!("{where_}{k}"))),
            (None, v) => {
                into.insert(k, v);
            }
        }
    }
    Ok(())
}

fn resolve<'a>(s: &'a Value, reference: &str) -> Option<&'a Value> {
    let mut node = s;
    for part in reference.split('.') {
        node = node.get(part)?;
    }
    node.get("candidates")
}

/// load_settings(): the merged settings of a project folder (the one holding `config/`).
pub fn load_settings(root: &Path) -> Result<Value, ConfigError> {
    let cfg = root.join("config");
    let mut s = match read_toml(&cfg.join("settings.toml"))? {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    for extra in ["universe.toml", "auto_books.toml"] {
        let p = cfg.join(extra);
        if p.exists() {
            if let Value::Object(m) = read_toml(&p)? {
                merge(&mut s, m, "")?;
            }
        }
    }
    let mut s = Value::Object(s);
    // candidates_from -> candidates
    let books: Vec<(String, String)> = s
        .get("equity")
        .and_then(Value::as_object)
        .map(|eq| {
            eq.iter()
                .filter(|(_, e)| e.get("candidates_from").is_some() && e.get("candidates").is_none())
                .map(|(k, e)| (k.clone(), e["candidates_from"].as_str().unwrap_or("").to_string()))
                .collect()
        })
        .unwrap_or_default();
    for (book, reference) in books {
        let list = resolve(&s, &reference).cloned().ok_or(ConfigError::BadRef(reference))?;
        s["equity"][&book]["candidates"] = list;
    }
    // [[retired]] -> trade = false, retired = why
    let retired: Vec<(String, String)> = s
        .get("retired")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|r| {
                    Some((r.get("book")?.as_str()?.to_string(),
                          r.get("why").and_then(Value::as_str).unwrap_or("retired").to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    for (book, why) in retired {
        if let Some(e) = s.get_mut("equity").and_then(|eq| eq.get_mut(&book)) {
            e["trade"] = Value::Bool(false);
            e["retired"] = Value::String(why);
        }
    }
    Ok(s)
}

/// Python round() of a float to an integer (half to even).
pub fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// src/decide.py books(): every sleeve book -> its settings, in priority order (the ETF sleeve, then [equity.*] in
/// file order). trade = false: watch only. Each value: name, idea, candidates, slots, slot_weight, run, trade, basket.
pub fn books(s: &Value) -> Vec<(String, Value)> {
    let sl = &s["sleeves"];
    let tw = sl["total_weight"].as_f64().unwrap_or(0.0);
    let sw = sl["slot_weight"].as_f64().unwrap_or(1.0);
    let mut out = vec![(
        "sleeve".to_string(),
        serde_json::json!({"name": "ETF breakout", "idea": "breakout", "candidates": sl["candidates"].clone(),
                           "slots": py_round(tw / sw), "slot_weight": sl["slot_weight"].clone(), "run": "evening", "trade": true}),
    )];
    if let Some(eq) = s.get("equity").and_then(Value::as_object) {
        for (k, e) in eq {
            if e.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                out.push((k.clone(), serde_json::json!({
                    "name": e["name"].clone(), "idea": e["idea"].clone(), "candidates": e["candidates"].clone(),
                    "slots": e["slots"].clone(), "slot_weight": e["slot_weight"].clone(), "run": e["run"].clone(),
                    "trade": e.get("trade").cloned().unwrap_or(Value::Bool(true)),
                    "basket": e.get("basket").cloned().unwrap_or(Value::Null)})));
            }
        }
    }
    out
}

/// Parse JSON written by Python's json.dumps, which may hold bare NaN / Infinity / -Infinity: those become the
/// strings "NaN" / "Infinity" / "-Infinity" (read them back with `py_float`).
pub fn parse_py_json(text: &str) -> Result<Value, String> {
    let mut out = String::with_capacity(text.len() + 16);
    let b = text.as_bytes();
    let (mut i, mut in_str) = (0, false);
    while i < b.len() {
        let c = b[i] as char;
        if in_str {
            out.push(c);
            if c == '\\' && i + 1 < b.len() {
                out.push(b[i + 1] as char);
                i += 2;
                continue;
            }
            if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        let rest = &text[i..];
        if c == '"' {
            in_str = true;
            out.push(c);
            i += 1;
        } else if rest.starts_with("-Infinity") {
            out.push_str("\"-Infinity\"");
            i += 9;
        } else if rest.starts_with("Infinity") {
            out.push_str("\"Infinity\"");
            i += 8;
        } else if rest.starts_with("NaN") {
            out.push_str("\"NaN\"");
            i += 3;
        } else {
            // copy one UTF-8 character
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    serde_json::from_str(&out).map_err(|e| e.to_string())
}

/// A JSON number, or one of the strings parse_py_json makes for NaN / Infinity.
pub fn py_float(v: &Value) -> Option<f64> {
    match v {
        Value::String(s) if s == "NaN" => Some(f64::NAN),
        Value::String(s) if s == "Infinity" => Some(f64::INFINITY),
        Value::String(s) if s == "-Infinity" => Some(f64::NEG_INFINITY),
        _ => v.as_f64(),
    }
}
