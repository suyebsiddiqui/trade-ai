//! dashboard/app.py strategies(): every rule the bot trades or watches plus the research candidates, with the rule
//! in words, its settings, training + locked-test results, the backtest's trades and the bot's real trades.
use crate::{csv_rows, load_json, num, obj, pct, py_str, truthy, Ctx};
use bots::common;
use serde_json::{json, Map, Value};

/// " ".join(inspect.getdoc(fn).split()) of each rule function in src/signals.py
pub fn doc(rule: &str) -> &'static str {
    match rule {
        "dip_buy" => "Mean reversion: in an uptrend (close above its trend MA), buy when the close has fallen at least `drop` over `lookback` days. Sell when the close gets back above its `exit_ma`-day average.",
        "breakout" => "Momentum: buy a close at a new `high_days` high while above the trend MA. Sell when the close drops below its `exit_ma`-day average.",
        "rsi2" => "Short swing (fixed 2026-12-11, before any test): in an uptrend (close above its 200-day average) buy when the 2-day RSI closes below `buy_below` (a sharp, short dip). Sell when the close gets back above its `exit_ma`-day average. Typical hold: 2-5 days.",
        "rs_leader" => "Relative strength (fixed 2026-12-11, before any test): buy a stock whose `mom_days`-day return is in the top `top` of its basket while it is in a clean uptrend (close above the 50-day, 50-day above the 200-day). Sell when it drops out of the top `keep` of the basket or closes below its 50-day average. Needs the whole basket in the panel (the rank is across the basket).",
        "trend_hold" => "Slow trend-following (fixed 2026-12-12, before any test; meant for metals): hold while the close is above its `slow`-day average and the `fast`-day average is above the `slow`-day one. Sell when the close drops below the `slow`-day average. Typical hold: months.",
        "combo" => "Building blocks: [trend filter] + [entry trigger] -> [exit]. trend_ma: hold only above this moving average (0 = no filter). trig: 'high' new n-day high \u{b7} 'dip' fell `drop` in `look` days \u{b7} 'rsi' rsi_n-day RSI below rsi_below \u{b7} 'rank' mom_days return in the top `top` of the basket \u{b7} 'cross' fast MA crosses above slow MA \u{b7} 'near_high' within `near` of its 252-day high \u{b7} 'squeeze' its sq_days-day range is the narrowest 20% of the past year and it closes at a new sq_days-day high \u{b7} 'pullback' closes back above its pb_ma-day average after being below it in the last 5 days. exit: 'below_ma' close under the exit_ma average \u{b7} 'above_ma' close over it (for dips) \u{b7} 'rank_out' leaves the top `keep` of the basket (or closes under its 50-day average).",
        _ => "",
    }
}

/// BASKET_SFX: every basket and every legacy book -> its result-file suffix.
pub fn basket_sfx(k: &str) -> Option<&'static str> {
    Some(match k {
        "etf" | "sleeve" => "",
        "stocks" | "eu" => "_stocks",
        "nasdaq100" | "us" | "us_rs" => "_nasdaq100",
        "sp500" => "_sp500",
        "eu50" => "_eu50",
        "crypto" => "_crypto",
        "metals" => "_metals",
        _ => return None,
    })
}

/// app._lock: the header and the idea's row of results/lock/sleeves<sfx>.json
fn lock_of(ctx: &Ctx, sfx: &str, idea: &str) -> Result<Value, String> {
    let p = ctx.res(&format!("lock/sleeves{sfx}.json"));
    if !p.exists() {
        return Ok(Value::Null);
    }
    let j = load_json(&p)?;
    let table = j.get("table").and_then(Value::as_str).unwrap_or("");
    let lines = bots::scout::py_splitlines(table);
    let mine: Vec<&str> = lines.iter().skip(1).copied().filter(|l| l.split_whitespace().next() == Some(idea)).collect();
    let run_at = j.get("run_at").cloned().unwrap_or(Value::Null);
    if mine.is_empty() {
        return Ok(json!({"run_at": run_at, "tested": false}));
    }
    let passed = j.get("passed").and_then(Value::as_array).map(|a| a.iter().any(|x| x == idea)).unwrap_or(false);
    Ok(json!({"run_at": run_at, "tested": true, "header": lines[0], "row": mine[0], "passed": passed}))
}

