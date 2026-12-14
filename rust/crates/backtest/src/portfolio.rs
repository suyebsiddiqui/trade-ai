//! src/portfolio.py: whole-account backtest of the LIVE mix (every traded book, one pot of cash, the live bot's
//! order, realistic fills, daily-loss block and drawdown brake). Signals on local prices; the account in USD.
use crate::account::{cal_ret, core_assets, curve_stats, ffill, key_index, span};
use crate::{jf, round_n};
use chrono::NaiveDate;
use serde_json::{json, Map, Value};
use signals::num::{np_sum, NAN};
use signals::{Ctx, Params};
use std::path::Path;
use tradecore::bars::Panel;

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// live_books: books() with trade = true, in priority order.
pub fn live_books(s: &Value) -> Vec<(String, Value)> {
    tradecore::config::books(s).into_iter().filter(|(_, b)| b["trade"].as_bool().unwrap_or(true)).collect()
}

/// portfolio.load: the core assets + every candidate of the books that has a data/long file (sorted), outer join.
pub fn load(root: &Path, s: &Value, books: &[(String, Value)]) -> Result<Panel, String> {
    let mut keys: Vec<String> = vec![s["core"]["risk_asset"].as_str().unwrap_or("").into(), s["core"]["safe_asset"].as_str().unwrap_or("").into()];
    for (_, b) in books {
        keys.extend(strs(&b["candidates"]));
    }
    keys.sort();
    keys.dedup();
    let have: Vec<String> = keys.into_iter().filter(|k| root.join("data").join("long").join(format!("{k}.csv")).exists()).collect();
    tradecore::bars::load_panel(root, &have, true, "long")
}

/// portfolio.to_usd: EUR tickers' open/high/low/close x the day's EUR/USD (data/long/EURUSD.csv, ffill then bfill).
pub fn to_usd(root: &Path, panel: &Panel, s: &Value) -> Result<Panel, String> {
    if !root.join("data").join("long").join("EURUSD.csv").exists() {
        return Err("data/long/EURUSD.csv missing (the Python side downloads it)".into());
    }
    let fxp = tradecore::bars::load_panel(root, &["EURUSD".to_string()], false, "long")?;
    let pos: std::collections::HashMap<NaiveDate, f64> = fxp.dates.iter().copied().zip(fxp.fields["close"][0].iter().copied()).collect();
    let raw: Vec<f64> = panel.dates.iter().map(|d| pos.get(d).copied().unwrap_or(NAN)).collect();
    let mut fx = ffill(&raw);
    let first = fx.iter().copied().find(|x| !x.is_nan()).unwrap_or(NAN);
    for x in fx.iter_mut() {
        if x.is_nan() { *x = first; } else { break; }
    }
    let mut out = panel.clone();
    for (j, k) in panel.keys.iter().enumerate() {
        let cur = s["universe"].get(k).and_then(|u| u.get("currency")).and_then(Value::as_str).unwrap_or("USD");
        if cur != "EUR" {
            continue;
        }
        for f in ["open", "high", "low", "close"] {
            let col = &mut out.fields.get_mut(f).unwrap()[j];
            for (v, r) in col.iter_mut().zip(&fx) {
                *v *= r;
            }
        }
    }
    Ok(out)
}

pub struct BookPre {
    pub name: String,
    pub cols: Vec<usize>, // panel columns of its tickers
    pub tks: Vec<String>,
    pub entry: Vec<Vec<bool>>,
    pub exit: Vec<Vec<bool>>,
    pub rank: Vec<Vec<f64>>,
    pub stop: f64,
    pub max_days: usize,
    pub slots: usize,
    pub w: f64,
}

pub struct Pre {
    pub core: Vec<String>,
    pub books: Vec<BookPre>,
}

fn sub_panel(panel: &Panel, cols: &[usize]) -> Panel {
    Panel {
        dates: panel.dates.clone(),
        keys: cols.iter().map(|&j| panel.keys[j].clone()).collect(),
        fields: panel.fields.iter().map(|(f, c)| (f.clone(), cols.iter().map(|&j| c[j].clone()).collect())).collect(),
    }
}

