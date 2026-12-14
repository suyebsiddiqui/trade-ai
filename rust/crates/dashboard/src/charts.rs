//! dashboard/charts.py: the ticker picker, and daily bars + moving averages + display-only indicators + the bot's
//! own buys and sells for one ticker. pandas' rolling / ewm arithmetic is reproduced step by step.
use crate::{f, num, obj, py_str, truthy, Ctx};
use bots::common;
use serde_json::{json, Value};
use signals::num::{np_sum, rolling_max, rolling_mean, rolling_min, NAN};

const FOLDERS: [&str; 4] = ["live", "raw", "sp500", "nasdaq100"];

/// PLAN_LINE `^(BUY|SELL) (\d+) ([A-Za-z0-9\-]+) LMT ([\d.]+)` -> (side, qty, ticker, limit text)
pub fn plan_line(line: &str) -> Option<(String, String, String, String)> {
    let (side, rest) = if let Some(r) = line.strip_prefix("BUY ") { ("BUY", r) } else { ("SELL", line.strip_prefix("SELL ")?) };
    let qn = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if qn == 0 || rest[qn..].chars().next() != Some(' ') {
        return None;
    }
    let qty = &rest[..qn];
    let rest = &rest[qn + 1..];
    let tn = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').count();
    if tn == 0 {
        return None;
    }
    let tk = &rest[..tn];
    let rest = rest[tn..].strip_prefix(" LMT ")?;
    let pn = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').count();
    if pn == 0 {
        return None;
    }
    Some((side.into(), qty.into(), tk.into(), rest[..pn].into()))
}

fn trades(ctx: &Ctx) -> Vec<Value> {
    crate::csv_rows(&ctx.logs("trades.csv"), None)
}

