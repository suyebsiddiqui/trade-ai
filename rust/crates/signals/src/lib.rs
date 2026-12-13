//! signals: the Rust port of src/signals.py (phase 2, docs/RUST_PORT.md).
//! Every rule works on a ticker's own bars (NaN closes dropped) and is put back on the shared calendar:
//! entry/exit decided at that day's close, no bar that day = no signal. Numerics follow pandas bit for bit (num.rs).
pub mod num;

use num::*;
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use tradecore::bars::Panel;

pub type Params = Map<String, Value>;

#[derive(Debug, Clone, PartialEq)]
pub struct Sig {
    pub entry: Vec<bool>,
    pub exit: Vec<bool>,
}

/// A panel plus the per-panel momentum-rank cache (src/signals.py _RANK_CACHE).
pub struct Ctx<'a> {
    pub panel: &'a Panel,
    rank: RefCell<HashMap<usize, Rc<Vec<Vec<f64>>>>>,
}

impl<'a> Ctx<'a> {
    pub fn new(panel: &'a Panel) -> Self {
        Ctx { panel, rank: RefCell::new(HashMap::new()) }
    }
    pub fn col(&self, field: &str, ticker: &str) -> Result<&'a [f64], String> {
        let j = self.panel.keys.iter().position(|k| k == ticker).ok_or(format!("{ticker} not in panel"))?;
        Ok(&self.panel.fields[field][j])
    }
    /// (calendar positions, closes) of the ticker's own bars
    pub fn own(&self, ticker: &str) -> Result<(Vec<usize>, Vec<f64>), String> {
        let c = self.col("close", ticker)?;
        let pos: Vec<usize> = (0..c.len()).filter(|&i| !c[i].is_nan()).collect();
        let v = pos.iter().map(|&i| c[i]).collect();
        Ok((pos, v))
    }
    /// _mom_rank: percentile rank of each ticker's `days`-day return (own bars) among the panel's tickers that day.
    pub fn mom_rank(&self, days: usize) -> Rc<Vec<Vec<f64>>> {
        if let Some(r) = self.rank.borrow().get(&days) {
            return r.clone();
        }
        let n = self.panel.dates.len();
        let keys = &self.panel.keys;
        let mut ret = vec![vec![NAN; n]; keys.len()];
        for (j, k) in keys.iter().enumerate() {
            let (pos, c) = self.own(k).unwrap();
            let sh = shift(&c, days);
            for (q, &i) in pos.iter().enumerate() {
                ret[j][i] = c[q] / sh[q] - 1.0;
            }
        }
        let mut rank = vec![vec![NAN; n]; keys.len()];
        let mut row = vec![0.0; keys.len()];
        for i in 0..n {
            for j in 0..keys.len() {
                row[j] = ret[j][i];
            }
            let r = pct_rank_row(&row);
            for j in 0..keys.len() {
                rank[j][i] = r[j];
            }
        }
        let rc = Rc::new(rank);
        let mut cache = self.rank.borrow_mut();
        cache.clear(); // Python keeps one entry
        cache.insert(days, rc.clone());
        rc
    }
}

fn pf(p: &Params, k: &str, d: f64) -> f64 {
    p.get(k).and_then(Value::as_f64).unwrap_or(d)
}
fn pu(p: &Params, k: &str, d: usize) -> usize {
    p.get(k).and_then(Value::as_f64).map(|x| x as usize).unwrap_or(d)
}
fn ps<'p>(p: &'p Params, k: &str, d: &'p str) -> &'p str {
    p.get(k).and_then(Value::as_str).unwrap_or(d)
}

fn on(n: usize, pos: &[usize], entry: &[bool], exit: &[bool]) -> Sig {
    let mut s = Sig { entry: vec![false; n], exit: vec![false; n] };
    for (q, &i) in pos.iter().enumerate() {
        s.entry[i] = entry[q];
        s.exit[i] = exit[q];
    }
    s
}

fn gt(a: &[f64], b: &[f64]) -> Vec<bool> {
    a.iter().zip(b).map(|(x, y)| x > y).collect()
}
fn lt(a: &[f64], b: &[f64]) -> Vec<bool> {
    a.iter().zip(b).map(|(x, y)| x < y).collect()
}
fn ma(c: &[f64], n: usize) -> Vec<f64> {
    rolling_mean(c, n, n)
}