/// str(v) of a setting value
fn sv(v: &Value) -> String {
    py_str(v)
}

pub fn strategies(ctx: &Ctx, s: &Value, state: &Value) -> Result<Value, String> {
    let live = csv_rows(&ctx.logs("trades.csv"), None);
    let held: Vec<Value> = if truthy(state) { state.get("sleeves").and_then(Value::as_array).cloned().unwrap_or_default() } else { vec![] };
    let hf = ctx.res("history/summary.json");
    let mut hist: Map<String, Value> = Map::new();
    if hf.exists() {
        for r in load_json(&hf)?["rows"].as_array().into_iter().flatten() {
            hist.insert(py_str(&r["book"]), r.clone());
        }
    }
    let mut out: Vec<Value> = vec![];

    let c = &s["core"];
    let core_lock = ctx.res(&format!("lock/core_trend_MA{}.json", py_str(&c["ma_days"])));
    let core_open = if truthy(state) && truthy(state["core"].get("ticker").unwrap_or(&Value::Null)) {
        let sc = &state["core"];
        json!([{"ticker": sc["ticker"], "shares": sc["shares"], "entry_date": sc.get("entry_date").cloned().unwrap_or(Value::Null),
                "entry_px": sc.get("entry_px").cloned().unwrap_or(Value::Null)}])
    } else {
        json!([])
    };
    let nb: Vec<String> = c["neighbors"].as_array().into_iter().flatten().map(sv).collect();
    out.push(json!({"id": "core", "name": "Core trend switch", "book": "core", "status": "traded",
                    "rule": format!("Hold {} while it closes above its {}-day average, otherwise hold {}. Checked every evening; switches fill at the next open.",
                                    sv(&c["risk_asset"]), sv(&c["ma_days"]), sv(&c["safe_asset"])),
                    "settings": {"risk asset": c["risk_asset"], "safe asset": c["safe_asset"], "average": format!("{} days", sv(&c["ma_days"])),
                                 "weight": format!("{} of the book", pct(num(&c["weight"]), 0)), "neighbours tested": nb.join(", ")},
                    "train": csv_rows(&ctx.res("core_train.csv"), None),
                    "lock": if core_lock.exists() { load_json(&core_lock)? } else { Value::Null },
                    "bt_trades": [], "history": hist.get("core").cloned().unwrap_or(Value::Null),
                    "live": live.iter().filter(|t| t.get("book").and_then(Value::as_str) == Some("core")).cloned().collect::<Vec<_>>(),
                    "open": core_open}));

    let ideas = signals::ideas(&ctx.root);
    let mut card = |book: &str, idea: &str, name: Value, status: &str, cfg: Option<&Value>| -> Result<(), String> {
        let (_, it) = ideas.iter().find(|(k, _)| k == idea).ok_or(format!("KeyError: '{idea}'"))?;
        let key = cfg.and_then(|c| c.get("basket")).filter(|b| truthy(b)).and_then(Value::as_str).unwrap_or(book);
        let sfx = basket_sfx(key).unwrap_or("");
        let lock = lock_of(ctx, sfx, idea)?;
        let train: Vec<Value> = csv_rows(&ctx.res(&format!("sleeves{sfx}_train.csv")), None).into_iter()
            .filter(|r| r.get("idea").map_or(true, |x| x == idea))
            .map(|mut r| {
                if let Some(m) = r.as_object_mut() {
                    m.retain(|k, _| k != "total" && k != "max_dd");    // keeps the column order
                }
                r
            }).collect();
        let mut st = status.to_string();
        if status == "research" {
            let sf = ctx.res(&format!("sleeves{sfx}_survivors.json"));
            let surv = if sf.exists() { load_json(&sf)? } else { json!([]) };
            let in_surv = surv.as_array().map(|a| a.iter().any(|x| x == idea)).unwrap_or(false);
            st = if lock.get("passed") == Some(&json!(true)) && truthy(&lock) {
                "passed locked test"
            } else if truthy(&lock) && truthy(lock.get("tested").unwrap_or(&Value::Null)) {
                "failed locked test"
            } else if in_surv {
                "passed training, locked test next"
            } else if !train.is_empty() {
                "failed training"
            } else {
                "not tested yet"
            }.into();
        }
        let mut settings = Map::new();
        for (k, v) in &it.central {
            settings.insert(k.clone(), v.clone());
        }
        settings.insert("stop-loss".into(), json!(pct(it.stop, 0)));
        settings.insert("max days held".into(), json!(it.max_days));
        let nbt: Vec<String> = it.neighbors.iter().map(|n| n.iter().map(|(k, v)| format!("{k}={}", sv(v))).collect::<Vec<_>>().join(", ")).collect();
        settings.insert("neighbours tested".into(), json!(nbt.join("; ")));
        if let Some(cf) = cfg {
            settings.insert("slots".into(), cf["slots"].clone());
            settings.insert("per slot".into(), json!(format!("{} of the book", pct(num(&cf["slot_weight"]), 0))));
            settings.insert("basket".into(), json!(format!("{} tickers", cf["candidates"].as_array().map_or(0, |a| a.len()))));
        }
        out.push(obj(vec![
            ("id", json!(format!("{book}:{idea}"))), ("name", name), ("book", json!(book)), ("idea", json!(idea)), ("status", json!(st)),
            ("rule", json!(doc(&it.rule))), ("settings", Value::Object(settings)), ("train", Value::Array(train)), ("lock", lock),
            ("bt_trades", Value::Array(csv_rows(&ctx.res(&format!("lock/sleeve{sfx}_{idea}_trades.csv")), Some(300)))),
            ("history", if cfg.is_some() { hist.get(book).cloned().unwrap_or(Value::Null) } else { Value::Null }),
            ("live", Value::Array(if cfg.is_some() {
                live.iter().filter(|t| t.get("book").and_then(Value::as_str) == Some(book)).cloned().collect()
            } else { vec![] })),
            ("open", Value::Array(if cfg.is_some() {
                held.iter().filter(|t| match t.get("book") { None => book == "sleeve", Some(Value::String(x)) => x == book, _ => false })
                    .cloned().collect()
            } else { vec![] })),
        ]));
        Ok(())
    };
    let books = tradecore::config::books(s);
    for (k, b) in &books {
        card(k, common::s(b, "idea"), b["name"].clone(), if truthy(&b["trade"]) { "traded" } else { "watch only" }, Some(b))?;
    }
    let traded: Vec<(String, String)> = books.iter().filter(|(_, b)| truthy(&b["trade"])).map(|(k, b)| {
        let key = b.get("basket").filter(|x| truthy(x)).and_then(Value::as_str).unwrap_or(k);
        (basket_sfx(key).unwrap_or("").to_string(), common::s(b, "idea").to_string())
    }).collect();
    let sleeve_ideas: Vec<String> = signals::sleeve_ideas().into_iter().map(|(k, _)| k).collect();
    for (book, label) in [("us", "Nasdaq-100"), ("sp500", "S&P 500"), ("eu50", "EU large caps")] {
        let list: Vec<String> = if book != "eu50" { vec!["rsi2".into(), "rs_leader".into()] } else { sleeve_ideas.clone() };
        for idea in list {
            let sfx = basket_sfx(book).unwrap();
            if sleeve_ideas.contains(&idea) && !traded.contains(&(sfx.to_string(), idea.clone())) {
                card(book, &idea, json!(format!("{label}: {} (research)", idea.replace('_', " "))), "research", None)?;
            }
        }
    }
    Ok(Value::Array(out))
}
