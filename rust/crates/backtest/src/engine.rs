//! src/backtest.py (run, _trades, metrics) and src/run_core.py (core study, run-once locked test): the weights
//! engine. Weights decided at close d-1 are held from open d to open d+1; costs = cost_per_side x turnover.
use crate::{jf, py_json};
use chrono::NaiveDate;
use serde_json::{json, Map, Value};
use signals::num::{np_sum, std as pd_std, NAN};
use signals::Ctx;
use std::path::Path;
use tradecore::bars::Panel;

#[derive(Debug, Clone)]
pub struct CoreTrade {
    pub asset: String,
    pub entry: NaiveDate,
    pub exit: NaiveDate,
    pub days: usize,
    pub ret: f64,
    pub closed: bool,
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub dates: Vec<NaiveDate>,
    pub equity: Vec<f64>,
    pub daily: Vec<f64>,
    pub trades: Vec<CoreTrade>,
    pub metrics: Map<String, Value>,
}

/// Row sum over a handful of columns as numpy reduces a row (sequential from the first element).
fn row_sum(v: &[f64]) -> f64 {
    match v.split_first() {
        None => 0.0,
        Some((a, rest)) => rest.iter().fold(*a, |s, x| s + x),
    }
}

/// backtest.run: `weights[j][i]` = weight of panel key j decided at the close of day i.
pub fn run(panel: &Panel, weights: &[Vec<f64>], cost: f64, start: Option<NaiveDate>, end: Option<NaiveDate>) -> Result<RunResult, String> {
    let opens = &panel.fields["open"];
    let k = panel.keys.len();
    let a = panel.dates.iter().position(|d| start.map_or(true, |s| *d >= s)).ok_or("window starts after the data")?;
    let b = panel.dates.iter().rposition(|d| end.map_or(true, |e| *d <= e)).ok_or("window ends before the data")?;
    if b <= a {
        return Err("window too short".into());
    }
    let n = b - a; // the last day of the window has no next open yet
    let held = |i: usize, j: usize| -> f64 { if i == a || i == 0 { 0.0 } else { weights[j][i - 1] } };
    let mut daily = Vec::with_capacity(n);
    let mut row = vec![0.0; k];
    for i in a..b {
        for j in 0..k {
            row[j] = if i == a { 0.0 } else { (held(i, j) - held(i - 1, j)).abs() };
        }
        let turnover = if i == a { 0.0 } else { row_sum(&row) };
        for j in 0..k {
            let f = opens[j][i + 1] / opens[j][i] - 1.0;
            row[j] = held(i, j) * if f.is_nan() { 0.0 } else { f };
        }
        daily.push(row_sum(&row) - turnover * cost);
    }
    let mut equity = Vec::with_capacity(n);
    let mut e = 1.0;
    for (q, d) in daily.iter().enumerate() {
        e = if q == 0 { 1.0 + d } else { e * (1.0 + d) };
        equity.push(e);
    }
    // _trades: a continuous run of days an asset is held
    let mut trades = vec![];
    for j in 0..k {
        let on: Vec<bool> = (a..b).map(|i| held(i, j) > 0.0).collect();
        let mut i = 0;
        while i < n {
            if !on[i] {
                i += 1;
                continue;
            }
            let mut q = i;
            while q + 1 < n && on[q + 1] {
                q += 1;
            }
            let entry_px = opens[j][a + i];
            let exit_idx = q + 1; // always < n + 1 rows of opens in the window
            let exit_px = opens[j][a + exit_idx];
            trades.push(CoreTrade { asset: panel.keys[j].clone(), entry: panel.dates[a + i], exit: panel.dates[a + exit_idx],
                                    days: q - i + 1, ret: exit_px / entry_px - 1.0 - 2.0 * cost, closed: true });
            i = q + 1;
        }
    }
    let dates = panel.dates[a..b].to_vec();
    let metrics = metrics(&dates, &equity, &daily, &trades);
    Ok(RunResult { dates, equity, daily, trades, metrics })
}

