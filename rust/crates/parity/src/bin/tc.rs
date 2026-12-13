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
        Some("core") => core_cmd(&args),
        Some("guard") => guard_cmd(&args),
        Some("trades") => trades_cmd(&args),
        Some("funnel") => funnel_cmd(&args),
        Some("lock") => lock_cmd(&args),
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

fn lock_cmd(args: &[String]) -> Result<Value, String> {
    let root = PathBuf::from(&args[2]);
    let s = tradecore::config::load_settings(&root).map_err(|e| e.to_string())?;
    let (tks, panel, sfx) = basket_panel(&root, &s, &args[3])?;
    let out = PathBuf::from(&args[4]);
    let real = root.join("results");
    let norm = |p: &PathBuf| std::path::absolute(p).map(|x| x.to_string_lossy().to_lowercase().replace('/', "\\")).unwrap_or_default();
    let canon_in = out.canonicalize().ok().zip(real.canonicalize().ok()).map_or(false, |(a, b)| a.starts_with(&b));
    if canon_in || norm(&out).starts_with(&norm(&real)) {
        return Err("tc lock never writes into the real results/ folder (house rule 6)".into());
    }
    let surv_text = std::fs::read_to_string(root.join("results").join(format!("sleeves{sfx}_survivors.json"))).map_err(|e| e.to_string())?;
    let surv: Vec<String> = serde_json::from_str(&surv_text).map_err(|e| e.to_string())?;
    let want: Vec<String> = args.get(6).filter(|x| *x != "-" && *x != "--force").map(|x| keys(x)).unwrap_or_default();
    let force = args.iter().any(|a| a == "--force");
    let (msg, rows) = backtest::locked_test(&root, &s, &panel, &tks, sfx, &surv, &want, force, &out, &args[5])?;
    Ok(json!({"message": msg, "rows": rows}))
}
