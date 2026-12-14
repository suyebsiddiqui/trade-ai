//! decide: the Rust port of src/decide.py (phase 5, docs/RUST_PORT.md). A pure function: prices + settings + the
//! bot's state in, tonight's plan out (no broker, no files). Same steps and order as the Python bot:
//! risk limits (daily loss, PAUSE, drawdown brake) -> bad-data guard -> core switch / top-up -> each book tonight:
//! exits, then entries into free slots (momentum order) -> exposure cap. `risk_check` is the last gate.
//! Notes are the same text, character for character (pyfmt reproduces Python's format specs).
pub mod pyfmt;

use chrono::NaiveDate;
use pyfmt::{comma0, list_repr, pct};
use serde_json::{json, Value};
use signals::num::NAN;
use signals::{Ctx, Params};
use std::collections::HashMap;
use tradecore::bars::Panel;

#[derive(Debug, Clone)]
pub struct Order {
    pub ticker: String,
    pub action: &'static str,
    pub qty: i64,
    pub book: String,
    pub ref_px: f64,
    pub reason: String,
    pub fx: f64,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub date: String,
    pub core_target: String,
    pub orders: Vec<Order>,
    pub notes: Vec<String>,
    pub entries_blocked: String,
    pub pause_now: bool,
    pub gross_after: f64,
}

impl Plan {
    pub fn to_json(&self) -> Value {
        json!({"date": self.date, "core_target": self.core_target,
               "orders": self.orders.iter().map(|o| json!({"ticker": o.ticker, "action": o.action, "qty": o.qty, "book": o.book,
                   "ref_px": o.ref_px, "reason": o.reason, "fx": o.fx})).collect::<Vec<_>>(),
               "notes": self.notes, "entries_blocked": self.entries_blocked, "pause_now": self.pause_now,
               "gross_after": self.gross_after})
    }
}

/// A Python dict of floats: insertion order kept, re-assigning a key keeps its place, sum() runs left to right from 0.
#[derive(Default)]
struct Held(Vec<(String, f64)>);

impl Held {
    fn set(&mut self, k: &str, v: f64) {
        match self.0.iter_mut().find(|e| e.0 == k) {
            Some(e) => e.1 = v,
            None => self.0.push((k.to_string(), v)),
        }
    }
    fn get(&self, k: &str) -> f64 {
        self.0.iter().find(|e| e.0 == k).map_or(NAN, |e| e.1)
    }
    fn pop(&mut self, k: &str) {
        self.0.retain(|e| e.0 != k);
    }
    fn sum(&self) -> f64 {
        self.0.iter().fold(0.0, |s, e| s + e.1)
    }
}

/// decide.currency: the ticker's IBKR currency (USD for watch-only US tickers outside the universe).
pub fn currency(s: &Value, tk: &str) -> String {
    s["universe"].get(tk).and_then(|u| u["ibkr"]["currency"].as_str()).unwrap_or("USD").to_string()
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or(NAN)
}

