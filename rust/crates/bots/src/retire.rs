//! src/bots/retire.py: the nightly verdict per book from stored results (read-only here: retiring a book writes
//! config/auto_books.toml, which stays with the Python bot until the switch-over).
use serde_json::{json, Value};
use std::path::Path;
use tradecore::config::{parse_py_json, py_float};

const LEGACY: [(&str, &str); 6] = [("sleeve", "etf"), ("eu", "stocks"), ("us", "nasdaq100"), ("us_rs", "nasdaq100"), ("sp500", "sp500"), ("crypto", "crypto")];
const SFX: [(&str, &str); 7] = [("etf", ""), ("stocks", "_stocks"), ("nasdaq100", "_nasdaq100"), ("sp500", "_sp500"), ("eu50", "_eu50"),
                                ("crypto", "_crypto"), ("metals", "_metals")];

/// baskets.basket_of
pub fn basket_of(book: &str, b: &Value) -> Option<String> {
    b.get("basket").and_then(Value::as_str).filter(|x| !x.is_empty()).map(String::from)
        .or_else(|| LEGACY.iter().find(|(k, _)| *k == book).map(|(_, v)| v.to_string()))
}

fn read(p: &Path) -> Option<Value> {
    std::fs::read_to_string(p).ok().and_then(|t| parse_py_json(&t).ok())
}

/// The idea's profit_factor in results/sleeves<sfx>_train.csv (csv.DictReader semantics, no quoting in these files).
fn train_pf(res: &Path, sfx: &str, idea: &str) -> Option<f64> {
    let text = std::fs::read_to_string(res.join(format!("sleeves{sfx}_train.csv"))).ok()?;
    let mut lines = text.lines();
    let head: Vec<&str> = lines.next()?.split(',').collect();
    let (ii, pi) = (head.iter().position(|h| *h == "idea")?, head.iter().position(|h| *h == "profit_factor")?);
    for ln in lines {
        let p: Vec<&str> = ln.split(',').collect();
        if p.get(ii) == Some(&idea) {
            if let Some(v) = p.get(pi).filter(|v| !v.is_empty()) {
                return Some(py_parse_float(v));
            }
        }
    }
    None
}

fn py_parse_float(v: &str) -> f64 {
    match v.trim().to_lowercase().as_str() {
        "inf" | "infinity" => f64::INFINITY,
        "-inf" | "-infinity" => f64::NEG_INFINITY,
        "nan" => f64::NAN,
        x => x.parse().unwrap_or(f64::NAN),
    }
}

fn lock_pf(res: &Path, sfx: &str, idea: &str) -> Option<f64> {
    let j = read(&res.join("lock").join(format!("sleeves{sfx}.json")))?;
    for r in j["rows"].as_array().into_iter().flatten() {
        if r["idea"].as_str() == Some(idea) && !r["profit_factor"].is_null() {
            return py_float(&r["profit_factor"]);
        }
    }
    let table = j["table"].as_str().unwrap_or("");
    let lines: Vec<&str> = table.lines().collect();
    let head: Vec<&str> = lines.first().map(|l| l.split_whitespace().collect()).unwrap_or_default();
    for ln in lines.iter().skip(1) {
        let p: Vec<&str> = ln.split_whitespace().collect();
        if p.first() == Some(&idea) && p.len() == head.len() {
            if let Some(k) = head.iter().position(|h| *h == "profit_factor") {
                return Some(py_parse_float(p[k]));
            }
        }
    }
    None
}