pub fn metrics(dates: &[NaiveDate], eq: &[f64], daily: &[f64], t: &[CoreTrade]) -> Map<String, Value> {
    let years = (((*dates.last().unwrap() - dates[0]).num_days() as f64) / 365.25).max(1e-9);
    let last = *eq.last().unwrap();
    let cagr = last.powf(1.0 / years) - 1.0;
    let (mut cm, mut dd) = (f64::NEG_INFINITY, f64::INFINITY);
    for &x in eq {
        cm = cm.max(x);
        dd = dd.min(x / cm - 1.0);
    }
    let rets: Vec<f64> = t.iter().map(|x| x.ret).collect();
    let pos: Vec<f64> = rets.iter().copied().filter(|&r| r > 0.0).collect();
    let neg: Vec<f64> = rets.iter().copied().filter(|&r| r <= 0.0).collect();
    let (wins, losses) = (np_sum(&pos), -np_sum(&neg));
    let vol = pd_std(daily) * 252f64.sqrt();
    let mean = np_sum(daily) / daily.len() as f64;
    let nt = t.len() as f64;
    let mut m = Map::new();
    m.insert("total_return".into(), jf(last - 1.0));
    m.insert("cagr".into(), jf(cagr));
    m.insert("max_drawdown".into(), jf(dd));
    m.insert("return_per_drawdown".into(), jf(if dd < 0.0 { cagr / dd.abs() } else { f64::INFINITY }));
    m.insert("sharpe".into(), jf(if vol > 0.0 { (mean * 252.0) / vol } else { NAN }));
    m.insert("trades".into(), json!(t.len()));
    m.insert("win_rate".into(), jf(if t.is_empty() { NAN } else { pos.len() as f64 / nt }));
    m.insert("avg_trade".into(), jf(if t.is_empty() { NAN } else { np_sum(&rets) / nt }));
    m.insert("profit_factor".into(), jf(if losses > 0.0 { wins / losses } else { f64::INFINITY }));
    m.insert("years".into(), jf(years));
    m
}

pub fn num(v: &Value) -> f64 {
    match v {
        Value::String(s) if s == "NaN" => NAN,
        Value::String(s) if s == "Infinity" => f64::INFINITY,
        Value::String(s) if s == "-Infinity" => f64::NEG_INFINITY,
        _ => v.as_f64().unwrap_or(NAN),
    }
}

/// Python format(x, ".{p}f") / format(x, ".{p}%")
pub fn py_fixed(x: f64, p: usize, pct: bool) -> String {
    let tail = if pct { "%" } else { "" };
    if x.is_nan() {
        return format!("nan{tail}");
    }
    if x.is_infinite() {
        return format!("{}inf{tail}", if x < 0.0 { "-" } else { "" });
    }
    let v = if pct { x * 100.0 } else { x };
    format!("{}{tail}", tradecore::pyfmt::fixed(v, p))
}

pub const CORE_COLS: [&str; 8] = ["total_return", "cagr", "max_drawdown", "return_per_drawdown", "sharpe", "trades", "win_rate", "profit_factor"];

/// run_core.fmt
pub fn fmt_core(m: &Map<String, Value>) -> Vec<String> {
    CORE_COLS
        .iter()
        .map(|k| match *k {
            "total_return" | "cagr" | "max_drawdown" | "win_rate" => py_fixed(num(&m[*k]), 1, true),
            "trades" => m[*k].to_string(),
            _ => py_fixed(num(&m[*k]), 2, false),
        })
        .collect()
}

/// DataFrame(object columns).to_string(): index left-justified; each column right-justified, values with a
/// leading space; one space between columns.
pub fn df_to_string(cols: &[&str], rows: &[(String, Vec<String>)]) -> String {
    let iw = rows.iter().map(|r| r.0.chars().count()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..cols.len())
        .map(|c| rows.iter().map(|r| r.1[c].chars().count() + 1).max().unwrap_or(0).max(cols[c].chars().count()))
        .collect();
    let mut out = format!("{:iw$}", "");
    for (c, h) in cols.iter().enumerate() {
        out += &format!(" {:>w$}", h, w = widths[c]);
    }
    for (name, vals) in rows {
        out += &format!("\n{:<iw$}", name);
        for (c, v) in vals.iter().enumerate() {
            out += &format!(" {:>w$}", v, w = widths[c]);
        }
    }
    out
}

/// DataFrame.to_csv() of the same table (unnamed index).
pub fn df_to_csv(cols: &[&str], rows: &[(String, Vec<String>)]) -> String {
    let q = |s: &str| if s.contains(',') || s.contains('"') || s.contains('\n') { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() };
    let mut out = format!(",{}\n", cols.join(","));
    for (name, vals) in rows {
        out += &format!("{},{}\n", q(name), vals.iter().map(|v| q(v)).collect::<Vec<_>>().join(","));
    }
    out
}

fn sdate(s: &Value, k: &str) -> Result<NaiveDate, String> {
    crate::date(s["windows"][k].as_str().ok_or(format!("windows.{k}"))?)
}