/// portfolio.precompute: core target + every book's signals, each rule seeing only its own basket.
pub fn precompute(root: &Path, panel: &Panel, s: &Value, books: &[(String, Value)]) -> Result<Pre, String> {
    let c = &s["core"];
    let core = core_assets(panel, c["risk_asset"].as_str().ok_or("risk")?, c["safe_asset"].as_str().ok_or("safe")?,
                           c["ma_days"].as_u64().ok_or("ma_days")? as usize)?;
    let ki = key_index(panel);
    let ideas = signals::ideas(root);
    let mut out = vec![];
    for (name, b) in books {
        let tks: Vec<String> = strs(&b["candidates"]).into_iter().filter(|t| ki.contains_key(t)).collect();
        if tks.is_empty() {
            continue;
        }
        let iname = b["idea"].as_str().ok_or("idea")?;
        let id = &ideas.iter().find(|(k, _)| k == iname).ok_or(format!("unknown idea {iname}"))?.1;
        let cols: Vec<usize> = tks.iter().map(|t| ki[t]).collect();
        let sub = sub_panel(panel, &cols);
        let ctx = Ctx::new(&sub);
        let (mut entry, mut exit, mut rank) = (vec![], vec![], vec![]);
        for (q, t) in tks.iter().enumerate() {
            let sg = signals::rule(&ctx, &id.rule, t, &signals::merged(&id.central, &Params::new()))?;
            entry.push(sg.entry);
            exit.push(sg.exit);
            rank.push(cal_ret(&sub.fields["close"][q], 50));
        }
        out.push(BookPre { name: name.clone(), cols, tks, entry, exit, rank, stop: id.stop, max_days: id.max_days,
                           slots: b["slots"].as_u64().unwrap_or(0) as usize, w: b["slot_weight"].as_f64().unwrap_or(0.0) });
    }
    Ok(Pre { core, books: out })
}

#[derive(Debug, Clone)]
pub struct PTrade {
    pub book: String,
    pub ticker: String,
    pub entry: NaiveDate,
    pub exit: NaiveDate,
    pub ret: f64,
    pub weight: f64,
    pub why: &'static str,
}

pub struct PResult {
    pub dates: Vec<NaiveDate>,
    pub equity: Vec<f64>,
    pub trades: Vec<PTrade>,
    pub gross: Vec<f64>,
    pub skipped: usize,
}

#[derive(Clone)]
struct Pos {
    book: usize,
    col: usize,
    shares: f64,
    entry_px: f64,
    stop_px: f64,
    entry_i: usize,
}