/// The rank of `ticker` on its own bars.
fn rank_own(ctx: &Ctx, ticker: &str, pos: &[usize], days: usize) -> Vec<f64> {
    let j = ctx.panel.keys.iter().position(|k| k == ticker).unwrap();
    let r = ctx.mom_rank(days);
    pos.iter().map(|&i| r[j][i]).collect()
}

/// _rsi as it is active in src/signals.py: the later (intraday) definition, ewm without min_periods.
fn rsi(c: &[f64], n: usize) -> Vec<f64> {
    let d: Vec<f64> = (0..c.len()).map(|i| if i == 0 { NAN } else { c[i] - c[i - 1] }).collect();
    let up_in: Vec<f64> = d.iter().map(|&x| if x > 0.0 || x.is_nan() { x } else if x < 0.0 { 0.0 } else { x }).collect();
    let up_in: Vec<f64> = up_in.iter().map(|&x| if x < 0.0 { 0.0 } else { x }).collect();
    let dn_in: Vec<f64> = d.iter().map(|&x| if x > 0.0 { -0.0 } else { -x }).collect();
    let a = 1.0 / n as f64;
    let up = ewm_mean_alpha(&up_in, a, 0);
    let dn = ewm_mean_alpha(&dn_in, a, 0);
    up.iter()
        .zip(&dn)
        .map(|(&u, &v)| {
            let v = if v == 0.0 { NAN } else { v };
            100.0 - 100.0 / (1.0 + u / v)
        })
        .collect()
}

/// trend_switch target per calendar day: 0 = nothing, 1 = risk, 2 = safe (risk wins when risk == safe).
pub fn trend_switch(ctx: &Ctx, risk: &str, safe: &str, ma_days: usize) -> Result<Vec<u8>, String> {
    let n = ctx.panel.dates.len();
    let (pos, c) = ctx.own(risk)?;
    ctx.col("close", safe)?;
    let m = ma(&c, ma_days);
    let (mut above, mut ready) = (vec![false; n], vec![false; n]);
    let (mut a, mut r) = (false, false);
    let mut q = 0;
    for i in 0..n {
        if q < pos.len() && pos[q] == i {
            a = c[q] > m[q];
            r = !m[q].is_nan();
            q += 1;
        }
        above[i] = a;
        ready[i] = r;
    }
    Ok((0..n).map(|i| if ready[i] && above[i] { 1 } else if ready[i] && risk == safe { 1 } else if ready[i] { 2 } else { 0 }).collect())
}

pub const SLEEVE_RULES: [&str; 5] = ["dip_buy", "breakout", "rsi2", "rs_leader", "trend_hold"];

