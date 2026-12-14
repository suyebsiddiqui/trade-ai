//! The trader (src/bot.py): fills -> state (`sync_fills`), the evening runs (`run_evening`), the morning fill check
//! (`run_morning`), the one-off core trim (`run_trim`) and their helpers. Same steps, same order, same texts as
//! Python, so logs/state.json, logs/trades.csv and the reports stay byte-identical.
//!
//! The state is the JSON of logs/state.json held as a serde_json Value (key order kept): Python mutates a dict,
//! Rust mutates the same tree, so new keys land in the same place. Shares and `filled` keep Python's int / float
//! type (`add`), floats follow Python's operation order.
use crate::common::{append, fnum, inum, py_repr, truthy};
use crate::pyjson::{self, repr};
use broker::Broker;
use chrono::NaiveDate;
use decide::pyfmt::{comma0, fixed, pct};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tradecore::bars::Panel;

pub const EXIT_STOPPED: i32 = 2;
pub const EXIT_NOT_YET: i32 = 3;

/// Where a run reads prices / config (`data`) and writes logs/ and PAUSE (`home`). Both are the project root in
/// production; tests point `home` at a temp folder so the real logs are never touched.
pub struct Rt {
    pub data: PathBuf,
    pub home: PathBuf,
    /// print log lines to stdout (the bot program) or not (the parity tool, whose stdout is JSON)
    pub echo: bool,
}

impl Rt {
    pub fn new(root: &Path) -> Rt {
        Rt { data: root.to_path_buf(), home: root.to_path_buf(), echo: true }
    }
    pub fn logs(&self, f: &str) -> PathBuf {
        let d = self.home.join("logs");
        let _ = std::fs::create_dir_all(&d);
        d.join(f)
    }
    pub fn pause_file(&self) -> PathBuf {
        self.home.join("PAUSE")
    }
}

/// bot.log: "<local iso> [kind] msg" in logs/bot.log (+ logs/alerts.log for ALERT).
pub fn log(rt: &Rt, msg: &str, kind: &str) {
    let line = format!("{} [{}] {}", crate::common::local_iso(), kind, msg);
    if rt.echo {
        println!("{line}");
    }
    append(&rt.logs("bot.log"), &format!("{line}\n"));
    if kind == "ALERT" {
        append(&rt.logs("alerts.log"), &format!("{line}\n"));
    }
}

// ---------------------------------------------------------------- Python-number helpers

/// x + d keeping Python's type: int + int = int, float + int = float.
fn add(v: &Value, d: i64) -> Value {
    if let Some(i) = v.as_i64() {
        json!(i + d)
    } else {
        pyjson::f(fnum(v) + d as f64)
    }
}

fn get_or<'a>(v: &'a Value, k: &str, default: &'a Value) -> &'a Value {
    v.get(k).unwrap_or(default)
}

/// Python str() of a number Value (int stays int, float via repr)
fn num_str(v: &Value) -> String {
    crate::common::py_str(v)
}

fn obj(v: &mut Value) -> &mut Map<String, Value> {
    v.as_object_mut().expect("a JSON object")
}

/// Python `a < b` on two JSON numbers (ints compared exactly)
fn lt(a: &Value, b: &Value) -> bool {
    match (a.as_i64(), b.as_i64()) {
        (Some(x), Some(y)) => x < y,
        _ => fnum(a) < fnum(b),
    }
}

fn nodash(day: &str) -> String {
    day.replace('-', "")
}

/// decide.books(s) as a map
fn books_map(s: &Value) -> Vec<(String, Value)> {
    tradecore::config::books(s)
}

fn book<'a>(bk: &'a [(String, Value)], b: &str) -> Option<&'a Value> {
    bk.iter().find(|e| e.0 == b).map(|e| &e.1)
}

/// IDEAS[idea][3]: the idea's stop-loss
fn idea_stop(rt: &Rt, idea: &str) -> Result<f64, String> {
    signals::ideas(&rt.data).into_iter().find(|e| e.0 == idea).map(|e| e.1.stop).ok_or(format!("KeyError: '{idea}'"))
}

// ---------------------------------------------------------------- state helpers

/// bot.new_state
pub fn new_state(s: &Value) -> Value {
    json!({"cash": pyjson::f(fnum(&s["project"]["starting_cash"])), "core": {"ticker": "", "shares": 0},
           "sleeves": [], "pending": [], "last_equity": null, "last_run": null})
}

/// bot.expected_positions: ticker -> shares (core first, then the sleeves in order)
pub fn expected_positions(state: &Value) -> Vec<(String, i64)> {
    let mut exp: Vec<(String, i64)> = vec![];
    let mut put = |k: &str, q: i64| match exp.iter_mut().find(|e| e.0 == k) {
        Some(e) => e.1 += q,
        None => exp.push((k.to_string(), q)),
    };
    let c = &state["core"];
    if truthy(&c["ticker"]) && truthy(&c["shares"]) {
        put(c["ticker"].as_str().unwrap_or(""), inum(&c["shares"]));
    }
    for t in state["sleeves"].as_array().into_iter().flatten() {
        put(t["ticker"].as_str().unwrap_or(""), inum(&t["shares"]));
    }
    exp
}

/// The last close on or before `gi` (close.ffill().loc[day])
fn px_at(panel: &Panel, tk: &str, gi: usize) -> Result<f64, String> {
    let j = panel.keys.iter().position(|k| k == tk).ok_or(format!("KeyError: '{tk}'"))?;
    let c = &panel.fields["close"][j];
    Ok((0..=gi).rev().map(|i| c[i]).find(|x| !x.is_nan()).unwrap_or(f64::NAN))
}

