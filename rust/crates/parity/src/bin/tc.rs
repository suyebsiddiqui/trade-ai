//! tc: inspection tool for the parity tests.
//!   tc settings <project-dir>                          merged settings as JSON (keys sorted)
//!   tc panel <project-dir> <folder> <outer|inner> K1,K2,...   the panel as JSON {dates, keys, close, open}
//!   tc signals <project-dir> <folder> K1,K2,... <specs.json>   specs = [{"rule", "params", "tickers"?}]:
//!        per spec, per ticker: entry and exit as strings of 0/1 over the outer-joined calendar
//!   tc core <project-dir> <folder> <outer|inner> K1,K2,... <risk> <safe> <ma>  trend_switch target per day ("" / risk / safe)
//!   tc guard <project-dir> <folder> K1,K2,... <rule> <params-json> <ticker> <picks: i,j,...|default>
//!        look-ahead guard: {"ok": bool, "error": ...}
//!   tc trades <project-dir> <folder> K1,K2,... <idea> <overrides-json> <cost>   simulate per ticker (basket order, unsorted)
//!   tc funnel <project-dir> <basket>                      training funnel {"rows", "per_ticker"}
//!   tc lock <project-dir> <basket> <out-dir> <now> [ideas,comma|-] [--force]   run-once locked test into <out-dir>/lock/
//!   tc history-gate <project-dir> <idea> <basket>         history verdict (data/long)
//!   tc core-run <project-dir> <ma|hold:ASSET> <start|-> <end|->   backtest.run of one core variant (equity, trades, metrics)
//!   tc core-study <project-dir> <start> <end|->           run_core.study table {"rows", "raw", "string", "csv"}
//!   tc core-lock <project-dir> <out-dir> <now> [--force]  run_core --lock into <out-dir>/lock/ (never results/)
//!   tc account <project-dir> <start|-> <end|-> <core_weight|-> <slots|-> <pick>   account.simulate, ETF sleeve (data/raw)
//!   tc core-test <project-dir>                            history.core_test (data/long)
//!   tc portfolio <project-dir> <start|-> <end|-> <core_weight|-> <realistic 0|1>  portfolio.simulate of the live mix
//!   tc decide <root> <input.json>   input {"folder", "keys", "settings", "cases": [{state, equity, prev_equity, paused,
//!        day, run, fx}]}: per case {"plan", "problems"} (decide + risk_check); prices from <root>/data/<folder>/
//!   tc tick <root> <now: YYYY-MM-DDTHH:MM:SS+HH:MM> <status.json|-> <last_tick|->   scheduler decisions:
//!        {"due", "missed", "market_open", "acts_now", "downtime"}
//!   tc retire <root>                                       every book's stored results + verdict, and the dry-run lines
//!   tc portfolio-run <project-dir> [core_weight|-] [realistic 0|1]   portfolio.run: metrics per period + by book
use serde_json::{json, Value};
use std::path::PathBuf;