/// Python str() of a JSON number (an int stays an int).
fn py_num(v: &Value) -> String {
    if v.is_i64() || v.is_u64() { v.to_string() } else { format!("{:?}", num(v)) }
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// decide.bad_bars: tickers whose bar on `day` looks broken (no positive close, high below low, a one-day move
/// bigger than max_move). Panel column order.
pub fn bad_bars(panel: &Panel, gi: usize, max_move: f64) -> Vec<(String, String)> {
    let mut out = vec![];
    let (close, hi, lo) = (&panel.fields["close"], panel.fields.get("high"), panel.fields.get("low"));
    for (j, tk) in panel.keys.iter().enumerate() {
        let c = &close[j];
        if c[gi].is_nan() {
            continue;
        }
        let now = c[gi];
        let prev = (0..gi).rev().find(|&i| !c[i].is_nan()).map(|i| c[i]);
        if !(now > 0.0) {
            out.push((tk.clone(), "no positive close".into()));
        } else if let (Some(h), Some(l)) = (hi, lo) {
            if !h[j][gi].is_nan() && !l[j][gi].is_nan() && h[j][gi] < l[j][gi] {
                out.push((tk.clone(), "high below low".into()));
                continue;
            }
            if let Some(p) = prev.filter(|p| *p != 0.0) {
                if (now / p - 1.0).abs() > max_move {
                    out.push((tk.clone(), format!("one-day move {}", pct(now / p - 1.0, 0, true))));
                }
            }
        } else if let Some(p) = prev.filter(|p| *p != 0.0) {
            if (now / p - 1.0).abs() > max_move {
                out.push((tk.clone(), format!("one-day move {}", pct(now / p - 1.0, 0, true))));
            }
        }
    }
    out
}

/// decide.bars_held: the ticker's own bars from the entry date to `day`, both included.
pub fn bars_held(panel: &Panel, j: usize, entry: NaiveDate, gi: usize) -> i64 {
    let c = &panel.fields["close"][j];
    (0..=gi).filter(|&i| !c[i].is_nan() && panel.dates[i] >= entry).count() as i64
}

/// golive.sizing_equity: in live mode never size off more than [live] max_capital_usd.
pub fn sizing_equity(s: &Value, equity: f64) -> f64 {
    if str_of(&s["broker"], "mode") == "live" { equity.min(num(&s["live"]["max_capital_usd"])) } else { equity }
}

pub struct Input<'a> {
    pub root: &'a std::path::Path,
    pub panel: &'a Panel,
    pub s: &'a Value,
    pub state: &'a Value,
    pub equity: f64,
    pub prev_equity: Option<f64>,
    pub paused: bool,
    pub day: Option<NaiveDate>,
    pub run: &'a str,
    pub fx: &'a HashMap<String, f64>,
}