/// One sleeve rule (or combo) on one ticker, with its parameters ({**central, **overrides}).
pub fn rule(ctx: &Ctx, name: &str, ticker: &str, p: &Params) -> Result<Sig, String> {
    let n = ctx.panel.dates.len();
    let (pos, c) = ctx.own(ticker)?;
    let len = c.len();
    let (entry, exit): (Vec<bool>, Vec<bool>) = match name {
        "dip_buy" => {
            let (drop, look, tma, ema) = (pf(p, "drop", 0.04), pu(p, "lookback", 5), pu(p, "trend_ma", 200), pu(p, "exit_ma", 5));
            let trend = ma(&c, tma);
            let sh = shift(&c, look);
            let fell: Vec<bool> = (0..len).map(|i| c[i] / sh[i] - 1.0 <= -drop).collect();
            let up = gt(&c, &trend);
            ((0..len).map(|i| up[i] && fell[i]).collect(), gt(&c, &ma(&c, ema)))
        }
        "breakout" => {
            let (hd, tma, ema) = (pu(p, "high_days", 50), pu(p, "trend_ma", 200), pu(p, "exit_ma", 20));
            let trend = ma(&c, tma);
            let hi = rolling_max(&c, hd, hd);
            ((0..len).map(|i| c[i] >= hi[i] && c[i] > trend[i]).collect(), lt(&c, &ma(&c, ema)))
        }
        "rsi2" => {
            let (bb, rd, tma, ema) = (pf(p, "buy_below", 10.0), pu(p, "rsi_days", 2), pu(p, "trend_ma", 200), pu(p, "exit_ma", 5));
            let trend = ma(&c, tma);
            let r = rsi(&c, rd);
            ((0..len).map(|i| c[i] > trend[i] && r[i] < bb).collect(), gt(&c, &ma(&c, ema)))
        }
        "rs_leader" => {
            let (md, top, keep, fm, tm) = (pu(p, "mom_days", 126), pf(p, "top", 0.10), pf(p, "keep", 0.30), pu(p, "fast_ma", 50), pu(p, "trend_ma", 200));
            let fast = ma(&c, fm);
            let slow = ma(&c, tm);
            let rk = rank_own(ctx, ticker, &pos, md);
            (
                (0..len).map(|i| rk[i] >= 1.0 - top && c[i] > fast[i] && fast[i] > slow[i]).collect(),
                (0..len).map(|i| rk[i] < 1.0 - keep || c[i] < fast[i]).collect(),
            )
        }
        "trend_hold" => {
            let (sl, fa) = (pu(p, "slow", 200), pu(p, "fast", 50));
            let s_ma = ma(&c, sl);
            let f_ma = ma(&c, fa);
            ((0..len).map(|i| c[i] > s_ma[i] && f_ma[i] > s_ma[i]).collect(), lt(&c, &s_ma))
        }
        "combo" => combo(ctx, ticker, &pos, &c, p)?,
        _ => return Err(format!("unknown rule {name}")),
    };
    Ok(on(n, &pos, &entry, &exit))
}

fn combo(ctx: &Ctx, ticker: &str, pos: &[usize], c: &[f64], p: &Params) -> Result<(Vec<bool>, Vec<bool>), String> {
    let len = c.len();
    let tma = pu(p, "trend_ma", 200);
    let ok: Vec<bool> = if tma > 0 { gt(c, &ma(c, tma)) } else { vec![true; len] };
    let n = pu(p, "n", 50);
    let mom_days = pu(p, "mom_days", 126);
    let t: Vec<bool> = match ps(p, "trig", "high") {
        "high" => {
            let hi = rolling_max(c, n, n);
            (0..len).map(|i| c[i] >= hi[i]).collect()
        }
        "dip" => {
            let (drop, look) = (pf(p, "drop", 0.05), pu(p, "look", 5));
            let sh = shift(c, look);
            (0..len).map(|i| c[i] / sh[i] - 1.0 <= -drop).collect()
        }
        "rsi" => {
            let r = rsi(c, pu(p, "rsi_n", 2));
            let b = pf(p, "rsi_below", 10.0);
            r.iter().map(|&x| x < b).collect()
        }
        "rank" => {
            let top = pf(p, "top", 0.1);
            rank_own(ctx, ticker, pos, mom_days).iter().map(|&x| x >= 1.0 - top).collect()
        }
        "cross" => {
            let f = ma(c, pu(p, "fast", 50));
            let s = ma(c, pu(p, "slow", 200));
            let (fs, ss) = (shift(&f, 1), shift(&s, 1));
            (0..len).map(|i| f[i] > s[i] && fs[i] <= ss[i]).collect()
        }
        "near_high" => {
            let near = pf(p, "near", 0.03);
            let hi = rolling_max(c, 252, 252);
            (0..len).map(|i| c[i] >= (1.0 - near) * hi[i]).collect()
        }
        "squeeze" => {
            let sq = pu(p, "sq_days", 20);
            let hi = rolling_max(c, sq, sq);
            let lo = rolling_min(c, sq, sq);
            let rng: Vec<f64> = (0..len).map(|i| hi[i] / lo[i] - 1.0).collect();
            let qq = rolling_quantile(&rng, 252, 252, 0.2);
            let narrow: Vec<bool> = (0..len).map(|i| rng[i] <= qq[i]).collect();
            (0..len).map(|i| i > 0 && narrow[i - 1] && c[i] >= hi[i]).collect()
        }
        "pullback" => {
            let m = ma(c, pu(p, "pb_ma", 20));
            let (cs, ms) = (shift(c, 1), shift(&m, 1));
            let below: Vec<bool> = lt(c, &m);
            (0..len)
                .map(|i| {
                    let any = (i.saturating_sub(4)..=i).any(|k| below[k]);
                    c[i] > m[i] && cs[i] <= ms[i] && any
                })
                .collect()
        }
        x => return Err(format!("unknown trigger {x}")),
    };
    let em = ma(c, pu(p, "exit_ma", 20));
    let x: Vec<bool> = match ps(p, "exit", "below_ma") {
        "below_ma" => lt(c, &em),
        "above_ma" => gt(c, &em),
        "rank_out" => {
            let keep = pf(p, "keep", 0.3);
            let rk = rank_own(ctx, ticker, pos, mom_days);
            let m50 = ma(c, 50);
            (0..len).map(|i| rk[i] < 1.0 - keep || c[i] < m50[i]).collect()
        }
        x => return Err(format!("unknown exit {x}")),
    };
    Ok(((0..len).map(|i| ok[i] && t[i]).collect(), x))
}