fn sorted(v: Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<_> = m.into_iter().collect();
            keys.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(keys.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        Value::Array(a) => Value::Array(a.into_iter().map(sorted).collect()),
        x => x,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let out = match args.get(1).map(String::as_str) {
        Some("settings") => tradecore::config::load_settings(&PathBuf::from(&args[2])).map(sorted).map_err(|e| e.to_string()),
        Some("panel") => {
            let keys: Vec<String> = args[5].split(',').map(String::from).collect();
            tradecore::bars::load_panel(&PathBuf::from(&args[2]), &keys, args[4] == "outer", &args[3]).map(|p| {
                let f = |name: &str| -> Value {
                    json!(p.fields[name].iter().map(|c| c.iter().map(|x| if x.is_nan() { Value::Null } else { json!(x) }).collect::<Vec<_>>()).collect::<Vec<_>>())
                };
                json!({"dates": p.dates.iter().map(|d| d.to_string()).collect::<Vec<_>>(), "keys": p.keys,
                       "close": f("close"), "open": f("open")})
            })
        }
        Some("signals") => signals_cmd(&args),
        Some("account") => account_cmd(&args),
        Some("decide") => decide_cmd(&args),
        Some("bot-sim") => bot_sim_cmd(&args),
        Some("bot-call") => bot_call_cmd(&args),
        Some("watchlist") => watchlist_cmd(&args),
        Some("tick") => tick_cmd(&args),
        Some("retire") => retire_cmd(&args),
        Some("core-test") => {
            let root = PathBuf::from(&args[2]);
            tradecore::config::load_settings(&root).map_err(|e| e.to_string()).and_then(|s| backtest::account::core_test(&root, &s))
        }
        Some("portfolio") => portfolio_cmd(&args),
        Some("portfolio-run") => portfolio_run_cmd(&args),
        Some("core-run") => core_run_cmd(&args),
        Some("core-study") => core_study_cmd(&args),
        Some("core-lock") => core_lock_cmd(&args),
        Some("core") => core_cmd(&args),
        Some("guard") => guard_cmd(&args),
        Some("trades") => trades_cmd(&args),
        Some("funnel") => funnel_cmd(&args),
        Some("lock") => lock_cmd(&args),
        Some("ibkr") => ibkr_cmd(&args),
        Some("history-gate") => tradecore::config::load_settings(&PathBuf::from(&args[2]))
            .map_err(|e| e.to_string())
            .and_then(|s| backtest::gate(&PathBuf::from(&args[2]), &s, &args[3], &args[4])),
        _ => Err("usage: tc settings <dir> | tc panel <dir> <folder> <outer|inner> K1,K2".to_string()),
    };
    match out {
        Ok(v) => println!("{}", backtest::py_json(&v, false)),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

fn keys(a: &str) -> Vec<String> {
    a.split(',').filter(|s| !s.is_empty()).map(String::from).collect()
}

fn bits(v: &[bool]) -> String {
    v.iter().map(|&b| if b { '1' } else { '0' }).collect()
}

fn outer(args: &[String]) -> Result<tradecore::bars::Panel, String> {
    tradecore::bars::load_panel(&PathBuf::from(&args[2]), &keys(&args[4]), true, &args[3])
}

fn signals_cmd(args: &[String]) -> Result<Value, String> {
    let panel = outer(args)?;
    let specs: Value = serde_json::from_str(&std::fs::read_to_string(&args[5]).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let ctx = signals::Ctx::new(&panel);
    let mut out = vec![];
    for sp in specs.as_array().ok_or("specs must be a list")? {
        let rule = sp["rule"].as_str().ok_or("rule")?;
        let params = sp["params"].as_object().cloned().unwrap_or_default();
        let tks: Vec<String> = match sp.get("tickers").and_then(Value::as_array) {
            Some(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
            None => panel.keys.clone(),
        };
        let mut m = serde_json::Map::new();
        for t in &tks {
            let sg = signals::rule(&ctx, rule, t, &params)?;
            m.insert(t.clone(), json!([bits(&sg.entry), bits(&sg.exit)]));
        }
        out.push(Value::Object(m));
    }
    Ok(json!({"dates": panel.dates.iter().map(|d| d.to_string()).collect::<Vec<_>>(), "out": out}))
}

fn core_cmd(args: &[String]) -> Result<Value, String> {
    let panel = tradecore::bars::load_panel(&PathBuf::from(&args[2]), &keys(&args[5]), args[4] == "outer", &args[3])?;
    let (risk, safe) = (&args[6], &args[7]);
    let ma: usize = args[8].parse().map_err(|_| "ma")?;
    let t = signals::trend_switch(&signals::Ctx::new(&panel), risk, safe, ma)?;
    let names: Vec<&str> = t.iter().map(|&x| match x { 1 => risk.as_str(), 2 => safe.as_str(), _ => "" }).collect();
    Ok(json!({"dates": panel.dates.iter().map(|d| d.to_string()).collect::<Vec<_>>(), "target": names}))
}

fn guard_cmd(args: &[String]) -> Result<Value, String> {
    let panel = outer(args)?;
    let rule = args[5].clone();
    let params = serde_json::from_str::<Value>(&args[6]).map_err(|e| e.to_string())?.as_object().cloned().unwrap_or_default();
    let ticker = args[7].clone();
    let picks: Vec<usize> = if args[8] == "default" {
        signals::default_picks(panel.dates.len(), 30, 7, 260)
    } else {
        args[8].split(',').filter_map(|x| x.parse().ok()).collect()
    };
    let r = signals::check_no_lookahead(|p| signals::rule(&signals::Ctx::new(p), &rule, &ticker, &params), &panel, &picks);
    Ok(json!({"ok": r.is_ok(), "error": r.err(), "picks": picks}))
}

fn idea_of(root: &PathBuf, name: &str) -> Result<signals::Idea, String> {
    signals::ideas(root).into_iter().find(|(k, _)| k == name).map(|x| x.1).ok_or(format!("unknown idea {name}"))
}

fn trades_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let panel = outer(args)?;
    let idea = idea_of(&root, &args[5])?;
    let over = serde_json::from_str::<Value>(&args[6]).map_err(|e| e.to_string())?.as_object().cloned().unwrap_or_default();
    let cost: f64 = args[7].parse().map_err(|_| "cost")?;
    let ctx = signals::Ctx::new(&panel);
    let mut out = vec![];
    for t in &panel.keys {
        out.extend(backtest::trades_for(&ctx, &idea, t, &over, cost, false)?.iter().map(|x| x.to_json()));
    }
    Ok(json!(out))
}

fn basket_panel(root: &PathBuf, s: &Value, basket: &str) -> Result<(Vec<String>, tradecore::bars::Panel, &'static str), String> {
    let (_, sfx, folder) = backtest::basket(basket).ok_or(format!("unknown basket {basket}"))?;
    let tks = backtest::basket_tickers(s, basket)?;
    let panel = tradecore::bars::load_panel(root, &tks, true, folder)?;
    Ok((tks, panel, sfx))
}

fn funnel_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    let (tks, panel, _) = basket_panel(&root, &s, &args[3])?;
    let (rows, per) = backtest::funnel(&s, &panel, &tks)?;
    Ok(json!({"rows": rows, "per_ticker": per}))
}

/// The parity tool never writes into the real results/ folder (house rule 6: locked tests run once).
fn not_results(root: &PathBuf, out: &PathBuf) -> Result<(), String> {
    let real = root.join("results");
    let norm = |p: &PathBuf| std::path::absolute(p).map(|x| x.to_string_lossy().to_lowercase().replace('/', "\\")).unwrap_or_default();
    let canon_in = out.canonicalize().ok().zip(real.canonicalize().ok()).map_or(false, |(a, b)| a.starts_with(&b));
    if canon_in || norm(out).starts_with(&norm(&real)) {
        return Err("tc never writes into the real results/ folder (house rule 6)".into());
    }
    Ok(())
}

fn opt_date(a: &str) -> Result<Option<chrono::NaiveDate>, String> {
    if a == "-" { Ok(None) } else { backtest::date(a).map(Some) }
}

fn core_run_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    let c = &s["core"];
    let (risk, safe) = (c["risk_asset"].as_str().unwrap_or(""), c["safe_asset"].as_str().unwrap_or(""));
    let mut ks: Vec<String> = vec![];
    for k in [risk, safe, "CSPX"] {
        if !ks.iter().any(|x| x == k) { ks.push(k.into()); }
    }
    let panel = tradecore::bars::load_panel(&root, &ks, false, "raw")?;
    let n = panel.dates.len();
    let w: Vec<Vec<f64>> = if let Some(asset) = args[3].strip_prefix("hold:") {
        panel.keys.iter().map(|k| vec![if k == asset { 1.0 } else { 0.0 }; n]).collect()
    } else {
        let t = signals::trend_switch(&signals::Ctx::new(&panel), risk, safe, args[3].parse().map_err(|_| "ma")?)?;
        panel.keys.iter().map(|k| t.iter().map(|&x| if (x == 1 && k == risk) || (x == 2 && k == safe) { 1.0 } else { 0.0 }).collect()).collect()
    };
    let cost = s["costs"]["cost_per_side"].as_f64().ok_or("cost")?;
    let r = backtest::engine::run(&panel, &w, cost, opt_date(&args[4])?, opt_date(&args[5])?)?;
    Ok(json!({"dates": r.dates.iter().map(|d| d.to_string()).collect::<Vec<_>>(), "equity": r.equity, "daily": r.daily,
              "trades": r.trades.iter().map(|t| json!({"asset": t.asset, "entry": t.entry.to_string(), "exit": t.exit.to_string(),
                                                         "days": t.days, "ret": t.ret, "closed": t.closed})).collect::<Vec<_>>(),
              "metrics": r.metrics}))
}

fn core_study_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    let (rows, raw) = backtest::engine::core_study(&root, &s, backtest::date(&args[3])?, opt_date(&args[4])?)?;
    let cols = backtest::engine::CORE_COLS;
    Ok(json!({"rows": rows.iter().map(|r| json!([r.0, r.1])).collect::<Vec<_>>(), "raw": raw,
              "string": backtest::engine::df_to_string(&cols, &rows), "csv": backtest::engine::df_to_csv(&cols, &rows)}))
}

fn core_lock_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let out = PathBuf::from(&args[3]);
    not_results(&root, &out)?;
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    let (ran, table) = backtest::engine::core_lock(&root, &s, &out, &args[4], args.iter().any(|a| a == "--force"))?;
    Ok(json!({"ran": ran, "table": table}))
}

