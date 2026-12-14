//! Python's json.dumps, byte for byte: float repr, ensure_ascii escapes, the separators Python picks with and
//! without `indent`, bare NaN / Infinity (held in a Value as the strings "NaN" / "Infinity" / "-Infinity", the
//! convention of tradecore::config::parse_py_json). Files the Python bots wrote stay byte-identical when Rust
//! writes them.
use serde_json::Value;

pub fn repr(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    backtest::py_repr(x)
}

fn esc(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", u));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn num(n: &serde_json::Number) -> String {
    if n.is_i64() || n.is_u64() { n.to_string() } else { repr(n.as_f64().unwrap()) }
}

fn write(v: &Value, indent: Option<usize>, level: usize, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&num(n)),
        Value::String(s) if s == "NaN" || s == "Infinity" || s == "-Infinity" => out.push_str(s),
        Value::String(s) => esc(s, out),
        Value::Array(a) => {
            if a.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                    if indent.is_none() {
                        out.push(' ');
                    }
                }
                if let Some(n) = indent {
                    out.push('\n');
                    out.push_str(&" ".repeat(n * (level + 1)));
                }
                write(x, indent, level + 1, out);
            }
            if let Some(n) = indent {
                out.push('\n');
                out.push_str(&" ".repeat(n * level));
            }
            out.push(']');
        }
        Value::Object(m) => {
            if m.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                    if indent.is_none() {
                        out.push(' ');
                    }
                }
                if let Some(n) = indent {
                    out.push('\n');
                    out.push_str(&" ".repeat(n * (level + 1)));
                }
                esc(k, out);
                out.push_str(": ");
                write(x, indent, level + 1, out);
            }
            if let Some(n) = indent {
                out.push('\n');
                out.push_str(&" ".repeat(n * level));
            }
            out.push('}');
        }
    }
}

/// json.dumps(v) (indent None) or json.dumps(v, indent=n)
pub fn dumps(v: &Value, indent: Option<usize>) -> String {
    let mut out = String::new();
    write(v, indent, 0, &mut out);
    out
}

/// A float that may be NaN / inf, as a Value in the parse_py_json convention.
pub fn f(x: f64) -> Value {
    if x.is_nan() {
        Value::String("NaN".into())
    } else if x.is_infinite() {
        Value::String(if x > 0.0 { "Infinity" } else { "-Infinity" }.into())
    } else {
        serde_json::Number::from_f64(x).map(Value::Number).unwrap()
    }
}

/// Python round(x, n): correctly rounded, round-half-even on the exact binary value.
pub fn round(x: f64, n: i32) -> f64 {
    if n >= 0 {
        return tradecore::pyfmt::round(x, n as usize);
    }
    if !x.is_finite() {
        return x;
    }
    let p = 10f64.powi(-n);
    (x / p).round_ties_even() * p
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn like_python() {
        assert_eq!(dumps(&json!({"a": [1, 2.0, "é"], "b": {}, "c": []}), None), r#"{"a": [1, 2.0, "\u00e9"], "b": {}, "c": []}"#);
        assert_eq!(dumps(&json!({"a": [1, {"x": null}]}), Some(1)), "{\n \"a\": [\n  1,\n  {\n   \"x\": null\n  }\n ]\n}");
        assert_eq!(dumps(&json!("⚠️"), None), "\"\\u26a0\\ufe0f\"");
        assert_eq!(dumps(&json!("😀"), None), "\"\\ud83d\\ude00\"");
        assert_eq!(dumps(&f(f64::NAN), None), "NaN");
        assert_eq!(round(2.675, 2), 2.67);
        assert_eq!(round(0.125, 2), 0.12);
        assert_eq!(round(1234.5, 0), 1234.0);
        assert_eq!(round(0.375, 2), 0.38);
        assert_eq!(round(-0.125, 2), -0.12);
        assert_eq!(round(2.5, 0), 2.0);
        assert_eq!(round(9.995, 2), 9.99);
        assert_eq!(round(99.5, 0), 100.0);
    }
}