/// portfolio.simulate on a USD panel (same calendar and columns as the panel `pre` was computed on).
pub fn simulate(panel: &Panel, s: &Value, pre: &Pre, start: Option<NaiveDate>, end: Option<NaiveDate>, core_weight: Option<f64>,
                realistic: bool) -> Result<PResult, String> {
    let f = |v: &Value| v.as_f64().ok_or("setting".to_string());
    let cw = match core_weight { Some(x) => x, None => f(&s["core"]["weight"])? };
    let cost = f(&s["costs"]["cost_per_side"])?;
    let (collar, chase) = (f(&s["bot"]["limit_collar"])?, f(&s["bot"]["max_chase"])?);
    let day_lim = f(&s["risk"]["max_daily_loss_no_new_sleeves"])?;
    let dd_lim = s["risk"].get("max_drawdown_no_new_sleeves").and_then(Value::as_f64).unwrap_or(0.0);
    let ki = key_index(panel);
    let (o, lo) = (&panel.fields["open"], &panel.fields["low"]);
    let cf: Vec<Vec<f64>> = panel.fields["close"].iter().map(|c| ffill(c)).collect();
    let (a, b) = span(panel, start, end);
    if a >= b {
        return Err("empty window".into());
    }
    let nk = panel.keys.len();
    let mut cash = 1.0f64;
    let (mut core_tk, mut core_sh): (Option<usize>, f64) = (None, 0.0);
    let mut pos: Vec<Pos> = vec![];
    let mut pend_core: Option<Option<usize>> = None;
    let mut pend_exit: Vec<(usize, usize)> = vec![];
    let mut pend_entry: Vec<(usize, usize, f64)> = vec![]; // (book, col, signal close)
    let (mut peak, mut prev_eq) = (1.0f64, 1.0f64);
    let (mut eq_hist, mut gross_hist) = (vec![], vec![]);
    let mut closed: Vec<(Pos, usize, f64, &'static str)> = vec![];
    let mut skipped = 0usize;
    let mut px_open = vec![0.0; nk];
    let value = |px: &dyn Fn(usize) -> f64, cash: f64, core_tk: Option<usize>, core_sh: f64, pos: &[Pos]| -> f64 {
        let v = cash + core_tk.map_or(0.0, |j| core_sh * px(j));
        let mut s = 0.0;
        for p in pos {
            s += p.shares * px(p.col);
        }
        v + s
    };
    for gi in a..b {
        let i = gi - a;
        for j in 0..nk {
            px_open[j] = if o[j][gi].is_nan() { if i > 0 { cf[j][gi - 1] } else { cf[j][gi] } } else { o[j][gi] };
        }
        let po = |j: usize| px_open[j];
        let mut q = 0;
        while q < pos.len() {
            let p = &pos[q];
            if pend_exit.contains(&(p.book, p.col)) && !o[p.col][gi].is_nan() {
                let p = pos.remove(q);
                cash += p.shares * o[p.col][gi] * (1.0 - cost);
                let px = o[p.col][gi];
                closed.push((p, gi, px, "exit"));
            } else {
                q += 1;
            }
        }
        pend_exit.retain(|x| pos.iter().any(|p| (p.book, p.col) == *x));
        if let Some(want) = pend_core {
            if core_tk.map_or(true, |j| !o[j][gi].is_nan()) {
                if let Some(j) = core_tk {
                    cash += core_sh * o[j][gi] * (1.0 - cost);
                    core_tk = None;
                    core_sh = 0.0;
                }
                if let Some(w) = want {
                    if !o[w][gi].is_nan() {
                        let spend = (cw * value(&po, cash, core_tk, core_sh, &pos)).min(cash);
                        core_tk = Some(w);
                        core_sh = spend * (1.0 - cost) / o[w][gi];
                        cash -= spend;
                    }
                }
                pend_core = None;
            }
        }
        let mut q = 0;
        while q < pos.len() {
            if pos[q].entry_i < i && o[pos[q].col][gi] <= pos[q].stop_px {
                let p = pos.remove(q);
                cash += p.shares * o[p.col][gi] * (1.0 - cost);
                let px = o[p.col][gi];
                closed.push((p, gi, px, "stop-gap"));
            } else {
                q += 1;
            }
        }
        let eq_open = value(&po, cash, core_tk, core_sh, &pos);
        for &(bk, col, rf) in &pend_entry {
            let bp = &pre.books[bk];
            if o[col][gi].is_nan() || pos.iter().filter(|p| p.book == bk).count() >= bp.slots || pos.iter().any(|p| p.col == col) {
                continue;
            }
            let mut fill = o[col][gi];
            if realistic && rf > 0.0 {
                if fill > rf * (1.0 + chase) {
                    skipped += 1;
                    continue;
                }
                if fill > rf * (1.0 + collar) {
                    fill = fill * (1.0 + collar);
                }
            }
            let spend = bp.w * eq_open;
            if spend > cash {
                continue;
            }
            cash -= spend;
            pos.push(Pos { book: bk, col, shares: spend * (1.0 - cost) / fill, entry_px: fill, stop_px: fill * (1.0 - bp.stop), entry_i: i });
        }
        pend_entry.clear();
        let mut q = 0;
        while q < pos.len() {
            if lo[pos[q].col][gi] <= pos[q].stop_px {
                let p = pos.remove(q);
                cash += p.shares * p.stop_px * (1.0 - cost);
                let px = p.stop_px;
                closed.push((p, gi, px, "stop"));
            } else {
                q += 1;
            }
        }
        let pc = |j: usize| cf[j][gi];
        let eq = value(&pc, cash, core_tk, core_sh, &pos);
        eq_hist.push(eq);
        gross_hist.push((eq - cash) / eq);
        peak = peak.max(eq);
        let blocked = eq < prev_eq * (1.0 - day_lim) || (dd_lim != 0.0 && eq / peak - 1.0 <= -dd_lim);
        prev_eq = eq;
        let want = &pre.core[gi];
        let want_j = if want.is_empty() { None } else { Some(*ki.get(want).ok_or(format!("{want} not in panel"))?) };
        if cw > 0.0 && want_j != core_tk {
            pend_core = Some(want_j);
        }
        for p in &pos {
            let bp = &pre.books[p.book];
            let k = bp.cols.iter().position(|&c| c == p.col).unwrap();
            if (bp.exit[k][gi] || (i - p.entry_i + 1) >= bp.max_days) && !pend_exit.contains(&(p.book, p.col)) {
                pend_exit.push((p.book, p.col));
            }
        }
        if !blocked {
            let mut taken: Vec<usize> = pos.iter().map(|p| p.col).collect();
            for (bk, bp) in pre.books.iter().enumerate() {
                let free = bp.slots as i64 - (pos.iter().filter(|p| p.book == bk).count() as i64 - pend_exit.iter().filter(|x| x.0 == bk).count() as i64);
                if free <= 0 {
                    continue;
                }
                let mut cands: Vec<usize> = (0..bp.tks.len()).filter(|&k| bp.entry[k][gi] && !taken.contains(&bp.cols[k])).collect();
                let key = |k: usize| { let r = bp.rank[k][gi]; -(if r.is_nan() { -9.0 } else { r }) };
                cands.sort_by(|x, y| key(*x).partial_cmp(&key(*y)).unwrap());
                for &k in cands.iter().take(free as usize) {
                    pend_entry.push((bk, bp.cols[k], cf[bp.cols[k]][gi]));
                    taken.push(bp.cols[k]);
                }
            }
        }
    }
    let dates = panel.dates[a..b].to_vec();
    let c2 = (1.0 - cost) * (1.0 - cost);
    let trades = closed
        .iter()
        .map(|(p, gi, px, why)| PTrade { book: pre.books[p.book].name.clone(), ticker: panel.keys[p.col].clone(), entry: dates[p.entry_i],
                                         exit: panel.dates[*gi], ret: px / p.entry_px * c2 - 1.0, weight: pre.books[p.book].w, why })
        .collect();
    Ok(PResult { dates, equity: eq_hist, trades, gross: gross_hist, skipped })
}

pub fn metrics(r: &PResult) -> Map<String, Value> {
    let (cagr, dd, sharpe, _) = curve_stats(&r.dates, &r.equity);
    let mut m = Map::new();
    m.insert("cagr".into(), jf(cagr));
    m.insert("max_drawdown".into(), jf(dd));
    m.insert("return_per_drawdown".into(), jf(if dd < 0.0 { cagr / dd.abs() } else { f64::INFINITY }));
    m.insert("sharpe".into(), jf(sharpe));
    m.insert("avg_invested".into(), jf(np_sum(&r.gross) / r.gross.len() as f64));
    m.insert("trades".into(), json!(r.trades.len()));
    m.insert("skipped_gaps".into(), json!(r.skipped));
    m
}

/// portfolio.by_book: per book (sorted by name) trades, profit factor, average trade, contribution.
pub fn by_book(r: &PResult) -> Map<String, Value> {
    let mut names: Vec<&String> = r.trades.iter().map(|t| &t.book).collect();
    names.sort();
    names.dedup();
    let mut out = Map::new();
    for bk in names {
        let g: Vec<&PTrade> = r.trades.iter().filter(|t| &t.book == bk).collect();
        let rets: Vec<f64> = g.iter().map(|t| t.ret).collect();
        let w = np_sum(&rets.iter().copied().filter(|&x| x > 0.0).collect::<Vec<_>>());
        let lo = -np_sum(&rets.iter().copied().filter(|&x| x <= 0.0).collect::<Vec<_>>());
        let contrib: Vec<f64> = g.iter().map(|t| t.ret * t.weight).collect();
        out.insert(bk.clone(), json!({"trades": g.len(), "pf": if lo > 0.0 { json!(round_n(w / lo, 2)) } else { Value::Null },
                                      "avg_trade": round_n(np_sum(&rets) / rets.len() as f64, 4),
                                      "contribution": round_n(np_sum(&contrib), 3)}));
    }
    out
}

/// portfolio.periods
pub fn periods(s: &Value) -> Result<Vec<(&'static str, NaiveDate, Option<NaiveDate>)>, String> {
    let w = &s["windows"];
    let d = |k: &str| crate::date(w[k].as_str().ok_or(format!("windows.{k}"))?);
    Ok(vec![("history 2015-21", d("history_start")?, Some(d("history_end")?)),
            ("training 2022-24", d("train_start")?, Some(d("train_end")?)),
            ("locked 2025+", d("lock_start")?, None),
            ("choose on 2015-24", d("history_start")?, Some(d("train_end")?)),
            ("full 2015+", d("history_start")?, None)])
}

/// portfolio.run: metrics per period + per book (2015 -> today) for a set of books.
pub fn run(root: &Path, s: &Value, books: &[(String, Value)], core_weight: Option<f64>, realistic: bool) -> Result<(Map<String, Value>, Map<String, Value>), String> {
    let panel = load(root, s, books)?;
    let pre = precompute(root, &panel, s, books)?;
    let usd = to_usd(root, &panel, s)?;
    let mut res = Map::new();
    for (name, a, b) in periods(s)? {
        res.insert(name.into(), Value::Object(metrics(&simulate(&usd, s, &pre, Some(a), b, core_weight, realistic)?)));
    }
    let hs = crate::date(s["windows"]["history_start"].as_str().ok_or("history_start")?)?;
    let bb = by_book(&simulate(&usd, s, &pre, Some(hs), None, core_weight, realistic)?);
    Ok((res, bb))
}