/// bot.book_equity: cash + positions at px (non-USD converted with fx)
pub fn book_equity(state: &Value, px: &dyn Fn(&str) -> Result<f64, String>, s: &Value, fx: &HashMap<String, f64>)
                   -> Result<f64, String> {
    let r = |tk: &str| -> Result<f64, String> {
        let cur = decide::currency(s, tk);
        if cur == "USD" && !fx.contains_key("USD") {
            return Ok(1.0);
        }
        fx.get(&cur).copied().ok_or(format!("KeyError: '{cur}'"))
    };
    let mut v = fnum(&state["cash"]);
    let c = &state["core"];
    if truthy(&c["ticker"]) {
        let tk = c["ticker"].as_str().unwrap();
        v += fnum(&c["shares"]) * px(tk)? * r(tk)?;
    }
    let mut sum = 0.0;
    for t in state["sleeves"].as_array().into_iter().flatten() {
        let tk = t["ticker"].as_str().unwrap_or("");
        sum += fnum(&t["shares"]) * px(tk)? * r(tk)?;
    }
    Ok(v + sum)
}

/// Python min(a, b) on floats (a unless b < a)
fn pymin(a: f64, b: f64) -> f64 {
    if b < a { b } else { a }
}

/// Python max(a, b) on floats (a unless b > a)
fn pymax(a: f64, b: f64) -> f64 {
    if b > a { b } else { a }
}

// ---------------------------------------------------------------- fills -> state

pub const TRADES_HEADER: &str = "ticker,book,entry_date,entry_px,exit_date,exit_px,shares,currency,ret,pnl_usd,why\n";

/// bot._realized: one row per sale fill in logs/trades.csv, the realised P&L in USD.
#[allow(clippy::too_many_arguments)]
fn realized(rt: &Rt, ticker: &str, book: &str, entry_date: &str, entry_px: Option<f64>, fx_in: f64, qty: i64, px: f64,
            fx_out: f64, comm: f64, today: &str, why: &str) {
    let f = rt.logs("trades.csv");
    let new = !f.exists();
    let ep = entry_px.filter(|x| *x != 0.0); // `if entry_px`: None and 0 are falsy
    let ret = match ep { Some(e) => px / e - 1.0, None => f64::NAN };
    let pnl = match ep { Some(e) => qty as f64 * px * fx_out - comm - qty as f64 * e * fx_in, None => f64::NAN };
    let mut text = String::new();
    if new {
        text.push_str(TRADES_HEADER);
    }
    text.push_str(&format!("{},{},{},{},{},{},{},{},{},{},{}\n", ticker, book, entry_date, fixed(ep.unwrap_or(0.0), 4),
                           today, fixed(px, 4), qty, if fx_out == 1.0 { "USD" } else { "EUR" }, fixed(ret, 4), fixed(pnl, 2), why));
    append(&f, &text);
}

struct Agg {
    qty: i64,
    value: f64,
    comm: f64,
}

/// bot.sync_fills: apply new executions of the bot's own orders to the state. Safe to call repeatedly.
pub fn sync_fills(rt: &Rt, broker: &mut dyn Broker, state: &mut Value, s: &Value, today: &str) -> Result<Vec<String>, String> {
    if !broker.is_real() {
        return sync_fills_with(rt, broker, state, s, today, &[]);
    }
    let (extra, mut msgs) = missed_fills(broker, state);
    let mut out = sync_fills_with(rt, broker, state, s, today, &extra)?;
    msgs.append(&mut out);
    Ok(msgs)
}