fn lock_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    let (tks, panel, sfx) = basket_panel(&root, &s, &args[3])?;
    let out = PathBuf::from(&args[4]);
    not_results(&root, &out)?;
    let surv_text = std::fs::read_to_string(root.join("results").join(format!("sleeves{sfx}_survivors.json"))).map_err(|e| e.to_string())?;
    let surv: Vec<String> = serde_json::from_str(&surv_text).map_err(|e| e.to_string())?;
    let want: Vec<String> = args.get(6).filter(|x| *x != "-" && *x != "--force").map(|x| keys(x)).unwrap_or_default();
    let force = args.iter().any(|a| a == "--force");
    let (msg, rows) = backtest::locked_test(&root, &s, &panel, &tks, sfx, &surv, &want, force, &out, &args[5])?;
    Ok(json!({"message": msg, "rows": rows}))
}

fn opt_f(a: Option<&String>) -> Result<Option<f64>, String> {
    match a.map(String::as_str) {
        None | Some("-") => Ok(None),
        Some(x) => x.parse().map(Some).map_err(|_| format!("bad number {x}")),
    }
}

fn account_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    // account.load_account_panel(s, "etf"): core + CSPX + the ETF candidates, data/raw, outer join
    let mut ks: Vec<String> = vec![];
    let c = &s["core"];
    let cands: Vec<String> = s["sleeves"]["candidates"].as_array().ok_or("candidates")?.iter().filter_map(|x| x.as_str().map(String::from)).collect();
    for k in [vec![c["risk_asset"].as_str().unwrap_or("").to_string(), c["safe_asset"].as_str().unwrap_or("").to_string(), "CSPX".into()], cands].concat() {
        if !ks.contains(&k) { ks.push(k); }
    }
    let panel = tradecore::bars::load_panel(&root, &ks, true, "raw")?;
    let pre = backtest::account::precompute(&root, &panel, &s, "breakout", None)?;
    let slots = match args[6].as_str() { "-" => None, x => Some(x.parse().map_err(|_| "slots")?) };
    let r = backtest::account::simulate(&panel, &s, opt_date(&args[3])?, opt_date(&args[4])?, opt_f(args.get(5))?, slots, None, &args[7], &pre)?;
    Ok(json!({"dates": r.dates.iter().map(|d| d.to_string()).collect::<Vec<_>>(), "equity": r.equity, "gross": r.gross,
              "slots_used": r.slots_used,
              "trades": r.trades.iter().map(|t| json!({"ticker": t.ticker, "entry": t.entry.to_string(), "exit": t.exit.to_string(),
                                                         "days": t.days, "ret": t.ret, "why": t.why})).collect::<Vec<_>>(),
              "metrics": r.metrics}))
}