/// decide.decide
pub fn decide(inp: &Input) -> Result<Plan, String> {
    let (panel, s, state) = (inp.panel, inp.s, inp.state);
    let ki: HashMap<&str, usize> = panel.keys.iter().enumerate().map(|(j, k)| (k.as_str(), j)).collect();
    let gi = match inp.day {
        Some(d) => panel.dates.iter().position(|x| *x == d).ok_or(format!("{d} not in the price calendar"))?,
        None => panel.dates.len().checked_sub(1).ok_or("empty panel")?,
    };
    let day = panel.dates[gi];
    // px = close.ffill().loc[day]
    let px_of = |tk: &str| -> Result<f64, String> {
        let j = *ki.get(tk).ok_or(format!("KeyError: {tk}"))?;
        let c = &panel.fields["close"][j];
        Ok((0..=gi).rev().map(|i| c[i]).find(|x| !x.is_nan()).unwrap_or(NAN))
    };
    let mut fx: HashMap<String, f64> = inp.fx.clone();
    fx.insert("USD".into(), 1.0);
    for (k, v) in inp.fx {
        fx.insert(k.clone(), *v); // {"USD": 1.0, **fx}: a passed USD rate wins
    }
    let rate = |tk: &str| -> Result<f64, String> {
        let c = currency(s, tk);
        fx.get(&c).copied().ok_or(format!("KeyError: {c}"))
    };
    let bk = tradecore::config::books(s);
    let bcfg = |b: &str| bk.iter().find(|(k, _)| k == b).map(|(_, v)| v);
    let empty = vec![];
    let trades: &Vec<Value> = state.get("sleeves").and_then(Value::as_array).unwrap_or(&empty);
    let book_of = |t: &Value| t.get("book").and_then(Value::as_str).unwrap_or("sleeve").to_string();
    let holds: Vec<String> = trades.iter().map(book_of).collect();
    let tonight: Vec<String> = bk
        .iter()
        .filter(|(b, c)| str_of(c, "run") == inp.run && (c["trade"].as_bool().unwrap_or(true) || holds.contains(b)))
        .map(|(b, _)| b.clone())
        .collect();
    let mut do_core = inp.run == "evening";
    let c = &s["core"];
    let (risk, safe) = (str_of(c, "risk_asset"), str_of(c, "safe_asset"));
    let default_core = json!({"ticker": "", "shares": 0});
    let core = state.get("core").unwrap_or(&default_core);
    let core_tk = str_of(core, "ticker").to_string();
    let core_sh = &core["shares"];
    let mut plan = Plan { date: day.to_string(), ..Default::default() };
    plan.core_target = if do_core {
        match signals::trend_switch(&Ctx::new(panel), risk, safe, c["ma_days"].as_u64().ok_or("core.ma_days")? as usize)?[gi] {
            1 => risk.to_string(),
            2 => safe.to_string(),
            _ => String::new(),
        }
    } else {
        str_of(&state["core"], "ticker").to_string()
    };
    let mut held = Held::default();

    // ---- committed and not decided tonight: other books + orders still waiting
    for t in trades {
        let b = book_of(t);
        if !tonight.contains(&b) {
            let tk = str_of(t, "ticker");
            held.set(&format!("{b}:{tk}"), num(&t["shares"]) * px_of(tk)? * rate(tk)?);
        }
    }
    for p in state.get("pending").and_then(Value::as_array).unwrap_or(&empty) {
        let left = num(&p["qty"]) - p.get("filled").map_or(0.0, num);
        let tk = str_of(p, "ticker");
        if left > 0.0 && ki.contains_key(tk) {
            let r = rate(tk)?;
            let v = left * p.get("ref_px").map_or_else(|| px_of(tk), |x| Ok(num(x)))? * p.get("fx").map_or(r, num);
            held.set(&format!("pending:{}", p["ref"].as_str().map(String::from).unwrap_or_else(|| p["ref"].to_string())),
                     if str_of(p, "action") == "BUY" { v } else { -v });
        }
    }

    // ---- risk limits that only make the bot do less
    let rk = &s["risk"];
    if let Some(prev) = inp.prev_equity.filter(|p| *p != 0.0) {
        let change = inp.equity / prev - 1.0;
        if change <= -num(&rk["max_daily_loss_pause"]) {
            plan.pause_now = true;
            plan.entries_blocked = format!("account fell {} today: PAUSE file created", pct(change, 1, false));
        } else if change <= -num(&rk["max_daily_loss_no_new_sleeves"]) {
            plan.entries_blocked = format!("account fell {} today: no new sleeve trades tonight", pct(change, 1, false));
        }
    }
    if inp.paused && plan.entries_blocked.is_empty() {
        plan.entries_blocked = "PAUSE file present: no new sleeve trades".into();
    }
    let pk = state.get("peak_equity").and_then(Value::as_f64).filter(|p| *p != 0.0).unwrap_or(inp.equity);
    let peak = if inp.equity > pk { inp.equity } else { pk };
    let dd_lim = rk.get("max_drawdown_no_new_sleeves").and_then(Value::as_f64).unwrap_or(0.0);
    if dd_lim != 0.0 && inp.equity / peak - 1.0 <= -dd_lim && plan.entries_blocked.is_empty() {
        plan.entries_blocked = format!("account is {} below its peak of {} USD: no new sleeve trades until it is back within {} \
                                        (exits and stops keep running)", pct(inp.equity / peak - 1.0, 1, false), comma0(peak), pct(dd_lim, 0, false));
    }

    // ---- broken bars
    let max_move = s["data"].get("max_daily_move").and_then(Value::as_f64).unwrap_or(0.5);
    let bad = bad_bars(panel, gi, max_move);
    let is_bad = |tk: &str| bad.iter().any(|(b, _)| b == tk);
    for (tk, why) in &bad {
        plan.notes.push(format!("data check: {tk} skipped tonight ({why}); no buy or sell on it until the bar looks normal"));
    }
    if do_core && (is_bad(risk) || is_bad(safe)) {
        do_core = false;
        plan.core_target = core_tk.clone();
    }

    let equity = sizing_equity(s, inp.equity);
    let mow = rk.get("max_order_weight").and_then(Value::as_f64).unwrap_or(1.0);
    let max_order = mow * equity;
    let capped = |qty: i64, one: f64, tk: &str, tag: &str, notes: &mut Vec<String>| -> i64 {
        let lim = (max_order / one).floor() as i64;
        if qty > lim {
            notes.push(if lim > 0 {
                format!("{tag}{tk}: buy cut from {qty} to {lim} shares (max {} of the account per order = {} USD)", pct(mow, 0, false), comma0(max_order))
            } else {
                format!("{tag}{tk}: one share ({} USD) is more than the {} USD order limit, skipped", comma0(one), comma0(max_order))
            });
        }
        qty.min(lim)
    };
    let cw = num(&c["weight"]);

    // ---- core
    if do_core {
        let want = plan.core_target.clone();
        if want != core_tk {
            if !core_tk.is_empty() && num(core_sh) > 0.0 {
                plan.orders.push(Order { ticker: core_tk.clone(), action: "SELL", qty: num(core_sh) as i64, book: "core".into(),
                    ref_px: px_of(&core_tk)?, reason: format!("core switch {core_tk} -> {}", if want.is_empty() { "cash" } else { &want }), fx: 1.0 });
            }
            if !want.is_empty() {
                let one = px_of(&want)? * rate(&want)?;
                let qty = (cw * equity / one).floor() as i64;
                let qty = capped(qty, one, &want, "core ", &mut plan.notes);
                if qty > 0 {
                    plan.orders.push(Order { ticker: want.clone(), action: "BUY", qty, book: "core".into(), ref_px: px_of(&want)?,
                        reason: format!("core switch -> {want}"), fx: rate(&want)? });
                    held.set("core", qty as f64 * px_of(&want)? * rate(&want)?);
                }
            }
        } else if !want.is_empty() {
            held.set("core", num(core_sh) * px_of(&want)? * rate(&want)?);
            let one = px_of(&want)? * rate(&want)?;
            let target = cw * equity;
            if held.get("core") < target * c.get("topup_below").and_then(Value::as_f64).unwrap_or(0.5) {
                let qty = capped(((target - held.get("core")) / one).floor() as i64, one, &want, "core ", &mut plan.notes);
                if qty > 0 {
                    plan.orders.push(Order { ticker: want.clone(), action: "BUY", qty, book: "core".into(), ref_px: px_of(&want)?,
                        reason: format!("core top-up to {}", pct(cw, 0, false)), fx: rate(&want)? });
                    held.set("core", held.get("core") + qty as f64 * one);
                }
            }
        }
    } else if !core_tk.is_empty() {
        held.set("core", num(core_sh) * px_of(&core_tk)? * rate(&core_tk)?);
    }

    // ---- each book decided tonight: exits, then entries into free slots
    let ideas = signals::ideas(inp.root);
    let pending_buys: Vec<String> = state.get("pending").and_then(Value::as_array).unwrap_or(&empty).iter()
        .filter(|p| str_of(p, "action") == "BUY").map(|p| str_of(p, "ticker").to_string()).collect();
    for b in &tonight {
        let cfg = bcfg(b).unwrap();
        let name = str_of(cfg, "name");
        let mine: Vec<&Value> = trades.iter().filter(|t| book_of(t) == *b).collect();
        // sleeve_signals: each rule only sees its own basket; mom = 50-day calendar return
        let iname = str_of(cfg, "idea");
        let idea = &inp_ideas(&ideas, iname)?;
        let tks: Vec<String> = cfg["candidates"].as_array().ok_or("candidates")?.iter().filter_map(|x| x.as_str())
            .filter(|t| ki.contains_key(t)).map(String::from).collect();
        let cols: Vec<usize> = tks.iter().map(|t| ki[t.as_str()]).collect();
        let sub = Panel { dates: panel.dates.clone(), keys: tks.clone(),
                          fields: panel.fields.iter().map(|(f, cc)| (f.clone(), cols.iter().map(|&j| cc[j].clone()).collect())).collect() };
        let ctx = Ctx::new(&sub);
        let params = signals::merged(&idea.central, &Params::new());
        let mut sig: Vec<(String, bool, bool, f64)> = vec![];
        for (q, t) in tks.iter().enumerate() {
            let sg = signals::rule(&ctx, &idea.rule, t, &params)?;
            let cl = &sub.fields["close"][q];
            let mom = if gi >= 50 { cl[gi] / cl[gi - 50] - 1.0 } else { NAN };
            sig.push((t.clone(), sg.entry[gi], sg.exit[gi], mom));
        }
        let sig_of = |tk: &str| sig.iter().find(|x| x.0 == tk);
        let mut exiting: Vec<String> = vec![];
        for t in &mine {
            let tk = str_of(t, "ticker");
            let entry = NaiveDate::parse_from_str(&str_of(t, "entry_date")[..10.min(str_of(t, "entry_date").len())], "%Y-%m-%d")
                .map_err(|e| format!("bad entry_date: {e}"))?;
            let held_days = bars_held(panel, *ki.get(tk).ok_or(format!("KeyError: {tk}"))?, entry, gi);
            if is_bad(tk) {
                held.set(&format!("{b}:{tk}"), num(&t["shares"]) * px_of(tk)? * rate(tk)?);
                continue;
            }
            let sx = sig_of(tk).ok_or(format!("KeyError: {tk}"))?;
            if sx.2 || held_days >= idea.max_days as i64 {
                let why = if sx.2 { "exit rule".to_string() } else { format!("held {held_days} days") };
                plan.orders.push(Order { ticker: tk.into(), action: "SELL", qty: num(&t["shares"]) as i64, book: b.clone(),
                    ref_px: px_of(tk)?, reason: format!("{name} exit ({why})"), fx: rate(tk)? });
                exiting.push(tk.into());
            } else {
                held.set(&format!("{b}:{tk}"), num(&t["shares"]) * px_of(tk)? * rate(tk)?);
            }
        }
        if !cfg["trade"].as_bool().unwrap_or(true) {
            continue;
        }
        let free = num(&cfg["slots"]) as i64 - (mine.len() as i64 - exiting.len() as i64);
        let mut held_tk: Vec<String> = trades.iter().map(|t| str_of(t, "ticker").to_string()).collect();
        held_tk.extend(plan.orders.iter().filter(|o| o.action == "BUY").map(|o| o.ticker.clone()));
        held_tk.extend(pending_buys.iter().cloned());
        let mut cands: Vec<&(String, bool, bool, f64)> = sig.iter().filter(|x| x.1 && !held_tk.contains(&x.0) && !is_bad(&x.0)).collect();
        let key = |x: &(String, bool, bool, f64)| -(if x.3.is_nan() { -9.0 } else if x.3.is_infinite() { x.3.signum() * f64::MAX } else { x.3 });
        cands.sort_by(|x, y| key(x).partial_cmp(&key(y)).unwrap());
        let names: Vec<String> = cands.iter().map(|x| x.0.clone()).collect();
        let tag = if b != "sleeve" { format!("[{b}] ") } else { String::new() };
        if !cands.is_empty() && !plan.entries_blocked.is_empty() {
            plan.notes.push(format!("{tag}skipped entries {}: {}", list_repr(&names), plan.entries_blocked));
            continue;
        }
        if cands.is_empty() {
            continue;
        }
        if free <= 0 {
            plan.notes.push(format!("{tag}signals {} but no free slot", list_repr(&names)));
        }
        let (mut filled, mut rest) = (0i64, vec![]);
        let sw = num(&cfg["slot_weight"]);
        for x in cands {
            let tk = &x.0;
            if filled >= free {
                rest.push(tk.clone());
                continue;
            }
            let one = px_of(tk)? * rate(tk)?;
            let qty = (sw * equity / one).floor() as i64;
            if qty <= 0 {
                plan.notes.push(format!("{tag}{tk}: one share costs more than a slot, skipped"));
                continue;
            }
            let qty = capped(qty, one, tk, &tag, &mut plan.notes);
            if qty <= 0 {
                continue;
            }
            plan.orders.push(Order { ticker: tk.clone(), action: "BUY", qty, book: b.clone(), ref_px: px_of(tk)?,
                reason: format!("{name} entry (50d momentum {})", pct(x.3, 1, false)), fx: rate(tk)? });
            held.set(&format!("{b}:{tk}"), qty as f64 * px_of(tk)? * rate(tk)?);
            filled += 1;
        }
        for tk in rest {
            plan.notes.push(format!("{tag}{tk}: signal but slots full"));
        }
    }

    // ---- exposure cap: drop the lowest-priority new sleeve buys, then trim the core buy
    let mg = num(&s["bot"]["max_gross"]);
    let cap = mg * equity;
    while held.sum() > cap {
        if let Some(q) = plan.orders.iter().rposition(|o| o.action == "BUY" && o.book != "core") {
            let o = plan.orders.remove(q);
            held.pop(&format!("{}:{}", o.book, o.ticker));
            plan.notes.push(format!("{}: not bought, no idle cash (would exceed {} exposure)", o.ticker, pct(mg, 0, false)));
            continue;
        }
        let Some(q) = plan.orders.iter().position(|o| o.action == "BUY" && o.book == "core") else {
            plan.notes.push("exposure above cap from existing positions (prices moved); no new buys added".into());
            break;
        };
        let over = held.sum() - cap;
        let o = &mut plan.orders[q];
        let cut = (over / (o.ref_px * o.fx)).ceil() as i64;
        o.qty -= cut;
        let v = o.qty as f64 * o.ref_px * o.fx;
        held.set("core", v);
        plan.notes.push(format!("core buy trimmed by {cut} shares to stay within cap"));
    }
    plan.gross_after = if equity != 0.0 { held.sum() / equity } else { 0.0 };
    Ok(plan)
}

