//! backtest: the Rust port of src/sleeves.py (simulate, stats, window, basket trades, funnel, locked test) and the
//! sleeve part of src/history.py (yearly, judge, gate). Phase 3 of docs/RUST_PORT.md.
//!
//! Tie order: Python sorts pooled basket trades with pandas' default (numpy quicksort, AVX2 SIMD argsort here), which
//! does not keep the order of trades entered the same day. Rust uses a stable sort (ticker order of the basket).
//! The trade multiset is identical; sums agree to ~1e-15; `max_dd`/`total` (information only, never gated) depend on
//! the tie order. See rust/HANDOVER.md "For the user".
//!
//! Summation order: when any ticker of a basket has no trades, pandas' concat makes the pooled `ret`/`days` columns
//! dtype object, and numpy then sums them one by one (left to right) instead of pairwise. `Pool.object` carries that
//! so the sums match to the bit. (Series.mean() converts to float64 first, so means stay pairwise; to_csv writes the
//! object date columns as "YYYY-MM-DD 00:00:00".)
pub mod account;
pub mod engine;
pub mod portfolio;

use chrono::NaiveDate;
use serde_json::{json, Map, Value};
use signals::num::{np_sum, NAN};
use signals::{Ctx, Idea, Params};
use std::path::Path;
use tradecore::bars::Panel;

#[derive(Debug, Clone, PartialEq)]
pub struct Trade {
    pub ticker: String,
    pub entry: NaiveDate,
    pub exit: NaiveDate,
    pub days: i64,
    pub ret: f64,
    pub why: &'static str,
}

impl Trade {
    pub fn to_json(&self) -> Value {
        json!({"ticker": self.ticker, "entry": self.entry.to_string(), "exit": self.exit.to_string(),
               "days": self.days, "ret": self.ret, "why": self.why})
    }
}

/// src/sleeves.py simulate: signal at close -> fill at next open; stop at the broker (gap: at the open);
/// exit signal or max days -> next open that exists; still open at the end -> last close.
pub fn simulate(panel: &Panel, ticker: &str, sig: &signals::Sig, stop: f64, max_days: usize, cost: f64) -> Result<Vec<Trade>, String> {
    let j = panel.keys.iter().position(|k| k == ticker).ok_or(format!("{ticker} not in panel"))?;
    let o = &panel.fields["open"][j];
    let lo = &panel.fields["low"][j];
    let c = &panel.fields["close"][j];
    let dates = &panel.dates;
    let n = o.len();
    let mut rows = vec![];
    let mut i = 0usize;
    while n > 0 && i < n - 1 {
        if !sig.entry[i] || o[i + 1].is_nan() {
            i += 1;
            continue;
        }
        let k0 = i + 1;
        let px_in = o[k0];
        let stop_px = px_in * (1.0 - stop);
        let mut k = k0;
        let mut out: Option<(f64, &'static str)> = None;
        while k < n {
            if k > k0 && o[k] <= stop_px {
                out = Some((o[k], "stop-gap"));
                break;
            }
            if lo[k] <= stop_px {
                out = Some((stop_px, "stop"));
                break;
            }
            let held = k - k0 + 1;
            if sig.exit[k] || held >= max_days {
                let mut nxt = k + 1;
                while nxt < n && o[nxt].is_nan() {
                    nxt += 1;
                }
                if nxt < n {
                    out = Some((o[nxt], if sig.exit[k] { "exit" } else { "max-days" }));
                    k = nxt;
                }
                break;
            }
            k += 1;
        }
        let (px_out, why) = match out {
            Some(x) => x,
            None => {
                k = k.min(n - 1);
                (c[k], "open")
            }
        };
        rows.push(Trade { ticker: ticker.to_string(), entry: dates[k0], exit: dates[k], days: (k - k0 + 1) as i64,
                          ret: px_out / px_in - 1.0 - 2.0 * cost, why });
        i = k;
    }
    Ok(rows)
}

/// Pooled trades plus whether pandas would hold them in object-dtype columns (sequential sums).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pool {
    pub trades: Vec<Trade>,
    pub object: bool,
}