/// charts.known: every ticker the bot knows (universe, every book's list, every research list).
pub fn known(s: &Value) -> Vec<String> {
    let mut out: Vec<String> = s["universe"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    let mut add = |v: &Value| {
        for t in v.as_array().into_iter().flatten().filter_map(Value::as_str) {
            if !out.iter().any(|x| x == t) {
                out.push(t.into());
            }
        }
    };
    for (_, b) in tradecore::config::books(s) {
        add(&b["candidates"]);
    }
    for (_, r) in s["research"].as_object().into_iter().flatten() {
        add(r.get("candidates").unwrap_or(&Value::Null));
    }
    out
}

/// charts.groups: what you hold / traded / have planned first, then every list.
pub fn groups(ctx: &Ctx, s: &Value, state: &Value) -> Result<Value, String> {
    let empty = json!({"core": {"ticker": ""}, "sleeves": [], "pending": []});
    let state = if truthy(state) { state } else { &empty };
    let mut held: Vec<Value> = vec![];
    if truthy(state["core"].get("ticker").unwrap_or(&Value::Null)) {
        held.push(state["core"]["ticker"].clone());
    }
    for t in state["sleeves"].as_array().into_iter().flatten() {
        held.push(t["ticker"].clone());
    }
    let traded: Vec<Value> = trades(ctx).iter().map(|r| r.get("ticker").cloned().unwrap_or(Value::Null)).collect();
    let mut planned = vec![];
    for k in ["evening", "us_evening"] {
        let p = ctx.read(&format!("plan_{k}.json"), Value::Null);
        for line in p.get("orders").and_then(Value::as_array).into_iter().flatten() {
            if let Some((_, _, t, _)) = line.as_str().and_then(plan_line) {
                planned.push(json!(t));
            }
        }
    }
    let mut out = vec![("Held now".to_string(), held), ("Traded".into(), traded), ("In tonight's plan".into(), planned),
                       ("Core".into(), vec![s["core"]["risk_asset"].clone(), s["core"]["safe_asset"].clone()])];
    for (_, c) in tradecore::config::books(s) {
        out.push((py_str(&c["name"]), c["candidates"].as_array().cloned().unwrap_or_default()));
    }
    Ok(Value::Array(out.into_iter().filter(|(_, t)| !t.is_empty()).map(|(n, t)| {
        let mut u: Vec<Value> = vec![];
        for x in t {
            if !u.contains(&x) {
                u.push(x);
            }
        }
        json!({"name": n, "tickers": u})
    }).collect()))
}

/// Series.rolling(w, min_periods=w).var(ddof=0): pandas' Welford add/remove with Kahan terms and the
/// consecutive-same-value rule (checked bit for bit against pandas 3.1).
pub fn rolling_var0(v: &[f64], w: usize) -> Vec<f64> {
    let n = v.len();
    let mut out = vec![NAN; n];
    let (mut nobs, mut mean, mut ssq, mut ca, mut cr) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let mut same: i64 = 0;
    let mut prev = 0.0f64;
    let add = |val: f64, nobs: &mut f64, mean: &mut f64, ssq: &mut f64, ca: &mut f64, same: &mut i64, prev: &mut f64| {
        if val != val {
            return;
        }
        *nobs += 1.0;
        if val == *prev { *same += 1 } else { *same = 1 }
        *prev = val;
        let pm = *mean - *ca;
        let y = val - *ca;
        let t = y - *mean;
        *ca = t + *mean - y;
        *mean = if *nobs != 0.0 { *mean + t / *nobs } else { 0.0 };
        *ssq += (val - pm) * (val - *mean);
    };
    for i in 0..n {
        let s = (i + 1).saturating_sub(w);
        if i == 0 {
            prev = v[s];
            same = 0;
            nobs = 0.0;
            mean = 0.0;
            ssq = 0.0;
            ca = 0.0;
            cr = 0.0;
            for j in s..=i {
                add(v[j], &mut nobs, &mut mean, &mut ssq, &mut ca, &mut same, &mut prev);
            }
        } else {
            for j in i.saturating_sub(w)..s {
                let val = v[j];
                if val == val {
                    nobs -= 1.0;
                    if nobs != 0.0 {
                        let pm = mean - cr;
                        let y = val - cr;
                        let t = y - mean;
                        cr = t + mean - y;
                        mean -= t / nobs;
                        ssq -= (val - pm) * (val - mean);
                    } else {
                        mean = 0.0;
                        ssq = 0.0;
                    }
                }
            }
            add(v[i], &mut nobs, &mut mean, &mut ssq, &mut ca, &mut same, &mut prev);
        }
        if nobs >= w.max(1) as f64 && nobs > 0.0 {
            out[i] = if nobs == 1.0 || same as f64 >= nobs { 0.0 } else { ssq / nobs };
        }
    }
    out
}

/// zsqrt: sqrt, 0 for a negative variance
fn zsqrt(v: &[f64]) -> Vec<f64> {
    v.iter().map(|&x| if x < 0.0 { 0.0 } else { x.sqrt() }).collect()
}

/// Series.ewm(span=n, adjust=False, min_periods=minp).mean()
pub fn ewm_span(vals: &[f64], span: f64, minp: usize) -> Vec<f64> {
    let n = vals.len();
    let mut out = vec![NAN; n];
    if n == 0 {
        return out;
    }
    let minp = minp.max(1);
    let com = (span - 1.0) / 2.0;
    let alpha = 1.0 / (1.0 + com);
    let old_wt_factor = 1.0 - alpha;
    let new_wt = alpha;
    let mut weighted = vals[0];
    let mut nobs = (weighted == weighted) as usize;
    out[0] = if nobs >= minp { weighted } else { NAN };
    let mut old_wt = 1.0f64;
    for i in 1..n {
        let cur = vals[i];
        let obs = cur == cur;
        nobs += obs as usize;
        if weighted == weighted {
            old_wt *= old_wt_factor;
            if obs {
                if weighted != cur {
                    weighted = old_wt * weighted + new_wt * cur;
                    weighted /= old_wt + new_wt;
                }
                old_wt = 1.0;
            }
        } else if obs {
            weighted = cur;
        }
        out[i] = if nobs >= minp { weighted } else { NAN };
    }
    out
}

/// charts._wilder: the first value is the plain mean of the first n values (numpy), then (prev*(n-1)+x)/n.
pub fn wilder(v: &[f64], n: usize) -> Vec<f64> {
    let len = v.len();
    let mut out = vec![NAN; len];
    let start = v.iter().position(|x| !x.is_nan()).unwrap_or(len);
    if len - start >= n {
        let k = start + n - 1;
        out[k] = np_sum(&v[start..=k]) / n as f64;
        for i in k + 1..len {
            out[i] = (out[i - 1] * (n as f64 - 1.0) + v[i]) / n as f64;
        }
    }
    out
}

fn diff(c: &[f64]) -> Vec<f64> {
    (0..c.len()).map(|i| if i == 0 { NAN } else { c[i] - c[i - 1] }).collect()
}

/// clip(lower=0): NaN stays NaN
fn clip0(v: &[f64]) -> Vec<f64> {
    v.iter().map(|&x| if x.is_nan() { x } else if x < 0.0 { 0.0 } else { x }).collect()
}

/// charts.indicators: (name, series) in Python's order.
pub fn indicators(hi: &[f64], lo: &[f64], c: &[f64]) -> Vec<(&'static str, Vec<f64>)> {
    let n = c.len();
    let mid = rolling_mean(c, 20, 20);
    let sd = zsqrt(&rolling_var0(c, 20));
    let d = diff(c);
    let up = wilder(&clip0(&d), 14);
    let dn = wilder(&clip0(&d.iter().map(|x| -x).collect::<Vec<_>>()), 14);
    let rsi: Vec<f64> = (0..n).map(|i| {
        if up[i].is_nan() {
            NAN
        } else if dn[i] != 0.0 {
            100.0 - 100.0 / (1.0 + up[i] / dn[i])
        } else {
            100.0
        }
    }).collect();
    let e12 = ewm_span(c, 12.0, 0);
    let e26 = ewm_span(c, 26.0, 0);
    let macd: Vec<f64> = (0..n).map(|i| if i >= 25 { e12[i] - e26[i] } else { NAN }).collect();
    let sig = ewm_span(&macd, 9.0, 9);
    let tr: Vec<f64> = (0..n).map(|i| {
        let a = hi[i] - lo[i];
        let (b, cc) = if i == 0 { (NAN, NAN) } else { ((hi[i] - c[i - 1]).abs(), (lo[i] - c[i - 1]).abs()) };
        // DataFrame.max(axis=1), skipna
        [a, b, cc].iter().copied().filter(|x| !x.is_nan()).fold(NAN, |m, x| if m.is_nan() || x > m { x } else { m })
    }).collect();
    let atr = wilder(&tr, 14);
    vec![
        ("ema9", ewm_span(c, 9.0, 9)),
        ("ema21", ewm_span(c, 21.0, 21)),
        ("bb_mid", mid.clone()),
        ("bb_up", (0..n).map(|i| mid[i] + 2.0 * sd[i]).collect()),
        ("bb_lo", (0..n).map(|i| mid[i] - 2.0 * sd[i]).collect()),
        ("hi52", rolling_max(hi, 252, 252)),
        ("lo52", rolling_min(lo, 252, 252)),
        ("rsi", rsi),
        ("macd", macd.clone()),
        ("macd_sig", sig.clone()),
        ("macd_hist", (0..n).map(|i| macd[i] - sig[i]).collect()),
        ("atr_pct", (0..n).map(|i| atr[i] / c[i]).collect()),
    ]
}

fn r4(v: f64) -> Value {
    if v.is_nan() { Value::Null } else { f(bots::pyjson::round(v, 4)) }
}

/// The KeyError text the server returns: str(KeyError(msg)).strip("'\"")
fn key_error(msg: &str) -> String {
    common::py_str_repr(msg).trim_matches(|c| c == '\'' || c == '"').to_string()
}

fn opt_float(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_str) {
        None | Some("") | Some("nan") => Value::Null,
        Some(x) => crate::status::py_float_str(x).map(f).unwrap_or(Value::Null),
    }
}