fn portfolio_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    let books = backtest::portfolio::live_books(&s);
    let panel = backtest::portfolio::load(&root, &s, &books)?;
    let pre = backtest::portfolio::precompute(&root, &panel, &s, &books)?;
    let usd = backtest::portfolio::to_usd(&root, &panel, &s)?;
    let r = backtest::portfolio::simulate(&usd, &s, &pre, opt_date(&args[3])?, opt_date(&args[4])?, opt_f(args.get(5))?, args[6] == "1")?;
    Ok(json!({"dates": r.dates.iter().map(|d| d.to_string()).collect::<Vec<_>>(), "equity": r.equity, "gross": r.gross,
              "skipped": r.skipped, "metrics": backtest::portfolio::metrics(&r), "by_book": backtest::portfolio::by_book(&r),
              "trades": r.trades.iter().map(|t| json!({"book": t.book, "ticker": t.ticker, "entry": t.entry.to_string(),
                                                         "exit": t.exit.to_string(), "ret": t.ret, "weight": t.weight, "why": t.why})).collect::<Vec<_>>()}))
}

fn portfolio_run_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    let books = backtest::portfolio::live_books(&s);
    let realistic = args.get(4).map_or(true, |x| x != "0");
    let (res, bb) = backtest::portfolio::run(&root, &s, &books, opt_f(args.get(3))?, realistic)?;
    Ok(json!({"live": res, "by_book": bb, "books": books.iter().map(|b| b.0.clone()).collect::<Vec<_>>()}))
}