impl Pool {
    pub fn float(trades: Vec<Trade>) -> Self {
        Pool { trades, object: false }
    }
}

/// Series.sum(): pairwise for float64 columns, left to right for object columns.
fn col_sum(v: &[f64], object: bool) -> f64 {
    if !object {
        return np_sum(v);
    }
    match v.split_first() {
        None => 0.0,
        Some((a, rest)) => rest.iter().fold(*a, |s, x| s + x),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub trades: usize,
    pub win_rate: f64,
    pub avg_trade: f64,
    pub profit_factor: f64,
    pub total: f64,
    pub max_dd: f64,
    pub avg_days: f64,
}

/// A float as JSON; NaN / inf become the strings "NaN" / "Infinity", turned into Python's bare tokens by `py_json`.
pub fn jf(x: f64) -> Value {
    if x.is_nan() { json!("NaN") } else if x.is_infinite() { json!(if x > 0.0 { "Infinity" } else { "-Infinity" }) } else { json!(x) }
}

/// JSON text as Python's json.dumps writes it (bare NaN / Infinity); `pretty` = indent=2.
pub fn py_json(v: &Value, pretty: bool) -> String {
    let s = if pretty { serde_json::to_string_pretty(v).unwrap() } else { serde_json::to_string(v).unwrap() };
    s.replace("\"NaN\"", "NaN").replace("\"-Infinity\"", "-Infinity").replace("\"Infinity\"", "Infinity")
}

impl Stats {
    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("trades".into(), json!(self.trades));
        m.insert("win_rate".into(), jf(self.win_rate));
        m.insert("avg_trade".into(), jf(self.avg_trade));
        m.insert("profit_factor".into(), jf(self.profit_factor));
        m.insert("total".into(), jf(self.total));
        m.insert("max_dd".into(), jf(self.max_dd));
        m.insert("avg_days".into(), jf(self.avg_days));
        m
    }
}

/// src/sleeves.py stats (pandas reductions: numpy pairwise sums, or sequential for object columns; sequential cumprod).
pub fn stats(pool: &Pool) -> Stats {
    let (t, object) = (&pool.trades[..], pool.object);
    if t.is_empty() {
        return Stats { trades: 0, win_rate: NAN, avg_trade: NAN, profit_factor: NAN, total: 0.0, max_dd: 0.0, avg_days: NAN };
    }
    let n = t.len() as f64;
    let ret: Vec<f64> = t.iter().map(|x| x.ret).collect();
    let pos: Vec<f64> = ret.iter().copied().filter(|&r| r > 0.0).collect();
    let neg: Vec<f64> = ret.iter().copied().filter(|&r| r <= 0.0).collect();
    let wins = col_sum(&pos, object);
    let losses = -col_sum(&neg, object);
    let (mut eq, mut cm, mut dd) = (1.0f64, f64::NEG_INFINITY, f64::INFINITY);
    let mut first = true;
    for &r in &ret {
        let g = 1.0 + r;
        eq = if first { g } else { eq * g };
        first = false;
        if eq > cm {
            cm = eq;
        }
        let d = eq / cm.max(1.0) - 1.0;
        if d < dd {
            dd = d;
        }
    }
    let days: Vec<f64> = t.iter().map(|x| x.days as f64).collect();
    Stats {
        trades: t.len(),
        win_rate: pos.len() as f64 / n,
        avg_trade: np_sum(&ret) / n, // Series.mean() turns an object column into float64 first: pairwise
        profit_factor: if losses > 0.0 { wins / losses } else { f64::INFINITY },
        total: eq - 1.0,
        max_dd: dd,
        avg_days: np_sum(&days) / n,
    }
}