/// charts.chart. Err((true, msg)) = the 404 "unknown ticker" answer, Err((false, msg)) = a 500.
pub fn chart(ctx: &Ctx, s: &Value, ticker: &str, state: &Value) -> Result<Value, (bool, String)> {
    let ok_name = !ticker.is_empty() && ticker.chars().count() <= 12 && ticker.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !ok_name || !known(s).iter().any(|k| k == ticker) {
        return Err((true, key_error(&format!("unknown ticker {}", common::py_str_repr(ticker)))));
    }
    let bars = FOLDERS.iter().find(|fd| ctx.root.join("data").join(fd).join(format!("{ticker}.csv")).exists())
        .map(|fd| tradecore::bars::load(&ctx.root, fd, ticker));
    let b = match bars {
        Some(Ok(b)) if !b.dates.is_empty() => b,
        Some(Err(e)) => return Err((false, e)),
        _ => return Err((true, key_error(&format!("no prices saved for {ticker}")))),
    };
    let [o, h, l, c, v] = &b.cols;
    let last_d = *b.dates.last().unwrap();
    let from = last_d - chrono::Duration::days(3653);           // up to 10 years: the chart pans and zooms through all of it
    let cut: Vec<usize> = (0..b.dates.len()).filter(|&i| b.dates[i] >= from).collect();
    let mut rows = vec![];
    for &i in &cut {
        let vol = if v[i].is_nan() { return Err((false, "ValueError: cannot convert float NaN to integer".into())) } else { v[i].trunc() as i64 };
        rows.push(json!([b.dates[i].format("%Y-%m-%d").to_string(), r4(o[i]), r4(h[i]), r4(l[i]), r4(c[i]), vol]));
    }
    let sma: Vec<(usize, Vec<f64>)> = [20usize, 50, 200].iter().map(|&n| (n, rolling_mean(c, n, n))).collect();

    let mut holds: Vec<Value> = vec![];
    let mine: Vec<Value> = trades(ctx).into_iter().filter(|t| t.get("ticker").and_then(Value::as_str) == Some(ticker)).collect();
    for (i, t) in mine.iter().enumerate() {
        let g = |k: &str| t.get(k).cloned().unwrap_or(Value::Null);
        let sh = t.get("shares").and_then(Value::as_str).filter(|x| !x.is_empty()).unwrap_or("0");
        let shares = crate::status::py_float_str(sh).ok_or((false, format!("ValueError: could not convert string to float: '{sh}'")))?;
        let fl = |k: &str| -> Result<Value, (bool, String)> {
            let x = t.get(k).and_then(Value::as_str).ok_or((false, format!("KeyError: '{k}'")))?;
            crate::status::py_float_str(x).map(f).ok_or((false, format!("ValueError: could not convert string to float: '{x}'")))
        };
        holds.push(obj(vec![("id", json!(format!("c{i}"))), ("book", t.get("book").cloned().unwrap_or(json!("sleeve"))),
                            ("shares", json!(shares.trunc() as i64)), ("entry_date", g("entry_date")), ("entry_px", fl("entry_px")?),
                            ("exit_date", g("exit_date")), ("exit_px", fl("exit_px")?), ("why", t.get("why").cloned().unwrap_or(json!(""))),
                            ("ret", opt_float(t.get("ret"))), ("pnl_usd", opt_float(t.get("pnl_usd"))), ("open", json!(false))]));
    }
    if truthy(state) {
        let c0 = state.get("core").cloned().unwrap_or(json!({}));
        if c0.get("ticker").and_then(Value::as_str) == Some(ticker) && truthy(c0.get("shares").unwrap_or(&Value::Null)) {
            let g = |k: &str| c0.get(k).cloned().unwrap_or(Value::Null);
            holds.push(obj(vec![("id", json!("core")), ("book", json!("core")), ("shares", g("shares")), ("entry_date", g("entry_date")),
                                ("entry_px", g("entry_px")), ("exit_date", Value::Null), ("exit_px", Value::Null), ("stop", Value::Null),
                                ("why", json!("still held")), ("open", json!(true))]));
        }
        for t in state["sleeves"].as_array().into_iter().flatten() {
            if t["ticker"].as_str() == Some(ticker) {
                let g = |k: &str| t.get(k).cloned().unwrap_or(Value::Null);
                holds.push(obj(vec![("id", t.get("entry_ref").cloned().unwrap_or(json!("open"))),
                                    ("book", t.get("book").cloned().unwrap_or(json!("sleeve"))), ("shares", g("shares")),
                                    ("entry_date", g("entry_date")), ("entry_px", g("entry_px")), ("exit_date", Value::Null),
                                    ("exit_px", Value::Null), ("stop", g("stop_px")), ("why", json!("still held")), ("open", json!(true))]));
            }
        }
    }
    let last = *c.last().unwrap();
    for hd in holds.iter_mut() {
        if hd["open"] == true && truthy(hd.get("entry_px").unwrap_or(&Value::Null)) {
            let r = last / num(&hd["entry_px"]) - 1.0;
            hd.as_object_mut().unwrap().insert("ret".into(), f(r));
        }
    }

    // tonight's plan: shown until the trader has acted on it, then only while its order still waits at IBKR
    let waiting = state["pending"].as_array().into_iter().flatten()
        .any(|o| o.get("ticker").and_then(Value::as_str) == Some(ticker));
    let mut planned = vec![];
    for k in ["evening", "us_evening"] {
        let p = ctx.read(&format!("plan_{k}.json"), Value::Null);
        let acted = if k == "evening" { "last_run" } else { "last_us_evening" };
        let done = match (p.get("day").and_then(Value::as_str), state.get(acted).and_then(Value::as_str)) {
            (Some(day), Some(last)) => day <= last,
            _ => false,
        };
        if done && !waiting {
            continue;
        }
        for line in p.get("orders").and_then(Value::as_array).into_iter().flatten() {
            let Some(text) = line.as_str() else { continue };
            if let Some((side, qty, t, lim)) = plan_line(text) {
                if t == ticker {
                    let limit = crate::status::py_float_str(&lim).ok_or((false, format!("ValueError: could not convert string to float: '{lim}'")))?;
                    planned.push(json!({"side": side, "qty": qty.parse::<i64>().unwrap_or(0), "limit": f(limit), "run": k,
                                        "day": p.get("day").cloned().unwrap_or(Value::Null), "text": text}));
                }
            }
        }
    }
    let mut in_books: Vec<Value> = tradecore::config::books(s).into_iter()
        .filter(|(_, b)| b["candidates"].as_array().map(|a| a.iter().any(|x| x == ticker)).unwrap_or(false))
        .map(|(_, b)| b["name"].clone()).collect();
    if s["core"]["risk_asset"] == ticker || s["core"]["safe_asset"] == ticker {
        in_books.insert(0, json!("Core"));
    }
    let cur = s["universe"].get(ticker).and_then(|u| u.get("ibkr")).and_then(|i| i.get("currency")).cloned().unwrap_or(json!("USD"));
    let mut sm = serde_json::Map::new();
    for (n, x) in &sma {
        sm.insert(n.to_string(), Value::Array(cut.iter().map(|&i| r4(x[i])).collect()));
    }
    let mut ind = serde_json::Map::new();
    for (k, x) in indicators(h, l, c) {
        ind.insert(k.into(), Value::Array(cut.iter().map(|&i| r4(x[i])).collect()));
    }
    Ok(obj(vec![("ticker", json!(ticker)), ("currency", cur), ("lists", Value::Array(in_books)), ("bars", Value::Array(rows)),
                ("last", f(last)), ("sma", Value::Object(sm)), ("ind", Value::Object(ind)), ("holds", Value::Array(holds)),
                ("planned", Value::Array(planned))]))
}
