//! src/readiness.py: the paper vs backtest scorecard ("Ready for real money?").
use crate::{csv_rows, f, fsum, load_json, num, obj, pct, pct_plus, py_str, py_sum, tail, truthy, Ctx, PyNum};
use bots::common;
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Value};

/// readiness.expected_metrics
pub fn expected_metrics(ctx: &Ctx) -> Result<Value, String> {
    let p = ctx.res("portfolio/summary.json");
    if p.exists() {
        let m = load_json(&p)?["live"]["full 2015+"].clone();
        return Ok(json!({"cagr": m["cagr"], "max_drawdown": m["max_drawdown"], "source": "live mix, 2015 -> today, realistic fills"}));
    }
    Ok(json!({"cagr": 0.0, "max_drawdown": -1.0, "source": "no whole-account backtest yet (python -m src.portfolio)"}))
}

/// readiness._pf on sales: wins / losses (None: no losses and no wins; inf: no losses).
fn pf(rows: &[Value]) -> Result<Option<f64>, String> {
    let mut win = vec![];
    let mut loss = vec![];
    for r in rows {
        let s = r["pnl_usd"].as_str().unwrap_or("");
        let x = crate::status::py_float_str(if s.is_empty() { "0" } else { s }).ok_or(format!("ValueError: '{s}'"))?;
        if x > 0.0 {
            win.push(x);
        } else if x < 0.0 {
            loss.push(x);
        }
    }
    let w = if win.is_empty() { PyNum::Int(0) } else { PyNum::Float(fsum(&win)) };
    let l = if loss.is_empty() { 0.0 } else { -fsum(&loss) };
    Ok(if l > 0.0 {
        Some(w.as_f64() / l)
    } else if w.as_f64() == 0.0 {
        None
    } else {
        Some(f64::INFINITY)
    })
}

fn check(name: String, ok: Value, value: String, target: String, progress: f64, note: String) -> Value {
    // max(0.0, min(1.0, x)) as Python picks: the first argument unless the second is strictly better (NaN -> 1.0)
    let m = if progress < 1.0 { progress } else { 1.0 };
    let p = if m > 0.0 { m } else { 0.0 };
    obj(vec![("name", json!(name)), ("ok", ok), ("value", json!(value)), ("target", json!(target)), ("progress", f(p)), ("note", json!(note))])
}

fn opt_bool(b: Option<bool>) -> Value {
    b.map(Value::Bool).unwrap_or(Value::Null)
}