pub fn date(s: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(&s[..10.min(s.len())], "%Y-%m-%d").map_err(|e| format!("bad date {s}: {e}"))
}

/// src/sleeves.py window: trades entered in [start, end] (end None = open).
pub fn window(t: &Pool, start: NaiveDate, end: Option<NaiveDate>) -> Pool {
    Pool { trades: t.trades.iter().filter(|x| x.entry >= start && end.map_or(true, |e| x.entry <= e)).cloned().collect(), object: t.object }
}

/// The trades of one group (groupby keeps the column dtype).
fn group(t: &Pool, keep: impl Fn(&Trade) -> bool) -> Pool {
    Pool { trades: t.trades.iter().filter(|x| keep(x)).cloned().collect(), object: t.object }
}

/// trades_for: one idea (central + overrides) on one ticker, optionally behind the look-ahead guard.
pub fn trades_for(ctx: &Ctx, idea: &Idea, ticker: &str, over: &Params, cost: f64, guard: bool) -> Result<Vec<Trade>, String> {
    let p = signals::merged(&idea.central, over);
    if guard {
        let picks = signals::default_picks(ctx.panel.dates.len(), 30, 7, 260);
        signals::check_no_lookahead(|pp| signals::rule(&Ctx::new(pp), &idea.rule, ticker, &p), ctx.panel, &picks)?;
    }
    let sig = signals::rule(ctx, &idea.rule, ticker, &p)?;
    simulate(ctx.panel, ticker, &sig, idea.stop, idea.max_days, cost)
}

/// basket_trades: the rule on every ticker, trades pooled and sorted by entry (stable: ties keep basket order).
pub fn basket_trades(ctx: &Ctx, idea: &Idea, tickers: &[String], over: &Params, cost: f64, guard: bool) -> Result<Pool, String> {
    let mut all = vec![];
    let mut object = false;
    for tk in tickers {
        let t = trades_for(ctx, idea, tk, over, cost, guard)?;
        object |= t.is_empty();
        all.extend(t);
    }
    all.sort_by_key(|t| t.entry);
    Ok(Pool { trades: all, object })
}

fn g(gates: &Value, k: &str) -> f64 {
    gates[k].as_f64().unwrap_or(NAN)
}

/// passes: enough trades, average trade and profit factor at or above the gates.
pub fn passes(st: &Stats, gates: &Value) -> bool {
    st.trades as f64 >= g(gates, "min_trades") && st.avg_trade >= g(gates, "min_avg_trade") && st.profit_factor >= g(gates, "min_profit_factor")
}

fn by_ticker(idea: &str, t: &Pool) -> Vec<Value> {
    let mut names: Vec<&String> = t.trades.iter().map(|x| &x.ticker).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .map(|tk| {
            let tt = group(t, |x| &x.ticker == tk);
            let mut m = Map::new();
            m.insert("idea".into(), json!(idea));
            m.insert("ticker".into(), json!(tk));
            m.extend(stats(&tt).to_map());
            Value::Object(m)
        })
        .collect()
}

/// A basket: where its candidates sit in the settings, result suffix, price folder (src/baskets.py).
pub fn basket(name: &str) -> Option<(&'static [&'static str], &'static str, &'static str)> {
    Some(match name {
        "etf" => (&["sleeves"][..], "", "raw"),
        "stocks" => (&["stock_sleeve"][..], "_stocks", "raw"),
        "nasdaq100" => (&["research", "nasdaq100"][..], "_nasdaq100", "nasdaq100"),
        "sp500" => (&["research", "sp500"][..], "_sp500", "sp500"),
        "eu50" => (&["research", "eu50"][..], "_eu50", "eu50"),
        "crypto" => (&["research", "crypto"][..], "_crypto", "crypto"),
        "metals" => (&["research", "metals"][..], "_metals", "long"),
        _ => return None,
    })
}