fn decide_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let inp: Value = serde_json::from_str(&std::fs::read_to_string(&args[3]).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let ks: Vec<String> = inp["keys"].as_array().ok_or("keys")?.iter().filter_map(|x| x.as_str().map(String::from)).collect();
    let panel = tradecore::bars::load_panel(&root, &ks, true, inp["folder"].as_str().ok_or("folder")?)?;
    let s = &inp["settings"];
    let mut out = vec![];
    for c in inp["cases"].as_array().ok_or("cases")? {
        let fx: std::collections::HashMap<String, f64> = c["fx"].as_object().map(|m| m.iter().filter_map(|(k, v)| v.as_f64().map(|x| (k.clone(), x))).collect()).unwrap_or_default();
        let day = match c["day"].as_str() { Some(d) => Some(backtest::date(d)?), None => None };
        let equity = c["equity"].as_f64().ok_or("equity")?;
        let r = decide::decide(&decide::Input { root: &root, panel: &panel, s, state: &c["state"], equity,
            prev_equity: c["prev_equity"].as_f64(), paused: c["paused"].as_bool().unwrap_or(false), day,
            run: c["run"].as_str().unwrap_or("evening"), fx: &fx });
        out.push(match r {
            Ok(plan) => json!({"plan": plan.to_json(), "problems": decide::risk_check(&plan, s, equity, &c["state"])}),
            Err(e) => json!({"error": e}),
        });
    }
    Ok(json!(out))
}