fn inp_ideas(ideas: &[(String, signals::Idea)], name: &str) -> Result<signals::Idea, String> {
    ideas.iter().find(|(k, _)| k == name).map(|x| x.1.clone()).ok_or(format!("unknown idea {name}"))
}

/// decide.risk_check: the last gate before anything is sent. Any problem = nothing is sent.
pub fn risk_check(plan: &Plan, s: &Value, equity: f64, state: &Value) -> Vec<String> {
    let mut problems = vec![];
    let tol = num(&s["bot"]["order_tolerance"]);
    let bk = tradecore::config::books(s);
    let empty = vec![];
    for o in &plan.orders {
        if o.qty <= 0 {
            problems.push(format!("{}: quantity {}", o.ticker, o.qty));
        }
        if o.action == "BUY" {
            let w = if o.book == "core" { num(&s["core"]["weight"]) } else {
                bk.iter().find(|(k, _)| *k == o.book).map_or(NAN, |(_, v)| num(&v["slot_weight"]))
            };
            let target = w * equity;
            let one = o.ref_px * o.fx;
            if o.qty as f64 * one > target * (1.0 + tol) + one {
                problems.push(format!("{}: buy of {} USD is bigger than target {}", o.ticker, comma0(o.qty as f64 * one), comma0(target)));
            }
        } else {
            let core = &state["core"];
            let owned: Value = if o.book == "core" && str_of(core, "ticker") == o.ticker {
                core.get("shares").cloned().unwrap_or(json!(0))
            } else {
                // Python sum(): an int while every share count is an int, else a float
                let rows: Vec<&Value> = state.get("sleeves").and_then(Value::as_array).unwrap_or(&empty).iter()
                    .filter(|t| str_of(t, "ticker") == o.ticker && t.get("book").and_then(Value::as_str).unwrap_or("sleeve") == o.book)
                    .map(|t| &t["shares"]).collect();
                if rows.iter().all(|v| v.is_i64() || v.is_u64()) {
                    json!(rows.iter().map(|v| v.as_i64().unwrap_or(0)).sum::<i64>())
                } else {
                    json!(rows.iter().fold(0.0, |a, v| a + num(v)))
                }
            };
            if o.qty as f64 > num(&owned) {
                problems.push(format!("{}: selling {} but the {} book owns {}", o.ticker, o.qty, o.book, py_num(&owned)));
            }
        }
    }
    let mow = s["risk"].get("max_order_weight").and_then(Value::as_f64).unwrap_or(1.0);
    let max_order = mow * equity;
    for o in &plan.orders {
        let v = o.qty as f64 * o.ref_px * o.fx;
        if o.action == "BUY" && v > max_order + 1e-6 {
            problems.push(format!("{}: buy of {} USD breaks the {}-per-order rule ({} USD)", o.ticker, comma0(v), pct(mow, 0, false), comma0(max_order)));
        }
    }
    if plan.gross_after > num(&s["bot"]["max_gross"]) + 1e-9 && plan.orders.iter().any(|o| o.action == "BUY") {
        problems.push(format!("exposure after orders {} above cap", pct(plan.gross_after, 1, false)));
    }
    problems
}