/// An idea: (rule, central settings, neighbors, stop, max days), as in SLEEVE_IDEAS / LAB_IDEAS.
#[derive(Debug, Clone)]
pub struct Idea {
    pub rule: String,
    pub central: Params,
    pub neighbors: Vec<Params>,
    pub stop: f64,
    pub max_days: usize,
}

fn obj(v: Value) -> Params {
    v.as_object().cloned().unwrap_or_default()
}

/// SLEEVE_IDEAS, in the same order as src/signals.py.
pub fn sleeve_ideas() -> Vec<(String, Idea)> {
    let mk = |rule: &str, central: Value, nb: Value, stop: f64, max_days: usize| Idea {
        rule: rule.into(),
        central: obj(central),
        neighbors: nb.as_array().unwrap().iter().cloned().map(obj).collect(),
        stop,
        max_days,
    };
    vec![
        ("dip_buy".into(), mk("dip_buy", json!({"drop": 0.04, "lookback": 5, "exit_ma": 5}),
            json!([{"drop": 0.03}, {"drop": 0.05}, {"lookback": 3}, {"lookback": 7}]), 0.08, 10)),
        ("breakout".into(), mk("breakout", json!({"high_days": 50, "exit_ma": 20}),
            json!([{"high_days": 40}, {"high_days": 60}, {"exit_ma": 15}, {"exit_ma": 25}]), 0.10, 60)),
        ("rsi2".into(), mk("rsi2", json!({"buy_below": 10, "exit_ma": 5}),
            json!([{"buy_below": 5}, {"buy_below": 15}, {"exit_ma": 3}, {"exit_ma": 10}]), 0.08, 10)),
        ("rs_leader".into(), mk("rs_leader", json!({"mom_days": 126, "top": 0.10, "keep": 0.30}),
            json!([{"mom_days": 90}, {"mom_days": 180}, {"top": 0.15}, {"keep": 0.40}]), 0.12, 90)),
        ("trend_hold".into(), mk("trend_hold", json!({"slow": 200, "fast": 50}),
            json!([{"slow": 150}, {"slow": 250}, {"fast": 30}, {"fast": 100}]), 0.15, 250)),
    ]
}

/// LAB_IDEAS from config/lab_ideas.json (combo rules the lab found); empty when the file is missing or invalid.
pub fn lab_ideas(root: &Path) -> Vec<(String, Idea)> {
    let Ok(text) = std::fs::read_to_string(root.join("config").join("lab_ideas.json")) else { return vec![] };
    let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&text) else { return vec![] };
    m.into_iter()
        .filter_map(|(k, v)| {
            Some((k, Idea {
                rule: "combo".into(),
                central: obj(v.get("params")?.clone()),
                neighbors: v.get("neighbors")?.as_array()?.iter().cloned().map(obj).collect(),
                stop: v.get("stop")?.as_f64()?,
                max_days: v.get("max_days")?.as_f64()? as usize,
            }))
        })
        .collect()
}

/// IDEAS = {**SLEEVE_IDEAS, **LAB_IDEAS}
pub fn ideas(root: &Path) -> Vec<(String, Idea)> {
    let mut out = sleeve_ideas();
    for (k, v) in lab_ideas(root) {
        if let Some(e) = out.iter_mut().find(|(n, _)| *n == k) {
            e.1 = v;
        } else {
            out.push((k, v));
        }
    }
    out
}