/// readiness.readiness
pub fn readiness(ctx: &Ctx, s: &Value, runs: &[Value], now: &chrono::DateTime<chrono::FixedOffset>) -> Result<Value, String> {
    let g = &s["readiness"];
    let start = common::s(&s["project"], "paper_start").to_string();
    let today = common::today(now);
    let at = |r: &Value| r.get("at").and_then(Value::as_str).unwrap_or("").to_string();
    let real: Vec<&Value> = runs.iter().filter(|r| !truthy(r.get("dry_run").unwrap_or(&Value::Null)) && at(r).get(..10).unwrap_or(&at(r)) >= start.as_str()).collect();
    let evening: Vec<&Value> = real.iter().copied().filter(|r| r["cmd"] == "evening" || r["cmd"] == "us-evening").collect();
    // pd.bdate_range(start, today): every weekday
    let mut days: Vec<String> = vec![];
    let (sd, td) = (NaiveDate::parse_from_str(&start, "%Y-%m-%d").map_err(|e| e.to_string())?,
                    NaiveDate::parse_from_str(&today, "%Y-%m-%d").map_err(|e| e.to_string())?);
    let mut d = sd;
    while d <= td {
        if d.weekday().num_days_from_monday() < 5 {
            days.push(d.format("%Y-%m-%d").to_string());
        }
        d += chrono::Duration::days(1);
    }
    if common::hm(now).as_str() < "23:30" {
        days.retain(|x| *x != today);
    }
    let alerts: Vec<String> = tail(&ctx.logs("alerts.log"), 2000).into_iter().filter(|a| a.chars().take(10).collect::<String>() >= start).collect();
    let mismatch: Vec<&String> = alerts.iter().filter(|a| a.contains("Positions") || a.contains("differ")).collect();
    let day_of = |r: &Value| at(r).chars().take(10).collect::<String>();
    let mut probs: Vec<(String, Vec<String>)> = vec![];
    for dd in &days {
        let done: Vec<String> = evening.iter().filter(|r| day_of(r) == *dd && !truthy(r.get("stopped").unwrap_or(&Value::Null)))
            .map(|r| common::s(r, "cmd").to_string()).collect();
        let miss: Vec<&str> = ["evening", "us-evening"].into_iter().filter(|c| !done.iter().any(|x| x == c)).collect();
        let stopped: Vec<String> = evening.iter().filter(|r| day_of(r) == *dd && truthy(r.get("stopped").unwrap_or(&Value::Null)))
            .map(|r| py_str(&r["stopped"])).collect();
        if !miss.is_empty() || !stopped.is_empty() || mismatch.iter().any(|a| a.chars().take(10).collect::<String>() == *dd) {
            let mut p = vec![];
            if !miss.is_empty() {
                p.push(format!("missed {}", miss.join(", ")));
            }
            for x in stopped {
                p.push(format!("stopped: {}", x.chars().take(80).collect::<String>()));
            }
            probs.push((dd.clone(), p));
        }
    }
    let clean = common::inum(&g["clean_days"]) as usize;
    let window: Vec<&String> = days[days.len().saturating_sub(clean)..].iter().collect();
    let bad_window: Vec<&&String> = window.iter().filter(|d| probs.iter().any(|(x, _)| x == **d)).collect();

    let eq: Vec<(String, Value)> = evening.iter().filter(|r| truthy(r.get("equity").unwrap_or(&Value::Null)))
        .map(|r| (day_of(r), r["equity"].clone())).collect();
    let bt = expected_metrics(ctx)?;
    let cagr = num(&bt["cagr"]);
    let bt_mdd = num(&bt["max_drawdown"]);
    let n = days.len();
    let paper_ret = if eq.len() >= 2 { Some(num(&eq[eq.len() - 1].1) / num(&eq[0].1) - 1.0) } else { None };
    let expected = if n > 0 { (1.0 + cagr).powf(n as f64 / 252.0) - 1.0 } else { 0.0 };
    let (mut peak, mut mdd) = (-1e18f64, 0.0f64);
    for (_, v) in &eq {
        let v = num(v);
        peak = peak.max(v);
        mdd = mdd.min(v / peak - 1.0);
    }

    let trades: Vec<Value> = csv_rows(&ctx.logs("trades.csv"), None).into_iter()
        .filter(|t| t.get("exit_date").and_then(Value::as_str).unwrap_or("") >= start.as_str()
                && !matches!(t.get("pnl_usd"), None | Some(Value::Null)) && t["pnl_usd"] != "").collect();
    let min_rule = common::inum(&g["min_trades_per_rule"]) as usize;
    let mut rules = vec![];
    let mut rule_ok: Vec<Option<bool>> = vec![];
    let mut rule_trades: Vec<usize> = vec![];
    for (k, b) in tradecore::config::books(s) {
        if !truthy(&b["trade"]) {
            continue;
        }
        let mine: Vec<Value> = trades.iter().filter(|t| t.get("book").and_then(Value::as_str) == Some(k.as_str())).cloned().collect();
        let lock_pf = bots::retire::results_for(&ctx.root, &k, &b).get("lock").cloned().unwrap_or(Value::Null);
        let p = if mine.is_empty() { None } else { pf(&mine)? };
        let pnls: Vec<f64> = mine.iter().map(|t| crate::status::py_float_str(t["pnl_usd"].as_str().unwrap_or("")).unwrap_or(f64::NAN)).collect();
        let wins = pnls.iter().filter(|x| **x > 0.0).count();
        let ok = if mine.len() < min_rule { None } else { Some(p.is_some_and(|x| x >= 1.0)) };
        rules.push(json!({"book": k, "name": b["name"], "trades": mine.len(),
                          "win_rate": if mine.is_empty() { Value::Null } else { f(wins as f64 / mine.len() as f64) },
                          "pf": match p { None => Value::Null, Some(x) if x.is_infinite() => Value::Null, Some(x) => f(bots::pyjson::round(x, 2)) },
                          "all_wins": p.is_some_and(|x| x == f64::INFINITY),
                          "pnl": if pnls.is_empty() { json!(0) } else { f(bots::pyjson::round(fsum(&pnls), 2)) },
                          "lock_pf": lock_pf, "ok": opt_bool(ok)}));
        rule_ok.push(ok);
        rule_trades.push(mine.len());
    }

    let min_days = common::inum(&g["min_days"]) as usize;
    let enough = n >= min_days;
    let paper_ann = match paper_ret {
        Some(r) if n > 0 => Some((1.0 + r).powf(252.0 / n as f64) - 1.0),
        _ => None,
    };
    let mrs = num(&g["min_return_share"]);
    let min_trades = common::inum(&g["min_trades"]) as usize;
    let note_probs: Vec<String> = probs[probs.len().saturating_sub(3)..].iter().map(|(d, p)| format!("{d}: {}", p.join(", "))).collect();
    let progress_rules = py_sum(&rule_trades.iter().map(|&t| {
        let x = t as f64 / min_rule as f64;
        if x < 1.0 { PyNum::Float(x) } else { PyNum::Int(1) }
    }).collect::<Vec<_>>()).as_f64() / rules.len().max(1) as f64;
    let checks = vec![
        check("Paper trading days".into(), json!(enough), format!("{n} trading days"), format!("{min_days}+"), n as f64 / min_days as f64,
              format!("since {start}, when the tested sizing began")),
        check(format!("No missed or stopped runs (last {clean} trading days)"),
              if window.len() < clean { Value::Null } else { json!(bad_window.is_empty()) },
              format!("{} problem day(s) of {}", bad_window.len(), window.len()), "0".into(),
              (window.len() as f64 - bad_window.len() as f64) / clean as f64, note_probs.join("; ")),
        check("IBKR always matched the books".into(), if n > 0 { json!(mismatch.is_empty()) } else { Value::Null },
              format!("{} mismatch alert(s)", mismatch.len()), "0".into(), if mismatch.is_empty() { 1.0 } else { 0.0 }, String::new()),
        check("Enough closed trades to judge".into(), json!(trades.len() >= min_trades), format!("{} sale(s)", trades.len()),
              format!("{min_trades}+"), trades.len() as f64 / min_trades as f64, String::new()),
        check("Paper return keeps up with the backtest".into(),
              match paper_ann { Some(a) if enough => json!(a >= mrs * cagr), _ => Value::Null },
              match paper_ret { None => "–".into(), Some(r) => format!("{} paper vs {} expected", pct_plus(r, 1), pct_plus(expected, 1)) },
              format!("at least {} of the backtest's {}/yr", pct(mrs, 0), pct(cagr, 1)),
              match paper_ann { Some(a) if cagr > 0.0 => a / (mrs * cagr), _ => 0.0 },
              "judged after the minimum number of days".into()),
        check("Worst drop no deeper than the backtest's".into(), if enough { json!(mdd >= bt_mdd) } else { Value::Null },
              format!("{} so far", pct(mdd, 1)), format!("not below {}", pct(bt_mdd, 1)), if mdd >= bt_mdd { 1.0 } else { 0.0 }, String::new()),
        check("Every traded rule profitable on paper".into(),
              if rule_ok.iter().any(|o| o.is_none()) { Value::Null } else { json!(rule_ok.iter().all(|o| *o == Some(true))) },
              format!("{} of {} rules", rule_ok.iter().filter(|o| **o == Some(true)).count(), rules.len()),
              format!("profit factor ≥ 1 after {min_rule} trades each"), progress_rules, String::new()),
    ];
    let passed = checks.iter().filter(|c| c["ok"] == true).count();
    let total = checks.len();
    Ok(json!({"start": start, "days": n, "ready": passed == total, "expected_from": bt.get("source").cloned().unwrap_or(Value::Null),
              "checks": checks, "rules": rules, "equity": eq.iter().map(|(d, v)| json!([d, v])).collect::<Vec<_>>(),
              "expected_cagr": bt["cagr"], "paper_return": paper_ret.map(f).unwrap_or(Value::Null), "expected_return": f(expected),
              "passed": passed, "total": total}))
}