pub fn basket_tickers(s: &Value, name: &str) -> Result<Vec<String>, String> {
    let (path, _, _) = basket(name).ok_or(format!("unknown basket {name}"))?;
    let mut node = s;
    for k in path {
        node = &node[*k];
    }
    Ok(node["candidates"].as_array().ok_or("no candidates")?.iter().filter_map(|x| x.as_str().map(String::from)).collect())
}

fn sdate(s: &Value, k: &str) -> Result<NaiveDate, String> {
    date(s["windows"][k].as_str().ok_or(format!("windows.{k}"))?)
}

/// src/sleeves.py funnel: (per-idea verdict rows, per-ticker rows), every SLEEVE_IDEAS rule as a basket.
pub fn funnel(s: &Value, panel: &Panel, tks: &[String]) -> Result<(Vec<Value>, Vec<Value>), String> {
    let gates = &s["sleeves"]["gates_train"];
    let cost = s["costs"]["cost_per_side"].as_f64().ok_or("cost")?;
    let (ts, te) = (sdate(s, "train_start")?, sdate(s, "train_end")?);
    let ctx = Ctx::new(panel);
    let (mut rows, mut per) = (vec![], vec![]);
    for (name, idea) in signals::sleeve_ideas() {
        let t = window(&basket_trades(&ctx, &idea, tks, &Params::new(), cost, true)?, ts, Some(te));
        let st = stats(&t);
        let mut nb_pf = f64::INFINITY;
        let mut first = true;
        for o in &idea.neighbors {
            let x = stats(&window(&basket_trades(&ctx, &idea, tks, o, cost, false)?, ts, Some(te)));
            // Python min(): NaN only wins when it comes first
            if first || x.profit_factor < nb_pf {
                nb_pf = x.profit_factor;
            }
            first = false;
        }
        let base_ok = passes(&st, gates);
        let nb_ok = nb_pf >= g(gates, "neighbor_min_profit_factor");
        let fail = if base_ok && nb_ok {
            ""
        } else if (st.trades as f64) < g(gates, "min_trades") {
            "trades"
        } else if st.avg_trade < g(gates, "min_avg_trade") {
            "avg"
        } else if st.profit_factor < g(gates, "min_profit_factor") {
            "pf"
        } else {
            "neighbors"
        };
        let mut m = Map::new();
        m.insert("idea".into(), json!(name));
        m.extend(st.to_map());
        m.insert("worst_neighbor_pf".into(), jf(nb_pf));
        m.insert("pass".into(), json!(base_ok && nb_ok));
        m.insert("failed_on".into(), json!(fail));
        rows.push(Value::Object(m));
        per.extend(by_ticker(&name, &t));
    }
    Ok((rows, per))
}

