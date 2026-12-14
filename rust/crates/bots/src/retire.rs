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
    decide::pyfmt::fixed(x, 2)          // format(x, ".2f"), ties to even like Python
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

// ---------------------------------------------------------------- the runner (writes)

/// (label, research?) of a basket (src/baskets.py BASKETS)
pub fn basket_info(b: &str) -> Option<(&'static str, bool)> {
    Some(match b {
        "etf" => ("UCITS ETFs", true),
        "stocks" => ("EU stocks", true),
        "nasdaq100" => ("Nasdaq-100", true),
        "sp500" => ("S&P 500", true),
        "eu50" => ("EU large caps", true),
        "crypto" => ("Crypto ETNs", false),
        "metals" => ("Precious metals", true),
        _ => return None,
    })
}

/// config._auto_lock: config/auto_books.lock (a lock older than 300 s is from a crash; give up after 30 s).
pub struct AutoLock(std::path::PathBuf);

impl AutoLock {
    pub fn take(root: &Path) -> Result<AutoLock, String> {
        let f = root.join("config").join("auto_books.lock");
        let t0 = crate::common::now_ts();
        loop {
            if std::fs::OpenOptions::new().write(true).create_new(true).open(&f).is_ok() {
                return Ok(AutoLock(f));
            }
            match crate::common::age_secs(&f) {
                Some(a) if a > 300.0 => {
                    let _ = std::fs::remove_file(&f);
                }
                _ if crate::common::now_ts() - t0 > 30.0 => return Err("TimeoutError: config/auto_books.toml is busy".into()),
                _ => std::thread::sleep(std::time::Duration::from_millis(500)),
            }
        }
    }
}

impl Drop for AutoLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// config._write_auto: never write a file that doesn't parse; atomic replace.
pub fn write_auto(root: &Path, text: &str) -> Result<(), String> {
    toml::from_str::<toml::Value>(text).map_err(|e| format!("TOMLDecodeError: {e}"))?;
    crate::common::write_atomic(&root.join("config").join("auto_books.toml"), text, ".toml.tmp")
}

/// config.retire_book: a [[retired]] entry in auto_books.toml (settings.toml is never edited). False if retired already.
pub fn retire_book(root: &Path, book: &str, why: &str, at: &str) -> Result<bool, String> {
    let _l = AutoLock::take(root)?;
    let s = tradecore::config::load_settings(root).map_err(|e| e.to_string())?;
    if s["retired"].as_array().into_iter().flatten().any(|r| r["book"].as_str() == Some(book)) {
        return Ok(false);
    }
    let f = root.join("config").join("auto_books.toml");
    let text = std::fs::read_to_string(&f).unwrap_or_default();
    let why = why.replace('"', "'");
    write_auto(root, &format!("{}\n\n[[retired]]\nbook = \"{book}\"\nat = \"{at}\"\nwhy = \"{why}\"\n", text.trim_end_matches('\n')))?;
    Ok(true)
}

/// retire.queue_research: the basket goes into logs/bots/research_queue.json (once while not done).
pub fn queue_research(home: &Path, basket: &str, book: &str, why: &str) -> Result<(), String> {
    let f = crate::common::bots_dir(home).join("research_queue.json");
    let mut q = crate::common::read_json_or(&f, json!([])).as_array().cloned().unwrap_or_default();
    if !q.iter().any(|x| x["basket"].as_str() == Some(basket) && !x.get("done").map(truthy).unwrap_or(false)) {
        q.push(json!({"basket": basket, "book": book, "why": why, "at": crate::common::local_iso(), "done": false}));
        crate::common::write_json(&f, &Value::Array(q))?;
    }
    Ok(())
}

/// `tb retire [--dry-run]` = python -m src.bots.retire
pub fn main(rt: &crate::bot::Rt, args: &[String]) -> Result<i32, String> {
    let dry = args.iter().any(|a| a == "--dry-run");
    let s = tradecore::config::load_settings(&rt.data).map_err(|e| e.to_string())?;
    let retired_now: Vec<String> = s["retired"].as_array().into_iter().flatten().filter_map(|r| r["book"].as_str().map(String::from)).collect();
    let (mut out, mut retired) = (vec![], vec![]);
    for (k, b) in tradecore::config::books(&s) {
        if retired_now.contains(&k) {
            continue;
        }
        let (keep, why) = verdict(&s, &results_for(&rt.data, &k, &b));
        out.push(format!("{:12} {}: {why}", k, match keep { Some(true) => "KEEP", Some(false) => "RETIRE", None => "WAIT" }));
        if keep == Some(false) && !dry {
            let bk = basket_of(&k, &b);
            let today = crate::common::today(&crate::common::now_nl());
            if retire_book(&rt.data, &k, &why, &today)? {
                retired.push(k.clone());
                let info = bk.as_deref().and_then(basket_info);
                if let (Some(bk), Some((_, true))) = (&bk, info) {
                    queue_research(&rt.home, bk, &k, &why)?;
                }
                let label = match (&bk, info) {
                    (_, Some((l, _))) => l.to_string(),
                    (Some(b), None) => b.clone(),
                    (None, None) => "None".into(),
                };
                crate::common::notify(&rt.data, &format!("🧹 Strategy '{}' retired: {why}. It opens no new trades (held positions exit by \
                    their rules and stops). The algo lab now searches a replacement for {label}.", py_str(&b["name"])));
            }
        }
    }
    println!("{}", out.join("\n"));
    crate::common::summary(&if retired.is_empty() { format!("{} book(s) checked, none retired", out.len()) }
                           else { format!("retired {}", crate::common::py_repr(&json!(retired))) });
    Ok(crate::common::DONE)
}