pub fn merged(central: &Params, over: &Params) -> Params {
    let mut p = central.clone();
    for (k, v) in over {
        p.insert(k.clone(), v.clone());
    }
    p
}

/// The panel cut off after row `k` (df.loc[:cut]).
pub fn cut(panel: &Panel, k: usize) -> Panel {
    Panel {
        dates: panel.dates[..=k].to_vec(),
        keys: panel.keys.clone(),
        fields: panel.fields.iter().map(|(f, cols)| (f.clone(), cols.iter().map(|c| c[..=k].to_vec()).collect())).collect(),
    }
}

/// Days the guard checks when none are given: deterministic (splitmix64), distinct, sorted.
pub fn default_picks(n_dates: usize, n_checks: usize, seed: u64, min_history: usize) -> Vec<usize> {
    if n_dates < min_history + 2 {
        return vec![];
    }
    let pool = n_dates - 1 - min_history;
    let want = n_checks.min(pool);
    let mut x = seed;
    let mut out = std::collections::BTreeSet::new();
    while out.len() < want {
        x = x.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^= z >> 31;
        out.insert(min_history + (z % pool as u64) as usize);
    }
    out.into_iter().collect()
}

/// check_no_lookahead: recompute the signal on data cut off at each picked day; the cut-off day's signal must match
/// the full-history one. Err names the first day that changed.
pub fn check_no_lookahead<F>(f: F, panel: &Panel, picks: &[usize]) -> Result<(), String>
where
    F: Fn(&Panel) -> Result<Sig, String>,
{
    let full = f(panel)?;
    for &k in picks {
        let part = cut(panel, k);
        let a = f(&part)?;
        if a.entry[k] != full.entry[k] || a.exit[k] != full.exit[k] {
            return Err(format!("signal on {} changes when later data is removed", panel.dates[k]));
        }
    }
    Ok(())
}

/// The same guard for the core's trend switch.
pub fn check_no_lookahead_core(panel: &Panel, risk: &str, safe: &str, ma_days: usize, picks: &[usize]) -> Result<(), String> {
    let full = trend_switch(&Ctx::new(panel), risk, safe, ma_days)?;
    for &k in picks {
        let part = cut(panel, k);
        if trend_switch(&Ctx::new(&part), risk, safe, ma_days)?[k] != full[k] {
            return Err(format!("signal on {} changes when later data is removed", panel.dates[k]));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn panel(close: Vec<f64>) -> Panel {
        let d0 = chrono::NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
        let n = close.len();
        let dates = (0..n).map(|i| d0 + chrono::Duration::days(i as i64)).collect();
        let mut fields = std::collections::BTreeMap::new();
        for f in tradecore::bars::FIELDS {
            fields.insert(f.to_string(), vec![close.clone()]);
        }
        Panel { dates, keys: vec!["X".into()], fields }
    }

    #[test]
    fn guard_passes_real_rule_and_catches_peeking() {
        let close: Vec<f64> = (0..600).map(|i| 100.0 + ((i as f64) * 0.37).sin() * 10.0 + i as f64 * 0.05).collect();
        let p = panel(close);
        let picks = default_picks(p.dates.len(), 30, 7, 260);
        let ok = |pp: &Panel| rule(&Ctx::new(pp), "breakout", "X", &Params::new());
        assert!(check_no_lookahead(ok, &p, &picks).is_ok());
        // a planted cheat: entry when TOMORROW's close is higher
        let peek = |pp: &Panel| {
            let c = &pp.fields["close"][0];
            let n = c.len();
            let e: Vec<bool> = (0..n).map(|i| i + 1 < n && c[i + 1] > c[i]).collect();
            Ok(Sig { entry: e, exit: vec![false; n] })
        };
        assert!(check_no_lookahead(peek, &p, &picks).is_err());
    }

    #[test]
    fn pairwise_sum_small_and_large() {
        let a: Vec<f64> = (0..1000).map(|i| (i as f64).sqrt()).collect();
        let naive: f64 = a.iter().sum();
        assert!((np_sum(&a) - naive).abs() < 1e-9);
    }
}