/// tc bot-sim <data root> <in.json> <home>: the trader + fill check on a FakeBroker, day by day:
/// open (fills) -> morning -> end of day (unfilled DAY limits expire) -> marks at the close -> evening -> us_evening.
fn bot_sim_cmd(args: &[String]) -> Result<Value, String> {
    use broker::Broker;
    let root = PathBuf::from(&args[2]);
    let inp: Value = serde_json::from_str(&std::fs::read_to_string(&args[3]).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let rt = bots::bot::Rt { data: root.clone(), home: PathBuf::from(&args[4]), echo: false };
    let ks: Vec<String> = inp["keys"].as_array().ok_or("keys")?.iter().filter_map(|x| x.as_str().map(String::from)).collect();
    let panel = tradecore::bars::load_panel(&root, &ks, true, inp["folder"].as_str().ok_or("folder")?)?;
    let s = &inp["settings"];
    let fx: std::collections::HashMap<String, f64> = inp["fx"].as_object().ok_or("fx")?.iter().map(|(k, v)| (k.clone(), v.as_f64().unwrap())).collect();
    let mut state = bots::bot::new_state(s);
    let mut b = broker::FakeBroker { cash: state["cash"].as_f64().unwrap(), fx: fx.clone(), ..Default::default() };
    for (k, u) in s["universe"].as_object().ok_or("universe")? {
        let c = u["ibkr"]["currency"].as_str().unwrap_or("USD");
        if c != "USD" {
            b.ccy.insert(k.clone(), c.to_string());
        }
    }
    let snap = |b: &broker::FakeBroker, state: &Value, step: &str, day: &str, rep: Value| -> Value {
        json!({"step": step, "day": day, "rep": rep, "state": bots::pyjson::dumps(state, Some(2)),
               "orders": b.orders.0.iter().map(|(_, o)| json!([o.r#ref, o.ticker, o.action, o.qty, o.kind, bots::pyjson::f(o.price), o.parent])).collect::<Vec<_>>(),
               "cash": bots::pyjson::f(b.cash), "pos": b.pos.0.iter().map(|(t, q)| json!([t, q])).collect::<Vec<_>>()})
    };
    let mut out = vec![];
    let ji = |d: &str| -> Result<usize, String> { let d = backtest::date(d)?; panel.dates.iter().position(|x| *x == d).ok_or(format!("{d} not in panel")) };
    for (n, dv) in inp["days"].as_array().ok_or("days")?.iter().enumerate() {
        let day = dv.as_str().ok_or("day")?;
        let gi = ji(day)?;
        if n > 0 {
            let opens: Vec<(String, f64)> = ks.iter().enumerate().filter(|(j, _)| !panel.fields["open"][*j][gi].is_nan())
                .map(|(j, k)| (k.clone(), panel.fields["open"][j][gi])).collect();
            b.market_open(&opens);
            let rep = bots::bot::run_morning(&rt, s, &mut b, &mut state, day, false)?;
            out.push(snap(&b, &state, "morning", day, rep));
            b.end_of_day();
        }
        let marks: Vec<(String, f64)> = ks.iter().enumerate().filter_map(|(j, k)| {
            let c = &panel.fields["close"][j];
            (0..=gi).rev().map(|i| c[i]).find(|x| !x.is_nan()).map(|x| (k.clone(), x))
        }).collect();
        b.set_marks(&marks);
        let p = bots::bot::upto(&panel, gi);
        for run in ["evening", "us_evening"] {
            let rep = match bots::bot::run_evening(&rt, s, &mut b, &p, &mut state, false, run, &fx) {
                Ok(r) => r,
                Err(e) => json!({"error": e}),
            };
            out.push(snap(&b, &state, run, day, rep));
        }
    }
    let trades = std::fs::read_to_string(rt.logs("trades.csv")).unwrap_or_default();
    Ok(json!({"steps": out, "trades": trades}))
}

/// tc bot-call <data root> <in.json> <home>: sync_fills / run_morning / run_trim on hand-made fake accounts.
fn bot_call_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let inp: Value = serde_json::from_str(&std::fs::read_to_string(&args[3]).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let s = &inp["settings"];
    let mut out = vec![];
    for (i, c) in inp["cases"].as_array().ok_or("cases")?.iter().enumerate() {
        let rt = bots::bot::Rt { data: root.clone(), home: PathBuf::from(&args[4]).join(i.to_string()), echo: false };
        let mut b = broker::FakeBroker { cash: c["cash"].as_f64().unwrap_or(0.0), ..Default::default() };
        for (k, v) in c["fx"].as_object().into_iter().flatten() {
            b.fx.insert(k.clone(), v.as_f64().unwrap());
        }
        for (k, u) in s["universe"].as_object().ok_or("universe")? {
            let cur = u["ibkr"]["currency"].as_str().unwrap_or("USD");
            if cur != "USD" {
                b.ccy.insert(k.clone(), cur.to_string());
            }
        }
        for (k, v) in c["pos"].as_object().into_iter().flatten() {
            b.pos.set(k, v.as_i64().unwrap());
        }
        for (k, v) in c["marks"].as_object().into_iter().flatten() {
            b.marks.insert(k.clone(), v.as_f64().unwrap());
        }
        for o in c["orders"].as_array().into_iter().flatten() {
            let oo = broker::OpenOrder { r#ref: o[0].as_str().unwrap().into(), ticker: o[1].as_str().unwrap().into(),
                action: o[2].as_str().unwrap().into(), qty: o[3].as_i64().unwrap(), kind: o[4].as_str().unwrap().into(),
                price: o[5].as_f64().unwrap(), parent: o[6].as_str().unwrap_or("").into() };
            b.orders.set(&oo.r#ref.clone(), oo);
        }
        for e in c["execs"].as_array().into_iter().flatten() {
            b.execs.push(broker::Execution { r#ref: e[0].as_str().unwrap().into(), ticker: e[1].as_str().unwrap().into(),
                action: e[2].as_str().unwrap().into(), qty: e[3].as_i64().unwrap(), price: e[4].as_f64().unwrap(),
                commission: e[5].as_f64().unwrap() });
        }
        let mut state = c["state"].clone();
        let today = c["today"].as_str().unwrap_or("2026-01-02");
        let dry = c["dry_run"].as_bool().unwrap_or(false);
        let r = match c["fn"].as_str().unwrap_or("") {
            "sync" => bots::bot::sync_fills(&rt, &mut b, &mut state, s, today).map(|m| json!(m)),
            "morning" => bots::bot::run_morning(&rt, s, &mut b, &mut state, today, dry),
            "trim" => bots::bot::run_trim(&rt, s, &mut b, &mut state, c["price"].as_f64().unwrap(), today, dry),
            f => Err(format!("unknown fn {f}")),
        };
        let r = r.unwrap_or_else(|e| json!({"error": e}));
        out.push(json!({"rep": r, "state": bots::pyjson::dumps(&state, Some(2)),
            "orders": b.orders.0.iter().map(|(_, o)| json!([o.r#ref, o.ticker, o.action, o.qty, o.kind, bots::pyjson::f(o.price), o.parent])).collect::<Vec<_>>(),
            "trades": std::fs::read_to_string(rt.logs("trades.csv")).unwrap_or_default()}));
    }
    Ok(json!(out))
}

/// tc watchlist <data root> <in.json> <home>: write_watchlist for each run, into <home>/logs/watchlist.json.
fn watchlist_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let inp: Value = serde_json::from_str(&std::fs::read_to_string(&args[3]).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let rt = bots::bot::Rt { data: root.clone(), home: PathBuf::from(&args[4]), echo: false };
    let ks: Vec<String> = inp["keys"].as_array().ok_or("keys")?.iter().filter_map(|x| x.as_str().map(String::from)).collect();
    let panel = tradecore::bars::load_panel(&root, &ks, true, inp["folder"].as_str().ok_or("folder")?)?;
    for r in inp["runs"].as_array().ok_or("runs")? {
        bots::bot::write_watchlist(&rt, &inp["settings"], &panel, &inp["state"], r.as_str().unwrap_or(""))?;
    }
    Ok(json!({"text": std::fs::read_to_string(rt.logs("watchlist.json")).map_err(|e| e.to_string())?}))
}

fn tick_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    let now = chrono::DateTime::parse_from_rfc3339(&args[3]).map_err(|e| e.to_string())?;
    let st: Value = if args[4] == "-" { json!({}) } else {
        serde_json::from_str(&std::fs::read_to_string(&args[4]).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?
    };
    let local = now.naive_local();
    let (jobs, missed) = bots::tick::due(local, &st, &s)?;
    let last = if args[5] == "-" { None } else { Some(args[5].as_str()) };
    Ok(json!({"due": jobs, "missed": missed, "market_open": bots::tick::market_open(local, &s)?,
              "acts_now": bots::tick::acts_now(local, &s)?, "downtime": bots::tick::downtime(last, now, &s, 75)?}))
}

fn retire_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    let mut books = serde_json::Map::new();
    for (k, b) in tradecore::config::books(&s) {
        let r = bots::retire::results_for(&root, &k, &b);
        let (keep, why) = bots::retire::verdict(&s, &r);
        books.insert(k, json!({"results": r, "keep": keep, "why": why}));
    }
    Ok(json!({"books": books, "lines": bots::retire::dry_run(&root, &s)}))
}

/// tc ibkr <port> <script.json>: connect the Rust IBKR client to 127.0.0.1:<port> (the parity test's fake gateway)
/// and run script {"client_id", "readonly", "specs": [[key, ibkr-spec]], "ops": [[name, args...]]}; every result.
fn ibkr_cmd(args: &[String]) -> Result<Value, String> {
    use broker::Broker;
    let sc: Value = serde_json::from_str(&std::fs::read_to_string(&args[3]).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let specs = sc["specs"].as_array().unwrap().iter().map(|x| (x[0].as_str().unwrap().to_string(), x[1].clone())).collect();
    let ca = broker::ibkr::ConnectArgs { host: "127.0.0.1".into(), port: args[2].parse().unwrap(), client_id: sc["client_id"].as_i64().unwrap(),
                                         readonly: sc["readonly"].as_bool().unwrap_or(false), live_account: None, specs, timeout_s: 10 };
    let mut b = match broker::ibkr::Ibkr::connect(&ca) {
        Ok(b) => b,
        Err(e) => return Ok(json!({"connect_error": e})),
    };
    let mut out = vec![];
    let oo = |o: &broker::OpenOrder| json!([o.r#ref, o.ticker, o.action, o.qty, o.kind, o.price]);
    for op in sc["ops"].as_array().unwrap() {
        let a = op.as_array().unwrap();
        let st = |i: usize| a[i].as_str().unwrap().to_string();
        let f = |i: usize| a[i].as_f64().unwrap();
        let n = |i: usize| a[i].as_i64().unwrap();
        let r: Value = match a[0].as_str().unwrap() {
            "account_id" => json!(b.account_id()),
            "net_liq_usd" => json!(b.net_liq_usd()),
            "usd_per" => json!(b.usd_per(&st(1))),
            "positions" => json!(b.positions()),
            "other_positions" => json!(b.other_positions()),
            "open_orders" => json!(b.open_orders().iter().map(oo).collect::<Vec<_>>()),
            "executions" => json!(b.executions().iter().map(|e| json!([e.r#ref, e.ticker, e.action, e.qty, e.price, e.commission])).collect::<Vec<_>>()),
            "round_price" => json!(b.round_price(&st(1), f(2), &st(3))),
            "place_limit" => json!(b.place_limit(&st(1), &st(2), n(3), f(4), &st(5)).err()),
            "place_stop" => json!(b.place_stop(&st(1), n(2), f(3), &st(4)).err()),
            "place_bracket" => json!(b.place_bracket(&st(1), n(2), f(3), f(4), &st(5), &st(6)).err()),
            "modify_stop" => json!(b.modify_stop(&st(1), f(2)).err()),
            "modify_limit" => json!(b.modify_limit(&st(1), f(2)).err()),
            "cancel" => json!(b.cancel(&st(1)).err()),
            x => json!(format!("unknown op {x}")),
        };
        out.push(r);
    }
    b.close();
    Ok(json!(out))
}