/// run_core.study: every MA neighbor (look-ahead guarded) + buy & hold of each asset, on the inner-joined raw panel.
/// Returns the rows (name, formatted values) and the raw metrics per row.
pub fn core_study(root: &Path, s: &Value, start: NaiveDate, end: Option<NaiveDate>) -> Result<(Vec<(String, Vec<String>)>, Vec<Map<String, Value>>), String> {
    let c = &s["core"];
    let risk = c["risk_asset"].as_str().ok_or("core.risk_asset")?;
    let safe = c["safe_asset"].as_str().ok_or("core.safe_asset")?;
    let chosen = c["ma_days"].as_u64().ok_or("core.ma_days")? as usize;
    let mut keys: Vec<String> = vec![];
    for k in [risk, safe, "CSPX"] {
        if !keys.iter().any(|x| x == k) {
            keys.push(k.to_string());
        }
    }
    let panel = tradecore::bars::load_panel(root, &keys, false, "raw")?;
    let cost = s["costs"]["cost_per_side"].as_f64().ok_or("cost")?;
    let n = panel.dates.len();
    let (mut rows, mut raw) = (vec![], vec![]);
    for ma in c["neighbors"].as_array().ok_or("core.neighbors")?.iter().filter_map(Value::as_u64) {
        let ma = ma as usize;
        signals::check_no_lookahead_core(&panel, risk, safe, ma, &signals::default_picks(n, 30, 7, 260))?;
        let t = signals::trend_switch(&Ctx::new(&panel), risk, safe, ma)?;
        let w: Vec<Vec<f64>> = panel.keys.iter().map(|k| {
            t.iter().map(|&x| if (x == 1 && k == risk) || (x == 2 && k == safe) { 1.0 } else { 0.0 }).collect()
        }).collect();
        let r = run(&panel, &w, cost, Some(start), end)?;
        let name = format!("trend {risk}/{safe} MA{ma}{}", if ma == chosen { "  <- chosen" } else { "" });
        rows.push((name, fmt_core(&r.metrics)));
        raw.push(r.metrics);
    }
    for asset in &keys {
        let w: Vec<Vec<f64>> = panel.keys.iter().map(|k| vec![if k == asset { 1.0 } else { 0.0 }; n]).collect();
        let r = run(&panel, &w, cost, Some(start), end)?;
        rows.push((format!("buy & hold {asset}"), fmt_core(&r.metrics)));
        raw.push(r.metrics);
    }
    Ok((rows, raw))
}

/// run_core --lock: the core's run-once locked test, written to `<out>/lock/core_trend_MA<ma>.json`.
/// Refuses to repeat (returns the stored table) unless `force`.
pub fn core_lock(root: &Path, s: &Value, out: &Path, now: &str, force: bool) -> Result<(bool, String), String> {
    let ma = s["core"]["ma_days"].as_u64().ok_or("core.ma_days")?;
    let f = out.join("lock").join(format!("core_trend_MA{ma}.json"));
    if f.exists() && !force {
        let old: Value = serde_json::from_str(&std::fs::read_to_string(&f).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        return Ok((false, old["table"].as_str().unwrap_or("").to_string()));
    }
    let (rows, _) = core_study(root, s, sdate(s, "lock_start")?, None)?;
    let chosen: Vec<(String, Vec<String>)> = rows.into_iter().filter(|r| r.0.contains("chosen") || r.0.contains("buy & hold")).collect();
    let table = df_to_string(&CORE_COLS, &chosen);
    std::fs::create_dir_all(out.join("lock")).map_err(|e| e.to_string())?;
    std::fs::write(&f, py_json(&json!({"run_at": now, "table": table}), true)).map_err(|e| e.to_string())?;
    Ok((true, table))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_formats() {
        assert_eq!(py_fixed(0.1234, 1, true), "12.3%");
        assert_eq!(py_fixed(f64::NAN, 1, true), "nan%");
        assert_eq!(py_fixed(f64::INFINITY, 2, false), "inf");
        assert_eq!(py_fixed(-0.0004, 1, true), "-0.0%");
    }

    #[test]
    fn to_string_like_pandas() {
        let rows = vec![("trend CNDX/IGLN MA200  <- chosen".to_string(), vec!["12.3%".into(), "-1.0%".into(), "5".into(), "0.55".into()]),
                        ("buy & hold X".to_string(), vec!["1.0%".into(), "100.0%".into(), "12".into(), "nan".into()])];
        let want = "                                 total_return    cagr trades sharpe\ntrend CNDX/IGLN MA200  <- chosen        12.3%   -1.0%      5   0.55\nbuy & hold X                             1.0%  100.0%     12    nan";
        assert_eq!(df_to_string(&["total_return", "cagr", "trades", "sharpe"], &rows), want);
    }
}