/// Not in Python (the Rust cut-over needs it, rust/HANDOVER.md): fills that happened while no bot ran and that the
/// broker no longer reports as executions. A pending order that is neither open nor executed, on a ticker whose
/// broker position moved by exactly what the dead orders on that ticker would have done, is taken as filled at its
/// reference price (the real price is unknown: the message says so). Anything else is left alone, so sync_fills
/// still reports it as "ended with 0/n filled" and the positions check still stops the run.
pub fn missed_fills(broker: &mut dyn Broker, state: &Value) -> (Vec<broker::Execution>, Vec<String>) {
    let seen: Vec<String> = broker.executions().into_iter().map(|e| e.r#ref).collect();
    let open: Vec<String> = broker.open_orders().into_iter().map(|o| o.r#ref).collect();
    let got = broker.positions();
    let exp = expected_positions(state);
    let zero = json!(0);
    let dead: Vec<&Value> = state["pending"].as_array().into_iter().flatten()
        .filter(|p| { let r = p["ref"].as_str().unwrap_or(""); !seen.iter().any(|x| x == r) && !open.iter().any(|x| x == r) })
        .collect();
    let mut tickers: Vec<String> = vec![];
    for p in &dead {
        push_unique(&mut tickers, p["ticker"].as_str().unwrap_or(""));
    }
    let (mut execs, mut msgs) = (vec![], vec![]);
    for tk in tickers {
        // every other pending order on this ticker must be accounted for too (open or executed ones move it later)
        let others = state["pending"].as_array().into_iter().flatten()
            .any(|p| p["ticker"].as_str() == Some(tk.as_str()) && !dead.iter().any(|d| std::ptr::eq(*d, p)));
        if others {
            continue;
        }
        let mine: Vec<&&Value> = dead.iter().filter(|p| p["ticker"].as_str() == Some(tk.as_str())).collect();
        let want: i64 = mine.iter().map(|p| {
            let left = inum(&p["qty"]) - inum(get_or(p, "filled", &zero));
            if p["action"].as_str() == Some("BUY") { left } else { -left }
        }).sum();
        let delta = got.iter().find(|e| e.0 == tk).map_or(0, |e| e.1) - exp.iter().find(|e| e.0 == tk).map_or(0, |e| e.1);
        if want == 0 || delta != want {
            continue;
        }
        for p in mine {
            let r = p["ref"].as_str().unwrap_or("").to_string();
            let left = inum(&p["qty"]) - inum(get_or(p, "filled", &zero));
            let px = p.get("ref_px").map(fnum).filter(|x| x.is_finite() && *x > 0.0);
            let Some(px) = px else { continue };
            execs.push(broker::Execution { r#ref: r.clone(), ticker: tk.clone(), action: p["action"].as_str().unwrap_or("").into(),
                                           qty: left, price: px, commission: 0.0 });
            msgs.push(format!("ALERT: {r} filled while no bot ran (broker position moved by {left}); booked at its reference \
                               price {}: check the real fill price in IBKR", repr(px)));
        }
    }
    (execs, msgs)
}

/// sync_fills plus executions the broker no longer reports (`missed_fills`).
pub fn sync_fills_with(rt: &Rt, broker: &mut dyn Broker, state: &mut Value, s: &Value, today: &str, extra: &[broker::Execution])
                       -> Result<Vec<String>, String> {
    let mut msgs = vec![];
    let cost = fnum(&s["costs"]["cost_per_side"]);
    let bk = books_map(s);
    let mut agg: Vec<(String, Agg)> = vec![];
    let mut all = broker.executions();
    all.extend(extra.iter().cloned());
    for e in all {
        let i = match agg.iter().position(|a| a.0 == e.r#ref) {
            Some(i) => i,
            None => {
                agg.push((e.r#ref.clone(), Agg { qty: 0, value: 0.0, comm: 0.0 }));
                agg.len() - 1
            }
        };
        let a = &mut agg[i].1;
        a.qty += e.qty;
        a.value += e.qty as f64 * e.price;
        a.comm += e.commission;
    }
    let get = |r: &str| agg.iter().find(|a| a.0 == r).map(|a| &a.1);
    let open_refs: Vec<String> = broker.open_orders().into_iter().map(|o| o.r#ref).collect();
    let zero = json!(0);

    let pending: Vec<Value> = state["pending"].as_array().cloned().unwrap_or_default();
    let mut keep: Vec<Value> = vec![];
    for mut p in pending {
        let r = p["ref"].as_str().unwrap_or("").to_string();
        let tk = p["ticker"].as_str().unwrap_or("").to_string();
        let action = p["action"].as_str().unwrap_or("").to_string();
        let pbook = p["book"].as_str().unwrap_or("").to_string();
        let a = get(&r);
        let done = a.map_or(0, |a| a.qty);
        let filled_v = get_or(&p, "filled", &zero).clone();
        let delta = done - inum(&filled_v);
        if delta > 0 {
            let a = a.unwrap();
            let px = a.value / a.qty as f64;
            let rate = broker.usd_per(&decide::currency(s, &tk))?;
            let comm = if a.comm != 0.0 { a.comm * delta as f64 / a.qty as f64 } else { delta as f64 * px * rate * cost };
            let sign: i64 = if action == "BUY" { 1 } else { -1 };
            let cash = fnum(&state["cash"]) - ((sign * delta) as f64 * px * rate + comm);
            state["cash"] = pyjson::f(cash);
            obj(&mut p).insert("filled".into(), json!(done));
            if pbook == "core" {
                let c = state["core"].clone();
                if action == "BUY" {
                    let same = c["ticker"].as_str() == Some(tk.as_str());
                    let base = if same { fnum(get_or(&c, "cost", &json!(0.0))) } else { 0.0 };
                    let cost_basis = base + delta as f64 * px + comm;
                    let shares = if same { add(&c["shares"], delta) } else { json!(delta) };
                    let core = obj(&mut state["core"]);
                    core.insert("ticker".into(), json!(tk));
                    core.insert("shares".into(), shares.clone());
                    core.insert("cost".into(), pyjson::f(cost_basis));
                    core.insert("entry_px".into(), pyjson::f(cost_basis / fnum(&shares)));
                    if !same {
                        core.insert("entry_date".into(), json!(today));
                    }
                } else {
                    let why = if r.contains("TRIM") { "core trim" } else { "core sell" };
                    let ep = c.get("entry_px").and_then(|v| if v.is_null() { None } else { Some(fnum(v)) });
                    realized(rt, c["ticker"].as_str().unwrap_or(""), "core", get_or(&c, "entry_date", &json!("")).as_str().unwrap_or(""),
                             ep, 1.0, delta, px, 1.0, comm, today, why);
                    let shares = fnum(&c["shares"]);
                    let core = obj(&mut state["core"]);
                    if shares > 0.0 && core.contains_key("cost") {
                        let left = (shares - delta as f64).max(0.0);
                        let v = fnum(&core["cost"]) * (left / shares);
                        core.insert("cost".into(), pyjson::f(v));
                    }
                    let ns = add(&c["shares"], -delta);
                    core.insert("shares".into(), ns.clone());
                    if fnum(&ns) <= 0.0 {
                        state["core"] = json!({"ticker": "", "shares": 0});
                    }
                }
            } else if action == "BUY" {
                let sleeves = state["sleeves"].as_array_mut().ok_or("sleeves")?;
                let i = match sleeves.iter().position(|t| t.get("entry_ref").and_then(Value::as_str) == Some(r.as_str())) {
                    Some(i) => i,
                    None => {
                        let idea = book(&bk, &pbook).map(|b| b["idea"].as_str().unwrap_or("").to_string()).unwrap_or("breakout".into());
                        let stop = idea_stop(rt, &idea)?;
                        let stop_ref = match p.get("stop_ref") {
                            Some(v) if truthy(v) => v.as_str().unwrap_or("").to_string(),
                            _ => format!("STP-{}-{}", tk, nodash(today)),
                        };
                        sleeves.push(json!({"ticker": tk, "book": pbook, "shares": 0, "entry_px": pyjson::f(px),
                            "entry_date": today, "currency": decide::currency(s, &tk), "fx_in": pyjson::f(rate),
                            "stop_px": pyjson::f(px * (1.0 - stop)), "stop_ref": stop_ref, "entry_ref": r}));
                        sleeves.len() - 1
                    }
                };
                let ns = add(&sleeves[i]["shares"], delta);
                sleeves[i]["shares"] = ns;
            } else {
                let sleeves = state["sleeves"].as_array_mut().ok_or("sleeves")?;
                let i = sleeves.iter().position(|t| t["ticker"].as_str() == Some(tk.as_str())
                    && get_or(t, "book", &json!("sleeve")).as_str() == Some(pbook.as_str()));
                if let Some(i) = i {
                    let t = &sleeves[i];
                    let fx_in = t.get("fx_in").map(fnum).unwrap_or(rate);
                    realized(rt, &tk, get_or(t, "book", &json!("sleeve")).as_str().unwrap_or(""), t["entry_date"].as_str().unwrap_or(""),
                             if t["entry_px"].is_null() { None } else { Some(fnum(&t["entry_px"])) }, fx_in, delta, px, rate, comm, today, "exit");
                    let ns = add(&sleeves[i]["shares"], -delta);
                    let gone = fnum(&ns) <= 0.0;
                    sleeves[i]["shares"] = ns;
                    if gone {
                        sleeves.remove(i);
                    }
                }
            }
            msgs.push(format!("filled {} {} {} @ {} ({})", action, delta, tk, fixed(px, 2), pbook));
        }
        let filled_now = get_or(&p, "filled", &zero).clone();
        if !lt(&filled_now, &p["qty"]) {
            continue; // fully filled: drop it
        } else if !open_refs.contains(&r) {
            msgs.push(format!("ALERT: order {} ended with {}/{} filled", r, num_str(&filled_now), num_str(&p["qty"])));
            continue;
        }
        keep.push(p);
    }
    state["pending"] = Value::Array(keep);

    let sleeves: Vec<Value> = state["sleeves"].as_array().cloned().unwrap_or_default();
    let mut out: Vec<Value> = vec![];
    for mut t in sleeves {
        let sr = t["stop_ref"].as_str().ok_or("KeyError: 'stop_ref'")?.to_string();
        let a = get(&sr);
        let sf = get_or(&t, "stop_filled", &zero).clone();
        if let Some(a) = a.filter(|a| a.qty > inum(&sf)) {
            let tk = t["ticker"].as_str().unwrap_or("").to_string();
            let delta = a.qty - inum(&sf);
            let px = a.value / a.qty as f64;
            let rate = broker.usd_per(&decide::currency(s, &tk))?;
            let comm = if a.comm != 0.0 { a.comm } else { delta as f64 * px * rate * cost };
            state["cash"] = pyjson::f(fnum(&state["cash"]) + (delta as f64 * px * rate - comm));
            let fx_in = t.get("fx_in").map(fnum).unwrap_or(rate);
            realized(rt, &tk, get_or(&t, "book", &json!("sleeve")).as_str().unwrap_or(""), t["entry_date"].as_str().unwrap_or(""),
                     if t["entry_px"].is_null() { None } else { Some(fnum(&t["entry_px"])) }, fx_in, delta, px, rate, comm, today, "stop");
            obj(&mut t).insert("stop_filled".into(), json!(a.qty));
            let ns = add(&t["shares"], -delta);
            let gone = fnum(&ns) <= 0.0;
            t["shares"] = ns;
            msgs.push(format!("STOP filled: sold {} {} @ {}", delta, tk, fixed(px, 2)));
            if gone {
                continue;
            }
        }
        out.push(t);
    }
    state["sleeves"] = Value::Array(out);
    Ok(msgs)
}

// ---------------------------------------------------------------- evening run

/// The panel cut at `gi` (panel.loc[:day])
pub fn upto(panel: &Panel, gi: usize) -> Panel {
    Panel {
        dates: panel.dates[..=gi].to_vec(),
        keys: panel.keys.clone(),
        fields: panel.fields.iter().map(|(f, cols)| (f.clone(), cols.iter().map(|c| c[..=gi].to_vec()).collect())).collect(),
    }
}

/// repr of {k: (a, b), ...}
fn diff_repr(d: &[(String, i64, i64)]) -> String {
    format!("{{{}}}", d.iter().map(|(k, a, b)| format!("{}: ({}, {})", crate::common::py_str_repr(k), a, b)).collect::<Vec<_>>().join(", "))
}

/// bot.run_evening: a report; mutates `state` (the caller decides whether to save it). `panel` ends on the
/// session day (its last row). run "evening": core + the books decided at 18:15; "us_evening": the US books only.
#[allow(clippy::too_many_arguments)]
pub fn run_evening(rt: &Rt, s: &Value, broker: &mut dyn Broker, panel: &Panel, state: &mut Value, dry_run: bool, run: &str,
                   fx: &HashMap<String, f64>) -> Result<Value, String> {
    let gi = panel.dates.len().checked_sub(1).ok_or("empty panel")?;
    let day = panel.dates[gi];
    let today = day.format("%Y-%m-%d").to_string();
    let mut rep = json!({"day": today, "run": run, "orders": [], "notes": [], "stopped": null});
    let bk = books_map(s);
    let tonight: Vec<String> = bk.iter().filter(|(_, c)| c["run"].as_str() == Some(run) && truthy(&c["trade"])).map(|e| e.0.clone()).collect();

    let fills = sync_fills(rt, broker, state, s, &today)?;
    for m in &fills {
        log(rt, m, if m.starts_with("ALERT") || m.starts_with("STOP") { "ALERT" } else { "info" });
    }
    rep["fills"] = json!(fills);
    let mut notes: Vec<String> = vec![];

    // 1. reconcile: broker positions must equal what the bot thinks it owns
    let exp = expected_positions(state);
    let got = broker.positions();
    let mut diff: Vec<(String, i64, i64)> = vec![];
    let mut seen: Vec<&String> = vec![];
    for k in exp.iter().map(|e| &e.0).chain(got.iter().map(|e| &e.0)) {
        if seen.contains(&k) {
            continue;
        }
        seen.push(k);
        let a = exp.iter().find(|e| &e.0 == k).map_or(0, |e| e.1);
        let b = got.iter().find(|e| &e.0 == k).map_or(0, |e| e.1);
        if a != b {
            diff.push((k.clone(), a, b));
        }
    }
    diff.sort();             // Python iterates a set here (order changes per process): sorted is the stable choice
    if !diff.is_empty() {
        rep["stopped"] = json!(format!("positions don't match (bot, broker): {}", diff_repr(&diff)));
        return Ok(rep);
    }
    let other = broker.other_positions();
    if !other.is_empty() {
        notes.push(format!("account also holds positions outside the bot's universe: {}", decide::pyfmt::list_repr(&other)));
    }

    // 2. prices must be today's for everything decided tonight
    let mut held: Vec<String> = vec![];
    for t in state["sleeves"].as_array().into_iter().flatten() {
        let b = get_or(t, "book", &json!("sleeve")).as_str().unwrap_or("").to_string();
        let tk = t["ticker"].as_str().unwrap_or("").to_string();
        if tonight.contains(&b) && !held.contains(&tk) {
            held.push(tk);
        }
    }
    if run == "evening" && truthy(&state["core"]["ticker"]) {
        let tk = state["core"]["ticker"].as_str().unwrap().to_string();
        if !held.contains(&tk) {
            held.push(tk);
        }
    }
    let mut stale = vec![];
    for k in &held {
        let j = panel.keys.iter().position(|x| x == k).ok_or(format!("KeyError: '{k}'"))?;
        let c = &panel.fields["close"][j];
        let last = (0..=gi).rev().find(|&i| !c[i].is_nan()).ok_or("IndexError: index -1 is out of bounds")?;
        if last != gi {
            stale.push(k.clone());
        }
    }
    if !stale.is_empty() {
        rep["notes"] = json!(notes);
        rep["stopped"] = json!(format!("no fresh price today for held {}: never trade on old prices", decide::pyfmt::list_repr(&stale)));
        return Ok(rep);
    }
    let px = |tk: &str| px_at(panel, tk, gi);

    // 3. decide
    let equity = pymin(book_equity(state, &px, s, fx)?, broker.net_liq_usd()?);
    let prev = if run == "evening" { state.get("last_equity").and_then(Value::as_f64) } else { None };
    let paused = rt.pause_file().exists();
    let plan = decide::decide(&decide::Input { root: &rt.data, panel, s, state, equity, prev_equity: prev, paused,
                                               day: Some(day), run, fx })?;
    rep["equity"] = pyjson::f(pyjson::round(equity, 2));
    rep["core_target"] = json!(plan.core_target);
    rep["gross_after"] = pyjson::f(pyjson::round(plan.gross_after, 3));
    notes.extend(plan.notes.iter().cloned());
    if !plan.entries_blocked.is_empty() {
        notes.push(plan.entries_blocked.clone());
    }
    let problems = decide::risk_check(&plan, s, equity, state);
    if !problems.is_empty() {
        rep["notes"] = json!(notes);
        rep["stopped"] = json!(format!("risk check failed: {}", py_repr(&json!(problems))));
        return Ok(rep);
    }
    if plan.pause_now && !dry_run {
        let _ = std::fs::write(rt.pause_file(), format!("created by the bot on {}: {}\n", today, plan.entries_blocked));
    }

    // 4. orders, each with a unique ref; anything already sent tonight is skipped
    let mut existing: Vec<String> = broker.open_orders().into_iter().map(|o| o.r#ref).collect();
    existing.extend(state["pending"].as_array().into_iter().flatten().map(|p| p["ref"].as_str().unwrap_or("").to_string()));
    let collar = fnum(&s["bot"]["limit_collar"]);
    let mut orders: Vec<String> = vec![];
    for o in &plan.orders {
        let r = format!("{}-{}-{}-{}", nodash(&today), o.book, o.ticker, o.action);
        let lp = if o.action == "BUY" { o.ref_px * (1.0 + collar) } else { o.ref_px * (1.0 - collar) };
        let lmt = broker.round_price(&o.ticker, lp, o.action);
        let cur = decide::currency(s, &o.ticker);
        let bracket = o.action == "BUY" && o.book != "core";
        let (mut stop, mut stop_ref) = (0.0, String::new());
        if bracket {
            let idea = book(&bk, &o.book).ok_or(format!("KeyError: '{}'", o.book))?["idea"].as_str().unwrap_or("").to_string();
            let stop_pct = idea_stop(rt, &idea)?;
            stop = broker.round_price(&o.ticker, o.ref_px * (1.0 - stop_pct), "SELL");
            stop_ref = format!("STP-{}-{}", o.ticker, nodash(&today));
        }
        let line = format!("{} {} {} LMT {}{}{} ({}: {})", o.action, o.qty, o.ticker, repr(lmt),
                           if cur == "USD" { String::new() } else { format!(" {cur}") },
                           if bracket { format!(" + STOP {}", repr(stop)) } else { String::new() }, o.book, o.reason);
        if existing.contains(&r) {
            notes.push(format!("already sent: {line}"));
            continue;
        }
        orders.push(line);
        if dry_run {
            continue;
        }
        if o.book != "core" && o.action == "SELL" {
            let t = state["sleeves"].as_array().into_iter().flatten()
                .find(|t| t["ticker"].as_str() == Some(o.ticker.as_str()) && get_or(t, "book", &json!("sleeve")).as_str() == Some(o.book.as_str()))
                .ok_or("StopIteration")?;
            let sr = t["stop_ref"].as_str().unwrap_or("").to_string();
            broker.cancel(&sr)?; // a resting stop would block the sale
        }
        let sent = if bracket {
            broker.place_bracket(&o.ticker, o.qty, lmt, stop, &r, &stop_ref)
        } else {
            broker.place_limit(&o.ticker, o.action, o.qty, lmt, &r)
        };
        if let Err(e) = sent {
            notes.push(format!("ALERT: {e}"));
            log(rt, &format!("ALERT: {e}"), "ALERT");
            continue;
        }
        let mut p = json!({"ref": r, "ticker": o.ticker, "action": o.action, "qty": o.qty, "book": o.book, "date": today,
                           "filled": 0, "ref_px": pyjson::f(o.ref_px), "fx": pyjson::f(o.fx)});
        if bracket {
            obj(&mut p).insert("stop_ref".into(), json!(stop_ref));
        }
        state["pending"].as_array_mut().ok_or("pending")?.push(p);
    }
    rep["orders"] = json!(orders);
    rep["notes"] = json!(notes);
    let st = obj(state);
    if run == "evening" {
        st.insert("last_equity".into(), pyjson::f(equity));
        st.insert("last_run".into(), json!(today));
        let peak = st.get("peak_equity").filter(|v| truthy(v)).map(fnum).unwrap_or(equity);
        st.insert("peak_equity".into(), pyjson::f(pymax(peak, equity)));
    } else {
        st.insert(format!("last_{run}"), json!(today));
    }
    Ok(rep)
}

// ---------------------------------------------------------------- morning check

/// bot.run_morning: record fills, place / repair the broker-side stops.
pub fn run_morning(rt: &Rt, s: &Value, broker: &mut dyn Broker, state: &mut Value, today: &str, dry_run: bool) -> Result<Value, String> {
    let fills = sync_fills(rt, broker, state, s, today)?;
    let mut open: Vec<(String, broker::OpenOrder)> = vec![];
    for o in broker.open_orders() {
        match open.iter_mut().find(|e| e.0 == o.r#ref) {
            Some(e) => e.1 = o,
            None => open.push((o.r#ref.clone(), o)),
        }
    }
    let mut stops = vec![];
    for t in state["sleeves"].as_array().cloned().unwrap_or_default() {
        let sr = t["stop_ref"].as_str().ok_or("KeyError: 'stop_ref'")?;
        let tk = t["ticker"].as_str().unwrap_or("");
        let o = open.iter().find(|e| e.0 == sr).map(|e| e.1.clone());
        if let Some(o) = &o {
            if o.qty as f64 == fnum(&t["shares"]) {
                let want = broker.round_price(tk, fnum(&t["stop_px"]), "SELL");
                if (o.price - want).abs() > 1e-9 {
                    stops.push(format!("STOP moved {} {} -> {} (under the fill price)", tk, repr(o.price), repr(want)));
                    if !dry_run {
                        broker.modify_stop(sr, want)?;
                    }
                }
                continue;
            }
            if !dry_run {
                broker.cancel(sr)?;
            }
        }
        let stop_px = broker.round_price(tk, fnum(&t["stop_px"]), "SELL");
        stops.push(format!("STOP SELL {} {} @ {}", num_str(&t["shares"]), tk, repr(stop_px)));
        if !dry_run {
            broker.place_stop(tk, fnum(&t["shares"]) as i64, stop_px, sr)?;
        }
    }
    let zero = json!(0);
    let notes: Vec<String> = state["pending"].as_array().into_iter().flatten().map(|p| {
        let left = if p["qty"].is_i64() && get_or(p, "filled", &zero).is_i64() {
            (inum(&p["qty"]) - inum(get_or(p, "filled", &zero))).to_string()
        } else {
            repr(fnum(&p["qty"]) - fnum(get_or(p, "filled", &zero)))
        };
        format!("still open: {} {} {} ({})", p["action"].as_str().unwrap_or(""), left, p["ticker"].as_str().unwrap_or(""),
                p["ref"].as_str().unwrap_or(""))
    }).collect();
    Ok(json!({"day": today, "fills": fills, "stops": stops, "notes": notes}))
}

// ---------------------------------------------------------------- one-off: shrink the core position

/// bot.run_trim: sell the core down to risk.max_order_weight of the account. Marketable limit, DAY.
pub fn run_trim(rt: &Rt, s: &Value, broker: &mut dyn Broker, state: &mut Value, price: f64, today: &str, dry_run: bool)
                -> Result<Value, String> {
    let mut notes = sync_fills(rt, broker, state, s, today)?;
    let mut rep = json!({"day": today, "orders": [], "notes": [], "stopped": null});
    let c = state["core"].clone();
    if !truthy(&c["ticker"]) {
        notes.push("core holds nothing: nothing to trim".into());
        rep["notes"] = json!(notes);
        return Ok(rep);
    }
    let tk = c["ticker"].as_str().unwrap().to_string();
    let got = broker.positions().into_iter().find(|e| e.0 == tk).map_or(0, |e| e.1);
    if got as f64 != fnum(&c["shares"]) {
        rep["notes"] = json!(notes);
        rep["stopped"] = json!(format!("core {}: bot owns {}, broker shows {}", tk, num_str(&c["shares"]), got));
        return Ok(rep);
    }
    let mut sl = 0.0;
    for t in state["sleeves"].as_array().into_iter().flatten() {
        sl += fnum(&t["shares"]) * fnum(&t["entry_px"]) * t.get("fx_in").map(fnum).unwrap_or(1.0);
    }
    let book_v = fnum(&state["cash"]) + fnum(&c["shares"]) * price + sl;
    let equity = pymin(book_v, broker.net_liq_usd()?);
    let mow = fnum(&s["risk"]["max_order_weight"]);
    let keep = (mow * equity / price).floor() as i64;
    let qty = (fnum(&c["shares"]) - keep as f64) as i64;
    rep["equity"] = pyjson::f(pyjson::round(equity, 2));
    if qty <= 0 {
        notes.push(format!("core {} is already within {}", tk, pct(mow, 0, false)));
        rep["notes"] = json!(notes);
        return Ok(rep);
    }
    let r = format!("{}-core-{}-TRIM", nodash(today), tk);
    let mut existing: Vec<String> = broker.open_orders().into_iter().map(|o| o.r#ref).collect();
    existing.extend(state["pending"].as_array().into_iter().flatten().map(|p| p["ref"].as_str().unwrap_or("").to_string()));
    if existing.contains(&r) {
        notes.push(format!("already sent: {r}"));
        rep["notes"] = json!(notes);
        return Ok(rep);
    }
    let lmt = broker.round_price(&tk, price * (1.0 - fnum(&s["bot"]["limit_collar"])), "SELL");
    rep["orders"] = json!([format!("SELL {} {} LMT {} (core: trim to {} shares = {} of {} USD)", qty, tk, repr(lmt), keep,
                                   pct(mow, 0, false), comma0(equity))]);
    if !dry_run {
        broker.place_limit(&tk, "SELL", qty, lmt, &r)?;
        state["pending"].as_array_mut().ok_or("pending")?.push(json!({"ref": r, "ticker": tk, "action": "SELL", "qty": qty,
            "book": "core", "date": today, "filled": 0, "ref_px": pyjson::f(price), "fx": 1.0}));
    }
    rep["notes"] = json!(notes);
    Ok(rep)
}

// ---------------------------------------------------------------- keys, session day

fn push_unique(v: &mut Vec<String>, k: &str) {
    if !v.iter().any(|x| x == k) {
        v.push(k.to_string());
    }
}

/// bot.needed_keys: core assets, every candidate of the books decided in `run`, everything held or pending.
pub fn needed_keys(s: &Value, state: &Value, run: &str) -> Vec<String> {
    let mut keys = vec![];
    push_unique(&mut keys, s["core"]["risk_asset"].as_str().unwrap_or(""));
    push_unique(&mut keys, s["core"]["safe_asset"].as_str().unwrap_or(""));
    for (_, c) in books_map(s) {
        if c["run"].as_str() == Some(run) {
            for tk in c["candidates"].as_array().into_iter().flatten() {
                push_unique(&mut keys, tk.as_str().unwrap_or(""));
            }
        }
    }
    for (k, _) in expected_positions(state) {
        push_unique(&mut keys, &k);
    }
    for p in state["pending"].as_array().into_iter().flatten() {
        push_unique(&mut keys, p["ticker"].as_str().unwrap_or(""));
    }
    keys
}

/// bot.broker_keys: the tickers IBKR must recognise for this run (tradable ones only).
pub fn broker_keys(s: &Value, state: &Value, run: Option<&str>) -> Vec<String> {
    let keys = match run {
        Some(r) => needed_keys(s, state, r),
        None => {
            let mut k = vec![];
            push_unique(&mut k, s["core"]["risk_asset"].as_str().unwrap_or(""));
            push_unique(&mut k, s["core"]["safe_asset"].as_str().unwrap_or(""));
            for (t, _) in expected_positions(state) {
                push_unique(&mut k, &t);
            }
            for p in state["pending"].as_array().into_iter().flatten() {
                push_unique(&mut k, p["ticker"].as_str().unwrap_or(""));
            }
            k
        }
    };
    keys.into_iter().filter(|k| s["universe"].get(k).is_some()).collect()
}

/// bot.session_day: the core asset's last bar (EU/UK run) or the latest day on which at least half of the US
/// tickers have a bar (US run).
pub fn session_day(panel: &Panel, s: &Value, run: &str) -> Result<NaiveDate, String> {
    let close = &panel.fields["close"];
    let col = |tk: &str| panel.keys.iter().position(|k| k == tk);
    if run == "evening" {
        let tk = s["core"]["risk_asset"].as_str().unwrap_or("");
        let j = col(tk).ok_or(format!("KeyError: '{tk}'"))?;
        let i = (0..panel.dates.len()).rev().find(|&i| !close[j][i].is_nan()).ok_or("IndexError: index -1 is out of bounds")?;
        return Ok(panel.dates[i]);
    }
    let mut us: Vec<usize> = vec![];
    for (_, c) in books_map(s) {
        if c["run"].as_str() == Some(run) {
            for tk in c["candidates"].as_array().into_iter().flatten() {
                if let Some(j) = col(tk.as_str().unwrap_or("")) {
                    us.push(j); // duplicates count twice, as in Python's column selection
                }
            }
        }
    }
    let need = std::cmp::max(1, us.len() / 2);
    for i in (0..panel.dates.len()).rev() {
        if us.iter().filter(|&&j| !close[j][i].is_nan()).count() >= need {
            return Ok(panel.dates[i]);
        }
    }
    let i = (0..panel.dates.len()).rev().find(|&i| us.iter().any(|&j| !close[j][i].is_nan()))
        .ok_or("IndexError: index -1 is out of bounds")?;
    Ok(panel.dates[i])
}

/// Python `f"{x:.0%}"` (re-exported for the bot program's messages)
pub fn pct0(x: f64) -> String {
    pct(x, 0, false)
}

// ---------------------------------------------------------------- watchlist (dashboard)

/// decide.sleeve_signals for one book: (ticker, entry, exit, 50-row momentum) on row `gi`; each rule sees only
/// its own basket.
pub fn sleeve_signals(rt: &Rt, panel: &Panel, idea: &str, tks: &[String], gi: usize) -> Result<Vec<(String, bool, bool, f64)>, String> {
    let ideas = signals::ideas(&rt.data);
    let idea = ideas.iter().find(|e| e.0 == idea).map(|e| e.1.clone()).ok_or(format!("KeyError: '{idea}'"))?;
    let tks: Vec<String> = tks.iter().filter(|t| panel.keys.contains(t)).cloned().collect();
    let cols: Vec<usize> = tks.iter().map(|t| panel.keys.iter().position(|k| k == t).unwrap()).collect();
    let sub = Panel { dates: panel.dates.clone(), keys: tks.clone(),
                      fields: panel.fields.iter().map(|(f, cc)| (f.clone(), cols.iter().map(|&j| cc[j].clone()).collect())).collect() };
    let ctx = signals::Ctx::new(&sub);
    let params = signals::merged(&idea.central, &signals::Params::new());
    let mut out = vec![];
    for (q, t) in tks.iter().enumerate() {
        let sg = signals::rule(&ctx, &idea.rule, t, &params)?;
        let cl = &sub.fields["close"][q];
        let mom = if gi >= 50 { cl[gi] / cl[gi - 50] - 1.0 } else { f64::NAN };
        out.push((t.clone(), sg.entry[gi], sg.exit[gi], mom));
    }
    Ok(out)
}

fn opt(x: Option<f64>) -> Value {
    x.map(pyjson::f).unwrap_or(Value::Null)
}

/// bot.write_watchlist: logs/watchlist.json, today's signal for every candidate of the books decided in `run`.
pub fn write_watchlist(rt: &Rt, s: &Value, panel: &Panel, state: &Value, run: &str) -> Result<(), String> {
    let f = rt.logs("watchlist.json");
    let mut data = match std::fs::read_to_string(&f) {
        Ok(t) => tradecore::config::parse_py_json(&t)?,
        Err(_) => json!({}),
    };
    let mut held: Vec<(String, Value)> = vec![];
    for t in state["sleeves"].as_array().into_iter().flatten() {
        let tk = t["ticker"].as_str().unwrap_or("").to_string();
        match held.iter_mut().find(|e| e.0 == tk) {
            Some(e) => e.1 = t.clone(),
            None => held.push((tk, t.clone())),
        }
    }
    let close = &panel.fields["close"];
    let col = |tk: &str| panel.keys.iter().position(|k| k == tk);
    for (b, c) in books_map(s) {
        if c["run"].as_str() != Some(run) {
            continue;
        }
        let tks: Vec<String> = c["candidates"].as_array().into_iter().flatten().filter_map(|x| x.as_str())
            .filter(|tk| col(tk).is_some_and(|j| close[j].iter().any(|x| !x.is_nan()))).map(String::from).collect();
        let last = |tk: &str| -> usize { let j = col(tk).unwrap(); (0..panel.dates.len()).rev().find(|&i| !close[j][i].is_nan()).unwrap() };
        let gi = tks.iter().map(|t| last(t)).max().ok_or("ValueError: max() arg is an empty sequence")?;
        let sig = sleeve_signals(rt, panel, c["idea"].as_str().unwrap_or(""), &tks, gi)?;
        let mut rows: Vec<(bool, bool, f64, Value)> = vec![];
        for tk in &tks {
            let j = col(tk).unwrap();
            let idx: Vec<usize> = (0..panel.dates.len()).filter(|&i| !close[j][i].is_nan()).collect();
            let cc: Vec<f64> = idx.iter().map(|&i| close[j][i]).collect();
            let n = cc.len();
            let lastv = cc[n - 1];
            let sx = sig.iter().find(|x| &x.0 == tk).unwrap();
            let mom = if sx.3.is_nan() { None } else { Some(sx.3) };
            let hi50 = cc[n.saturating_sub(50)..].iter().cloned().fold(f64::NEG_INFINITY, f64::max);
            let above = n >= 200 && lastv > signals::num::np_sum(&cc[n - 200..]) / 200.0;
            let is_held = held.iter().find(|e| &e.0 == tk)
                .is_some_and(|e| get_or(&e.1, "book", &json!("sleeve")).as_str() == Some(b.as_str()));
            let row = json!({"ticker": tk, "currency": decide::currency(s, tk),
                "date": panel.dates[idx[n - 1]].format("%Y-%m-%d").to_string(),
                "close": pyjson::f(pyjson::round(lastv, 4)),
                "chg_1d": opt(if n > 1 { Some(lastv / cc[n - 2] - 1.0) } else { None }),
                "chg_5d": opt(if n > 5 { Some(lastv / cc[n - 6] - 1.0) } else { None }),
                "mom_50d": opt(mom), "from_50d_high": pyjson::f(lastv / hi50 - 1.0), "above_200d": above,
                "entry": sx.1, "exit": sx.2, "held": is_held});
            let m = match mom { Some(x) if x != 0.0 => x, _ => -9.0 }; // `mom or -9`
            rows.push((!is_held, !sx.1, -m, row));
        }
        rows.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).then(a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal)));
        let trade = truthy(&c["trade"]);
        let entry = json!({"name": c["name"], "idea": c["idea"], "day": panel.dates[gi].format("%Y-%m-%d").to_string(),
            "trade": c["trade"], "slots": if trade { c["slots"].clone() } else { json!(0) }, "slot_weight": c["slot_weight"],
            "updated": crate::common::local_iso(), "rows": rows.into_iter().map(|r| r.3).collect::<Vec<_>>()});
        obj(&mut data).insert(b.clone(), entry);
    }
    crate::common::write_atomic(&f, &pyjson::dumps(&data, Some(1)), ".tmp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use broker::FakeBroker;

    fn settings() -> Value {
        json!({"costs": {"cost_per_side": 0.001}, "sleeves": {"candidates": [], "total_weight": 0.2, "slot_weight": 0.1},
               "universe": {}, "core": {"risk_asset": "CORE", "safe_asset": "SAFE"}})
    }

    /// Orders sent on a Friday filled at Monday's open with no bot running; IBKR no longer lists the executions.
    /// The positions moved by exactly those orders: they are booked (at the reference price), the run can go on.
    #[test]
    fn fills_while_the_bot_was_off() {
        let dir = std::env::temp_dir().join(format!("tb-missed-{}", std::process::id()));
        let rt = Rt { data: dir.clone(), home: dir.clone(), echo: false };
        let s = settings();
        let mut state = json!({"cash": 10000.0, "core": {"ticker": "", "shares": 0}, "sleeves": [], "pending": [
            {"ref": "A", "ticker": "CORE", "action": "BUY", "qty": 10, "book": "core", "filled": 0, "ref_px": 100.0, "fx": 1.0},
            {"ref": "B", "ticker": "XYZ", "action": "BUY", "qty": 5, "book": "nobook", "filled": 0, "ref_px": 20.0, "fx": 1.0, "stop_ref": "S"},
            {"ref": "C", "ticker": "QQ", "action": "BUY", "qty": 7, "book": "nobook", "filled": 0, "ref_px": 9.0, "fx": 1.0}]});
        let mut b = FakeBroker::default();
        b.pos.set("CORE", 10);
        b.pos.set("XYZ", 5);
        b.pos.set("QQ", 3); // a partial fill we can't explain: left alone
        let (ex, msgs) = missed_fills(&mut b, &state);
        assert_eq!(ex.len(), 2);
        assert_eq!(msgs.len(), 2);
        // a breakout stop needs the idea table: give the sleeve a known book instead of calling signals here
        let ex: Vec<_> = ex.into_iter().filter(|e| e.r#ref == "A").collect();
        let m = sync_fills_with(&rt, &mut b, &mut state, &s, "2026-12-14", &ex).unwrap();
        assert!(m.iter().any(|x| x.starts_with("filled BUY 10 CORE")));
        assert_eq!(state["core"]["shares"], json!(10));
        assert!(m.iter().any(|x| x.contains("order C ended with 0/7")));
        let _ = std::fs::remove_dir_all(dir);
    }
}
