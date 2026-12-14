//! src/account.py (core trend switch + ETF breakout slots, day by day) and the core part of src/history.py
//! (core_test). Phase 4 of docs/RUST_PORT.md. Same order every day: OPEN sells (exits, core switch, stop gaps),
//! OPEN buys, DAY stops at the broker, CLOSE value + tomorrow's orders.
use crate::round_n;
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Map, Value};
use signals::num::{np_sum, std as pd_std, NAN};
use signals::{Ctx, Params};
use std::collections::HashMap;
use tradecore::bars::Panel;

/// Index of every key in the panel.
pub fn key_index(panel: &Panel) -> HashMap<String, usize> {
    panel.keys.iter().enumerate().map(|(j, k)| (k.clone(), j)).collect()
}

/// close.ffill() over the whole calendar.
pub fn ffill(col: &[f64]) -> Vec<f64> {
    let mut last = NAN;
    col.iter().map(|&x| { if !x.is_nan() { last = x; } last }).collect()
}

/// close / close.shift(days) - 1 on the shared calendar (NaN in, NaN out).
pub fn cal_ret(col: &[f64], days: usize) -> Vec<f64> {
    (0..col.len()).map(|i| if i >= days { col[i] / col[i - days] - 1.0 } else { NAN }).collect()
}

/// Calendar positions of [start, end].
pub fn span(panel: &Panel, start: Option<NaiveDate>, end: Option<NaiveDate>) -> (usize, usize) {
    let a = panel.dates.iter().position(|d| start.map_or(true, |s| *d >= s)).unwrap_or(panel.dates.len());
    let b = panel.dates.iter().rposition(|d| end.map_or(true, |e| *d <= e)).map_or(0, |x| x + 1);
    (a, b.max(a))
}

/// trend_switch as asset names per calendar day ("" = nothing).
pub fn core_assets(panel: &Panel, risk: &str, safe: &str, ma: usize) -> Result<Vec<String>, String> {
    Ok(signals::trend_switch(&Ctx::new(panel), risk, safe, ma)?
        .into_iter()
        .map(|x| match x { 1 => risk.to_string(), 2 => safe.to_string(), _ => String::new() })
        .collect())
}

pub struct Pre {
    pub core: Vec<String>,
    pub tks: Vec<String>,
    pub entry: Vec<Vec<bool>>,
    pub exit: Vec<Vec<bool>>,
    pub rank: Vec<Vec<f64>>,
    pub stop: f64,
    pub max_days: usize,
}