/// The run-once locked test (src/sleeves.py --lock), writing `<out>/lock/sleeves<sfx>.json` + trade lists.
/// Refuses to repeat an idea that already has a locked run unless `force`. Returns (message, ideas run now).
/// `out` is the results folder; the parity tests pass a temp folder (never the real results/).
pub fn locked_test(root: &Path, s: &Value, panel: &Panel, tks: &[String], sfx: &str, survivors: &[String], want: &[String],
                   force: bool, out: &Path, now: &str) -> Result<(String, Vec<Value>), String> {
    let lock_file = out.join("lock").join(format!("sleeves{sfx}.json"));
    let old: Option<Value> = if lock_file.exists() {
        Some(serde_json::from_str(&std::fs::read_to_string(&lock_file).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let mut done: Vec<String> = vec![];
    if let Some(o) = &old {
        if let Some(r) = o["runs"].as_object() {
            done.extend(r.keys().cloned());
        }
        for ln in o["table"].as_str().unwrap_or("").lines().skip(1) {
            if let Some(w) = ln.split_whitespace().next() {
                done.push(w.to_string());
            }
        }
    }
    let mut surv: Vec<String> = survivors.to_vec();
    if !want.is_empty() {
        surv.retain(|i| want.contains(i));
    }
    let mut old = old;
    if old.is_some() && !force {
        let new: Vec<String> = surv.iter().filter(|i| !done.contains(i)).cloned().collect();
        if new.is_empty() {
            return Ok((format!("Locked test already run on {}", old.as_ref().unwrap()["run_at"].as_str().unwrap_or("?")), vec![]));
        }
        surv = new;
    } else {
        old = None;
    }
    if surv.is_empty() {
        return Ok(("No survivors from training: nothing to lock-test.".into(), vec![]));
    }
    let gates = &s["sleeves"]["gates_lock"];
    let cost = s["costs"]["cost_per_side"].as_f64().ok_or("cost")?;
    let ls = sdate(s, "lock_start")?;
    let ideas = signals::ideas(root);
    let ctx = Ctx::new(panel);
    std::fs::create_dir_all(out.join("lock")).map_err(|e| e.to_string())?;
    let mut rows = vec![];
    for name in &surv {
        let idea = &ideas.iter().find(|(k, _)| k == name).ok_or(format!("unknown idea {name}"))?.1;
        let t = window(&basket_trades(&ctx, idea, tks, &Params::new(), cost, true)?, ls, None);
        let st = stats(&t);
        let mut csv = String::from("ticker,entry,exit,days,ret,why\n");
        for x in &t.trades {
            // object columns (see Pool) hold Timestamps, which to_csv writes with their time
            let tm = if t.object { " 00:00:00" } else { "" };
            csv += &format!("{},{}{tm},{}{tm},{},{},{}\n", x.ticker, x.entry, x.exit, x.days, py_repr(x.ret), x.why);
        }
        std::fs::write(out.join("lock").join(format!("sleeve{sfx}_{name}_trades.csv")), csv).map_err(|e| e.to_string())?;
        let mut m = Map::new();
        m.insert("idea".into(), json!(name));
        m.extend(st.to_map());
        m.remove("total");
        m.remove("max_dd");
        m.insert("pass".into(), json!(passes(&st, gates)));
        rows.push(Value::Object(m));
    }
    let ran: Vec<&str> = rows.iter().map(|r| r["idea"].as_str().unwrap()).collect();
    let mut passed: Vec<Value> = old.as_ref().and_then(|o| o["passed"].as_array().cloned()).unwrap_or_default();
    passed.extend(rows.iter().filter(|r| r["pass"] == json!(true)).map(|r| r["idea"].clone()));
    let mut runs = old.as_ref().and_then(|o| o["runs"].as_object().cloned()).unwrap_or_default();
    for i in &ran {
        runs.insert(i.to_string(), json!(now));
    }
    let mut all_rows: Vec<Value> = old.as_ref().and_then(|o| o["rows"].as_array().cloned()).unwrap_or_default();
    all_rows.retain(|r| !ran.contains(&r["idea"].as_str().unwrap_or("")));
    all_rows.extend(rows.iter().cloned());
    let table = {
        let mut t = String::from("idea trades win_rate avg_trade profit_factor avg_days pass");
        for r in &rows {
            t += &format!("\n{} {} {} {} {} {} {}", r["idea"].as_str().unwrap(), r["trades"], r["win_rate"], r["avg_trade"],
                          r["profit_factor"], r["avg_days"], r["pass"]);
        }
        match &old {
            Some(o) => format!("{}\n{}", o["table"].as_str().unwrap_or(""), t.lines().skip(1).collect::<Vec<_>>().join("\n")),
            None => t,
        }
    };
    let run_at = old.as_ref().and_then(|o| o["run_at"].as_str().map(String::from)).unwrap_or(now.to_string());
    let doc = json!({"run_at": run_at, "table": table, "passed": passed, "runs": runs, "rows": all_rows});
    std::fs::write(&lock_file, py_json(&doc, true)).map_err(|e| e.to_string())?;
    Ok((format!("Passed: {} of {}", rows.iter().filter(|r| r["pass"] == json!(true)).count(), rows.len()), rows))
}

/// Python's repr of a float (shortest round-trip), as pandas writes it to CSV.
pub fn py_repr(x: f64) -> String {
    if x.is_nan() {
        return String::new();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    // shortest round-trip digits, then CPython's float_repr_style: scientific when exp < -4 or exp >= 16
    let e = format!("{:e}", x.abs());
    let (mant, exp) = e.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let sign = if x < 0.0 { "-" } else { "" };
    if exp < -4 || exp >= 16 {
        let m = if digits.len() > 1 { format!("{}.{}", &digits[..1], &digits[1..]) } else { digits.clone() };
        return format!("{sign}{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    let s = if exp < 0 {
        format!("0.{}{}", "0".repeat((-exp - 1) as usize), digits)
    } else {
        let int_len = exp as usize + 1;
        if digits.len() <= int_len {
            format!("{}{}.0", digits, "0".repeat(int_len - digits.len()))
        } else {
            format!("{}.{}", &digits[..int_len], &digits[int_len..])
        }
    };
    format!("{sign}{s}")
}

// ---------------------------------------------------------------- history (src/history.py, sleeve rules)

/// yearly: per entry year (ascending), stats of that year's trades.
pub fn yearly(t: &Pool) -> Vec<Value> {
    use chrono::Datelike;
    let mut years: Vec<i32> = t.trades.iter().map(|x| x.entry.year()).collect();
    years.sort();
    years.dedup();
    years
        .into_iter()
        .map(|y| {
            let g = group(t, |x| x.entry.year() == y);
            let st = stats(&g);
            json!({"year": y, "trades": st.trades, "avg_trade": st.avg_trade,
                   "pf": if st.profit_factor.is_finite() { json!(round2(st.profit_factor)) } else { Value::Null },
                   "win_rate": st.win_rate})
        })
        .collect()
}

/// Python round(x, nd) for floats: correctly rounded via the shortest repr of x * 10^nd is not exact; use the same
/// algorithm CPython uses (round-half-even on the exact decimal value) through string formatting.
pub fn round_n(x: f64, nd: usize) -> f64 {
    // format! with precision rounds the exact binary value half-to-even, as CPython's round() does
    format!("{:.*}", nd, x).parse().unwrap()
}
fn round2(x: f64) -> f64 {
    round_n(x, 2)
}

/// judge: the history verdict on one rule's 2015-2021 trades.
pub fn judge(s: &Value, t: &Pool) -> Result<Value, String> {
    let hg = &s["history"];
    let h = window(t, sdate(s, "history_start")?, Some(sdate(s, "history_end")?));
    let st = stats(&h);
    let yrs_all = yearly(&h);
    let yrs: Vec<&Value> = yrs_all.iter().filter(|y| y["trades"].as_u64().unwrap() >= 5).collect();
    let good = if yrs.is_empty() {
        0.0
    } else {
        yrs.iter().filter(|y| y["avg_trade"].as_f64().map_or(false, |a| a > 0.0)).count() as f64 / yrs.len() as f64
    };
    let pf = if st.trades > 0 { st.profit_factor } else { 0.0 };
    let mut why = vec![];
    if (st.trades as f64) < g(hg, "min_trades") {
        why.push(format!("only {} trades", st.trades));
    }
    if pf < g(hg, "min_profit_factor") {
        why.push(format!("profit factor {:.2} < {}", pf, py_num(&hg["min_profit_factor"])));
    }
    if good < g(hg, "min_good_years") {
        why.push(format!("good years {}% < {}%", pct0(good), pct0(g(hg, "min_good_years"))));
    }
    Ok(json!({"trades": st.trades, "pf": if pf.is_finite() { json!(round2(pf)) } else { Value::Null },
              "avg_trade": if st.trades == 0 { Value::Null } else { json!(round_n(st.avg_trade, 4)) },
              "win_rate": if st.trades == 0 { Value::Null } else { json!(round_n(st.win_rate, 3)) },
              "good_years": round2(good), "years": yrs_all, "pass": why.is_empty(), "why": why.join("; ")}))
}

fn pct0(x: f64) -> String {
    format!("{:.0}", x * 100.0)
}

fn py_num(v: &Value) -> String {
    match v.as_i64() {
        Some(i) => i.to_string(),
        None => format!("{:?}", v.as_f64().unwrap_or(NAN)),
    }
}

/// all_years: every year from history_start on, tagged with its test period.
pub fn all_years(s: &Value, t: &Pool) -> Result<Vec<Value>, String> {
    let w = &s["windows"];
    let ts: i64 = w["train_start"].as_str().unwrap_or("")[..4].parse().map_err(|_| "train_start")?;
    let te: i64 = w["train_end"].as_str().unwrap_or("")[..4].parse().map_err(|_| "train_end")?;
    Ok(yearly(&window(t, sdate(s, "history_start")?, None))
        .into_iter()
        .map(|mut y| {
            let yr = y["year"].as_i64().unwrap();
            let p = if yr < ts { "history" } else if yr <= te { "training" } else { "locked" };
            y.as_object_mut().unwrap().insert("period".into(), json!(p));
            y
        })
        .collect())
}

/// gate: history verdict for one idea on one basket (prices from data/long/, tickers that have a file).
pub fn gate(root: &Path, s: &Value, idea_name: &str, basket_name: &str) -> Result<Value, String> {
    let all = basket_tickers(s, basket_name)?;
    let have: Vec<String> = all.into_iter().filter(|k| root.join("data").join("long").join(format!("{k}.csv")).exists()).collect();
    if have.is_empty() {
        return Err(format!("no long history for {basket_name}"));
    }
    let panel = tradecore::bars::load_panel(root, &have, true, "long")?;
    let ideas = signals::ideas(root);
    let idea = &ideas.iter().find(|(k, _)| k == idea_name).ok_or(format!("unknown idea {idea_name}"))?.1;
    let cost = s["costs"]["cost_per_side"].as_f64().ok_or("cost")?;
    let t = basket_trades(&Ctx::new(&panel), idea, &have, &Params::new(), cost, false)?;
    let mut r = judge(s, &t)?;
    let m = r.as_object_mut().unwrap();
    m.insert("tickers".into(), json!(have.len()));
    m.insert("all_years".into(), json!(all_years(s, &t)?));
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_empty_and_simple() {
        let st = stats(&Pool::default());
        assert_eq!(st.trades, 0);
        let d = NaiveDate::from_ymd_opt(2022, 1, 3).unwrap();
        let t = |r: f64| Trade { ticker: "X".into(), entry: d, exit: d, days: 2, ret: r, why: "exit" };
        let st = stats(&Pool::float(vec![t(0.1), t(-0.05), t(0.02)]));
        assert_eq!(st.trades, 3);
        assert!((st.profit_factor - 0.12 / 0.05).abs() < 1e-12);
        assert!(st.max_dd < 0.0);
    }

    #[test]
    fn repr_like_python() {
        assert_eq!(py_repr(0.1), "0.1");
        assert_eq!(py_repr(-0.0123), "-0.0123");
        assert_eq!(py_repr(1e-05), "1e-05");
        assert_eq!(py_repr(0.0001), "0.0001");
        assert_eq!(py_repr(12.0), "12.0");
        assert_eq!(py_repr(1.5e16), "1.5e+16");
        assert_eq!(py_repr(123.456), "123.456");
    }

    #[test]
    fn round_like_python() {
        assert_eq!(round_n(2.675, 2), 2.67); // binary 2.67499999...
        assert_eq!(round_n(0.125, 2), 0.12); // exact half -> even
        assert_eq!(round_n(1.3456, 2), 1.35);
    }
}