/// retire.results_for: {"train": pf, "history": {pass, pf, why}, "lock": pf}; null = not available.
pub fn results_for(root: &Path, book: &str, b: &Value) -> Value {
    let res = root.join("results");
    let idea = b["idea"].as_str().unwrap_or("");
    let hist = read(&res.join("history").join("summary.json"));
    if let Some(id) = idea.strip_prefix("lab_") {
        let lab = read(&root.join("logs").join("bots").join("lab.json")).unwrap_or(json!({"tried": []}));
        let rec = lab["tried"].as_array().into_iter().flatten().find(|t| t["id"].as_str().map(String::from)
            .or_else(|| t["id"].as_i64().map(|x| x.to_string())).as_deref() == Some(id)).cloned().unwrap_or(json!({}));
        let g = |k: &str| rec.get(k).filter(|v| !v.is_null()).and_then(|v| v.get("pf")).cloned().unwrap_or(Value::Null);
        return json!({"train": g("train"), "history": rec.get("history").cloned().unwrap_or(Value::Null), "lock": g("lock")});
    }
    let sfx = basket_of(book, b).and_then(|bk| SFX.iter().find(|(k, _)| *k == bk).map(|(_, v)| *v)).unwrap_or("");
    let h = hist.as_ref().and_then(|j| j["rows"].as_array().and_then(|rows| rows.iter().rev().find(|r| r["book"].as_str() == Some(book)).cloned()));
    let f = |x: Option<f64>| x.map_or(Value::Null, |v| if v.is_finite() { json!(v) } else { json!(if v.is_nan() { "NaN" } else if v > 0.0 { "Infinity" } else { "-Infinity" }) });
    json!({"train": f(train_pf(&res, sfx, idea)), "lock": f(lock_pf(&res, sfx, idea)),
           "history": h.map_or(Value::Null, |h| json!({"pass": h.get("pass").cloned().unwrap_or(Value::Null),
                                                       "pf": h.get("pf").cloned().unwrap_or(Value::Null),
                                                       "why": h.get("why").cloned().unwrap_or(json!(""))}))})
}

fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True".into() } else { "False".into() },
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => {
            let x = n.as_f64().unwrap();
            let r = format!("{x:?}");
            if r.contains('e') { r } else if r.contains('.') { r } else { format!("{r}.0") }
        }
        x => x.to_string(),
    }
}

fn f2(x: f64) -> String {
    if x.is_nan() { "nan".into() } else if x.is_infinite() { if x > 0.0 { "inf".into() } else { "-inf".into() } } else { format!("{x:.2}") }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
    }
}

/// retire.verdict: (keep?, reason); keep None = can't judge yet.
pub fn verdict(s: &Value, r: &Value) -> (Option<bool>, String) {
    let g = &s["retire"];
    let (tmin, lmin) = (&g["train_min_profit_factor"], &g["lock_min_profit_factor"]);
    let (tm, lm) = (py_float(tmin).unwrap_or(f64::NAN), py_float(lmin).unwrap_or(f64::NAN));
    let get = |k: &str| r.get(k).filter(|v| !v.is_null());
    let hist = get("history");
    let train = get("train").and_then(py_float);
    let lock = get("lock").and_then(py_float);
    if hist.map_or(false, |h| truthy(h) && h.get("pass") == Some(&json!(false))) && lock.is_none() && train.is_none() {
        return (Some(false), format!("history 2015-21 failed ({})", py_str(hist.unwrap().get("why").unwrap_or(&Value::Null))));
    }
    if let Some(t) = train.filter(|t| *t < tm) {
        if lock.is_none() {
            return (Some(false), format!("training PF {} < {} (never reached a locked test)", f2(t), py_str(tmin)));
        }
    }
    let missing: Vec<&str> = ["train", "history", "lock"].into_iter().filter(|k| get(k).is_none()).collect();
    if !missing.is_empty() {
        return (None, format!("no result yet for {}", missing.join(", ")));
    }
    let (t, l, h) = (train.unwrap(), lock.unwrap(), hist.unwrap());
    let mut fails = vec![];
    if t < tm {
        fails.push(format!("training PF {} < {}", f2(t), py_str(tmin)));
    }
    if h.get("pass") == Some(&json!(false)) {
        let why = h.get("why").filter(|w| truthy(w)).map(py_str).unwrap_or_else(|| format!("PF {}", py_str(h.get("pf").unwrap_or(&Value::Null))));
        fails.push(format!("history 2015-21 failed ({why})"));
    }
    if l < lm {
        fails.push(format!("locked test PF {} < {}", f2(l), py_str(lmin)));
    }
    (Some(fails.is_empty()), if fails.is_empty() { "passes all three tests".into() } else { fails.join("; ") })
}

/// The retire bot's dry run: one line per book not already retired, as `python -m src.bots.retire --dry-run` prints.
pub fn dry_run(root: &Path, s: &Value) -> Vec<String> {
    let retired: Vec<&str> = s["retired"].as_array().into_iter().flatten().filter_map(|r| r["book"].as_str()).collect();
    tradecore::config::books(s)
        .into_iter()
        .filter(|(k, _)| !retired.contains(&k.as_str()))
        .map(|(k, b)| {
            let (keep, why) = verdict(s, &results_for(root, &k, &b));
            format!("{:12} {}: {why}", k, match keep { Some(true) => "KEEP", Some(false) => "RETIRE", None => "WAIT" })
        })
        .collect()
}