/// account.precompute: core target per day + one sleeve rule on `tks` (default: the ETF sleeve candidates).
pub fn precompute(root: &std::path::Path, panel: &Panel, s: &Value, idea: &str, tks: Option<Vec<String>>) -> Result<Pre, String> {
    let c = &s["core"];
    let core = core_assets(panel, c["risk_asset"].as_str().ok_or("risk")?, c["safe_asset"].as_str().ok_or("safe")?,
                           c["ma_days"].as_u64().ok_or("ma_days")? as usize)?;
    let ideas = signals::sleeve_ideas();
    let _ = root;
    let id = &ideas.iter().find(|(k, _)| k == idea).ok_or(format!("unknown idea {idea}"))?.1;
    let tks = tks.unwrap_or_else(|| s["sleeves"]["candidates"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default());
    let ctx = Ctx::new(panel);
    let ki = key_index(panel);
    let (mut entry, mut exit, mut rank) = (vec![], vec![], vec![]);
    for t in &tks {
        let sg = signals::rule(&ctx, &id.rule, t, &signals::merged(&id.central, &Params::new()))?;
        entry.push(sg.entry);
        exit.push(sg.exit);
        rank.push(cal_ret(&panel.fields["close"][*ki.get(t).ok_or(format!("{t} not in panel"))?], 50));
    }
    Ok(Pre { core, tks, entry, exit, rank, stop: id.stop, max_days: id.max_days })
}

#[derive(Debug, Clone)]
pub struct AccTrade {
    pub ticker: String,
    pub entry: NaiveDate,
    pub exit: NaiveDate,
    pub days: usize,
    pub ret: f64,
    pub why: &'static str,
}

pub struct AccountResult {
    pub dates: Vec<NaiveDate>,
    pub equity: Vec<f64>,
    pub trades: Vec<AccTrade>,
    pub slots_used: Vec<usize>,
    pub gross: Vec<f64>,
    pub metrics: Map<String, Value>,
}

struct Open {
    tk: usize, // index into pre.tks
    shares: f64,
    entry_px: f64,
    stop_px: f64,
    entry_i: usize,
}

/// account.simulate (pick: "momentum" or "alpha"; the random pick is research only and not ported).
#[allow(clippy::too_many_arguments)]
pub fn simulate(panel: &Panel, s: &Value, start: Option<NaiveDate>, end: Option<NaiveDate>, core_weight: Option<f64>,
                slots: Option<usize>, slot_weight: Option<f64>, pick: &str, pre: &Pre) -> Result<AccountResult, String> {
    let f = |v: &Value| v.as_f64().ok_or("setting".to_string());
    let core_weight = match core_weight { Some(x) => x, None => f(&s["core"]["weight"])? };
    let slot_weight = match slot_weight { Some(x) => x, None => f(&s["sleeves"]["slot_weight"])? };
    let slots = match slots {
        Some(x) => x,
        None => tradecore::config::py_round(f(&s["sleeves"]["total_weight"])? / f(&s["sleeves"]["slot_weight"])?) as usize,
    };
    let cost = f(&s["costs"]["cost_per_side"])?;
    let loss_limit = f(&s["risk"]["max_daily_loss_no_new_sleeves"])?;
    let ki = key_index(panel);
    let col = |t: &str| ki.get(t).copied().ok_or(format!("{t} not in panel"));
    let tj: Vec<usize> = pre.tks.iter().map(|t| col(t)).collect::<Result<_, _>>()?;
    let (o, lo) = (&panel.fields["open"], &panel.fields["low"]);
    let cf: Vec<Vec<f64>> = panel.fields["close"].iter().map(|c| ffill(c)).collect();
    let (a, b) = span(panel, start, end);
    if a >= b {
        return Err("empty window".into());
    }
    let nk = panel.keys.len();

    let mut cash = 1.0f64;
    let (mut core_tk, mut core_sh): (Option<usize>, f64) = (None, 0.0);
    let mut open: Vec<Open> = vec![];
    let mut pend_core: Option<Option<usize>> = None;
    let mut pend_exit: Vec<usize> = vec![]; // tickers (index into pre.tks)
    let mut pend_entry: Vec<usize> = vec![];
    let mut prev_eq = 1.0f64;
    let (mut eq_hist, mut slot_hist, mut gross_hist) = (vec![], vec![], vec![]);
    let mut done: Vec<(Open, usize, f64, &'static str)> = vec![];
    let mut px_open = vec![0.0; nk];

    let value = |px: &dyn Fn(usize) -> f64, cash: f64, core_tk: Option<usize>, core_sh: f64, open: &[Open]| -> f64 {
        let v = cash + core_tk.map_or(0.0, |j| core_sh * px(j));
        let mut s = 0.0;
        for t in open {
            s += t.shares * px(tj[t.tk]);
        }
        v + s
    };

    for gi in a..b {
        let i = gi - a;
        for j in 0..nk {
            px_open[j] = if o[j][gi].is_nan() { if i > 0 { cf[j][gi - 1] } else { cf[j][gi] } } else { o[j][gi] };
        }
        let po = |j: usize| px_open[j];
        let oo = |j: usize| o[j][gi];
        // ---- OPEN: sells first
        let mut q = 0;
        while q < open.len() {
            let jt = tj[open[q].tk];
            if pend_exit.contains(&open[q].tk) && !o[jt][gi].is_nan() {
                let t = open.remove(q);
                cash += t.shares * o[jt][gi] * (1.0 - cost);
                done.push((t, gi, o[jt][gi], "exit"));
            } else {
                q += 1;
            }
        }
        pend_exit.retain(|tk| open.iter().any(|t| t.tk == *tk));
        if let Some(want) = pend_core {
            if core_tk.map_or(true, |j| !o[j][gi].is_nan()) {
                if let Some(j) = core_tk {
                    cash += core_sh * o[j][gi] * (1.0 - cost);
                    core_tk = None;
                    core_sh = 0.0;
                }
                let eq_open = value(&po, cash, core_tk, core_sh, &open);
                if let Some(w) = want {
                    if !o[w][gi].is_nan() {
                        let spend = core_weight * eq_open;
                        core_tk = Some(w);
                        core_sh = spend * (1.0 - cost) / o[w][gi];
                        cash -= spend;
                    }
                }
                pend_core = None;
            }
        }
        let mut q = 0;
        while q < open.len() {
            let jt = tj[open[q].tk];
            if open[q].entry_i < i && o[jt][gi] <= open[q].stop_px {
                let t = open.remove(q);
                cash += t.shares * o[jt][gi] * (1.0 - cost);
                done.push((t, gi, o[jt][gi], "stop-gap"));
            } else {
                q += 1;
            }
        }
        // ---- OPEN: buys
        let eq_open = value(&po, cash, core_tk, core_sh, &open);
        for &tk in &pend_entry {
            let jt = tj[tk];
            if open.len() >= slots || o[jt][gi].is_nan() {
                continue;
            }
            let spend = slot_weight * eq_open;
            let sh = spend * (1.0 - cost) / o[jt][gi];
            cash -= spend;
            open.push(Open { tk, shares: sh, entry_px: o[jt][gi], stop_px: o[jt][gi] * (1.0 - pre.stop), entry_i: i });
        }
        pend_entry.clear();
        // ---- DAY: stops at the broker
        let mut q = 0;
        while q < open.len() {
            let jt = tj[open[q].tk];
            if lo[jt][gi] <= open[q].stop_px {
                let t = open.remove(q);
                cash += t.shares * t.stop_px * (1.0 - cost);
                let px = t.stop_px;
                done.push((t, gi, px, "stop"));
            } else {
                q += 1;
            }
        }
        let _ = oo;
        // ---- CLOSE
        let pc = |j: usize| cf[j][gi];
        let eq = value(&pc, cash, core_tk, core_sh, &open);
        eq_hist.push(eq);
        slot_hist.push(open.len());
        gross_hist.push((eq - cash) / eq);
        let blocked = eq < prev_eq * (1.0 - loss_limit);
        prev_eq = eq;
        let want = &pre.core[gi];
        let want_j = if want.is_empty() { None } else { Some(col(want)?) };
        if want_j != core_tk {
            pend_core = Some(want_j);
        }
        for t in &open {
            if (pre.exit[t.tk][gi] || (i - t.entry_i + 1) >= pre.max_days) && !pend_exit.contains(&t.tk) {
                pend_exit.push(t.tk);
            }
        }
        if !blocked {
            let free = slots as i64 - (open.len() as i64 - pend_exit.len() as i64);
            let mut cands: Vec<usize> = (0..pre.tks.len()).filter(|&k| pre.entry[k][gi] && !open.iter().any(|t| t.tk == k)).collect();
            if pick == "momentum" {
                let key = |k: usize| { let r = pre.rank[k][gi]; -(if r.is_nan() { -9.0 } else { r }) };
                cands.sort_by(|x, y| key(*x).partial_cmp(&key(*y)).unwrap());
            } else {
                cands.sort_by(|x, y| pre.tks[*x].cmp(&pre.tks[*y]));
            }
            cands.truncate(free.max(0) as usize);
            pend_entry = cands;
        }
    }
    let dates = panel.dates[a..b].to_vec();
    let c2 = (1.0 - cost) * (1.0 - cost);
    let trades: Vec<AccTrade> = done
        .iter()
        .map(|(t, gi, px, why)| AccTrade { ticker: pre.tks[t.tk].clone(), entry: dates[t.entry_i], exit: panel.dates[*gi],
                                         days: gi - a - t.entry_i + 1, ret: px / t.entry_px * c2 - 1.0, why })
        .collect();
    let metrics = account_metrics(&dates, &eq_hist, &trades, &slot_hist, &gross_hist);
    Ok(AccountResult { dates, equity: eq_hist, trades, slots_used: slot_hist, gross: gross_hist, metrics })
}

/// years, cagr, max drawdown, sharpe of an equity curve (pct_change().dropna(), mean / std * sqrt(252)).
pub fn curve_stats(dates: &[NaiveDate], eq: &[f64]) -> (f64, f64, f64, f64) {
    let years = (((*dates.last().unwrap() - dates[0]).num_days() as f64) / 365.25).max(1e-9);
    let daily: Vec<f64> = (1..eq.len()).map(|i| eq[i] / eq[i - 1] - 1.0).collect();
    let (mut cm, mut dd) = (f64::NEG_INFINITY, f64::INFINITY);
    for &x in eq {
        cm = cm.max(x);
        dd = dd.min(x / cm - 1.0);
    }
    let cagr = eq.last().unwrap().powf(1.0 / years) - 1.0;
    let sd = pd_std(&daily);
    let mean = if daily.is_empty() { NAN } else { np_sum(&daily) / daily.len() as f64 };
    let sharpe = if sd > 0.0 { mean / sd * 252f64.sqrt() } else { NAN };
    (cagr, dd, sharpe, years)
}

fn jf(x: f64) -> Value {
    crate::jf(x)
}

pub fn account_metrics(dates: &[NaiveDate], eq: &[f64], t: &[AccTrade], slots: &[usize], gross: &[f64]) -> Map<String, Value> {
    let (cagr, dd, sharpe, _) = curve_stats(dates, eq);
    let pos: Vec<f64> = t.iter().map(|x| x.ret).filter(|&r| r > 0.0).collect();
    let neg: Vec<f64> = t.iter().map(|x| x.ret).filter(|&r| r <= 0.0).collect();
    let (wins, losses) = (np_sum(&pos), -np_sum(&neg));
    let mut m = Map::new();
    m.insert("total_return".into(), jf(eq.last().unwrap() - 1.0));
    m.insert("cagr".into(), jf(cagr));
    m.insert("max_drawdown".into(), jf(dd));
    m.insert("return_per_drawdown".into(), jf(if dd < 0.0 { cagr / dd.abs() } else { f64::INFINITY }));
    m.insert("sharpe".into(), jf(sharpe));
    m.insert("sleeve_trades".into(), json!(t.len()));
    m.insert("sleeve_pf".into(), jf(if losses > 0.0 { wins / losses } else { NAN }));
    m.insert("avg_slots_used".into(), jf(slots.iter().sum::<usize>() as f64 / slots.len() as f64));
    m.insert("max_gross".into(), jf(gross.iter().copied().fold(f64::NEG_INFINITY, f64::max)));
    m
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn period_of(s: &Value, year: i32) -> &'static str {
    let w = &s["windows"];
    let ts: i32 = w["train_start"].as_str().unwrap_or("0000")[..4].parse().unwrap_or(0);
    let te: i32 = w["train_end"].as_str().unwrap_or("0000")[..4].parse().unwrap_or(0);
    if year < ts { "history" } else if year <= te { "training" } else { "locked" }
}

/// src/history.py core_test: the core alone (100%, no slots) over 2015-2021 vs buying and holding its risk asset.
pub fn core_test(root: &std::path::Path, s: &Value) -> Result<Value, String> {
    let c = &s["core"];
    let risk = c["risk_asset"].as_str().ok_or("risk")?.to_string();
    let safe = c["safe_asset"].as_str().ok_or("safe")?.to_string();
    let mut keys: Vec<String> = vec![];
    for k in [vec![risk.clone(), safe.clone(), "CSPX".into()], strs(&s["sleeves"]["candidates"])].concat() {
        if !keys.contains(&k) {
            keys.push(k);
        }
    }
    let have: Vec<String> = keys.into_iter().filter(|k| root.join("data").join("long").join(format!("{k}.csv")).exists()).collect();
    if !have.contains(&risk) || !have.contains(&safe) {
        return Ok(json!({"pass": false, "why": "no long history for the core assets"}));
    }
    let panel = tradecore::bars::load_panel(root, &have, true, "long")?;
    let mut s2 = s.clone();
    let cands: Vec<Value> = strs(&s["sleeves"]["candidates"]).into_iter().filter(|k| have.contains(k)).map(Value::from).collect();
    s2["sleeves"]["candidates"] = Value::Array(cands);
    let w = &s["windows"];
    let hs = crate::date(w["history_start"].as_str().ok_or("history_start")?)?;
    let he = crate::date(w["history_end"].as_str().ok_or("history_end")?)?;
    let pre = precompute(root, &panel, &s2, "breakout", None)?;
    let r = simulate(&panel, &s2, Some(hs), Some(he), Some(1.0), Some(0), None, "momentum", &pre)?;
    let mut bh = s2.clone();
    bh["core"]["safe_asset"] = Value::from(risk.clone());
    let preb = precompute(root, &panel, &bh, "breakout", None)?;
    let b = simulate(&panel, &bh, Some(hs), Some(he), Some(1.0), Some(0), None, "momentum", &preb)?;
    let by_year = |dates: &[NaiveDate], eq: &[f64]| -> Vec<(i32, f64, f64)> {
        let mut out: Vec<(i32, f64, f64)> = vec![];
        for (d, v) in dates.iter().zip(eq) {
            match out.last_mut() {
                Some(l) if l.0 == d.year() => l.2 = *v,
                _ => out.push((d.year(), *v, *v)),
            }
        }
        out
    };
    let years: Vec<Value> = by_year(&r.dates, &r.equity).iter().map(|(y, f0, l)| json!({"year": y, "return": l / f0 - 1.0})).collect();
    let full = simulate(&panel, &s2, Some(hs), None, Some(1.0), Some(0), None, "momentum", &pre)?;
    let mut prev: Option<f64> = None;
    let mut every = vec![];
    for (y, f0, l) in by_year(&full.dates, &full.equity) {
        let st = prev.unwrap_or(f0);
        every.push(json!({"year": y, "return": l / st - 1.0, "period": period_of(s, y)}));
        prev = Some(l);
    }
    let g = |m: &Map<String, Value>, k: &str| crate::engine::num(&m[k]);
    let (m, mb) = (&r.metrics, &b.metrics);
    let ok = g(m, "cagr") > 0.0 && g(m, "return_per_drawdown") >= g(mb, "return_per_drawdown");
    let r2 = |x: f64| if x.is_finite() { json!(round_n(x, 2)) } else { jf(x) };
    Ok(json!({"cagr": round_n(g(m, "cagr"), 4), "max_drawdown": round_n(g(m, "max_drawdown"), 4),
              "return_per_drawdown": r2(g(m, "return_per_drawdown")), "hold_cagr": round_n(g(mb, "cagr"), 4),
              "hold_max_drawdown": round_n(g(mb, "max_drawdown"), 4), "hold_return_per_drawdown": r2(g(mb, "return_per_drawdown")),
              "years": years, "all_years": every, "start": r.dates[0].to_string(), "pass": ok,
              "why": if ok { String::new() } else { format!("loses money or does worse per drawdown than just holding {risk}") }}))
}
