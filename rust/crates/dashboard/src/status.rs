//! /api/status and /api/live (dashboard/app.py status(), bots(), market(), rules(), order_log(), ...).
use crate::{csv_rows, f, json_lines, load_json, num, pct, py_str, read_json_file, tail, truthy, Ctx};
use bots::common;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Instant;

/// The scheduled task the Health panel reports on: $TB_TICK_TASK, else the Rust tick task (Python reads
/// "Trading-new bot tick"; the parity test points both at the same task).
pub fn task_name() -> String {
    std::env::var("TB_TICK_TASK").unwrap_or_else(|_| "Trading-new bot tick (Rust)".into())
}

static CACHE: Mutex<Vec<(String, Instant, Value)>> = Mutex::new(vec![]);

/// app.cached: a value kept for `ttl` seconds.
pub fn cached(key: &str, ttl: f64, make: impl FnOnce() -> Value) -> Value {
    if let Some((_, t, v)) = CACHE.lock().unwrap().iter().find(|(k, _, _)| k == key) {
        if t.elapsed().as_secs_f64() < ttl {
            return v.clone();
        }
    }
    let v = make();
    let mut c = CACHE.lock().unwrap();
    c.retain(|(k, _, _)| k != key);
    c.push((key.to_string(), Instant::now(), v.clone()));
    v
}

/// app.scheduler: state, last and next run of the tick task (PowerShell), "Not registered" / "Unknown".
pub fn scheduler() -> Value {
    use std::os::windows::process::CommandExt;
    let t = task_name().replace('\'', "''");
    let ps = format!("$t=Get-ScheduledTask -TaskName '{t}' -ErrorAction SilentlyContinue; if($t){{$i=$t|Get-ScheduledTaskInfo;\
                      [pscustomobject]@{{state=[string]$t.State;last=$i.LastRunTime.ToString('s');next=$i.NextRunTime.ToString('s')}}\
                      |ConvertTo-Json}}");
    let out = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &ps])
        .creation_flags(common::CREATE_NO_WINDOW).output();
    match out {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                json!({"state": "Not registered"})
            } else {
                tradecore::config::parse_py_json(&s).unwrap_or_else(|_| json!({"state": "Unknown"}))
            }
        }
        Err(_) => json!({"state": "Unknown"}),
    }
}

/// app.gateway_up: IB Gateway paper (4002) or TWS paper (7497) listening on this PC.
pub fn gateway_up() -> bool {
    [4002u16, 7497].iter().any(|p| {
        std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], *p)), std::time::Duration::from_millis(300)).is_ok()
    })
}

/// app.last_prices: {ticker: {date, close}} from data/live or data/raw (the last line of the file).
pub fn last_prices(ctx: &Ctx, tickers: &[String]) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for t in tickers {
        for folder in ["live", "raw"] {
            let p = ctx.root.join("data").join(folder).join(format!("{t}.csv"));
            if p.exists() {
                let text = crate::read_text_py(&p).ok_or("OSError: unreadable price file")?;
                let rows = bots::scout::py_splitlines(text.trim());
                let last: Vec<&str> = rows.last().copied().unwrap_or("").split(',').collect();
                let c = last.get(4).ok_or("IndexError: list index out of range")?;
                let close = py_float_str(c).ok_or(format!("ValueError: could not convert string to float: '{c}'"))?;
                out.insert(t.clone(), json!({"date": last[0].chars().take(10).collect::<String>(), "close": f(close)}));
                break;
            }
        }
    }
    Ok(out)
}

/// float(str) as Python parses it (surrounding whitespace allowed; nan / inf words).
pub fn py_float_str(s: &str) -> Option<f64> {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "nan" | "+nan" | "-nan" => Some(f64::NAN),
        "inf" | "+inf" | "infinity" | "+infinity" => Some(f64::INFINITY),
        "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
        _ => t.replace('_', "").parse().ok().filter(|_| !t.starts_with('_') && !t.ends_with('_') && !t.is_empty()),
    }
}

/// app.backtest_curve: the whole-account backtest of the live mix (results/portfolio/summary.json).
pub fn backtest_curve(ctx: &Ctx) -> Result<Value, String> {
    let p = ctx.res("portfolio/summary.json");
    if p.exists() {
        let j = load_json(&p)?;
        if truthy(&j["curve"]) {
            let m = &j["live"]["locked 2025+"];
            return Ok(json!({"points": j["curve"], "source": "live mix, realistic fills",
                             "metrics": {"cagr": m["cagr"], "max_drawdown": m["max_drawdown"],
                                         "return_per_drawdown": m["return_per_drawdown"], "sleeve_trades": m["trades"]}}));
        }
    }
    // Python falls back to account.simulate of the old core + ETF study; the live mix always has its summary file
    Err("FileNotFoundError: results/portfolio/summary.json (run python -m src.portfolio)".into())
}

/// app.eur_per_usd: EUR value of 1 USD (display only).
pub fn eur_per_usd() -> Value {
    match bots::yahoo::last_price("EURUSD=X") {
        Some(x) if x != 0.0 => f(1.0 / x),
        _ => Value::Null,
    }
}

/// app.market
pub fn market(s: &Value, now: &chrono::DateTime<chrono::FixedOffset>) -> Value {
    let b = &s["bot"];
    let hm = common::hm(now);
    let wd = common::weekday(now);
    let weekday = wd < 5;
    let (mo, mc) = (common::s(b, "market_open").to_string(), common::s(b, "market_close").to_string());
    let is_open = weekday && mo <= hm && hm < mc;
    let nxt = if is_open {
        format!("closes {mc}")
    } else if weekday && hm < mo {
        format!("opens {mo} today")
    } else {
        format!("opens {} {mo}", if wd >= 4 { "Monday" } else { "tomorrow" })
    };
    let us_open = weekday && "15:30" <= hm.as_str() && hm.as_str() < "22:00";
    json!({"open": is_open, "hours": format!("{mo}–{mc}"), "next": nxt, "morning": b["morning_after"], "evening": b["evening_after"],
           "us_open": us_open, "us_hours": "15:30–22:00", "afternoon": b.get("afternoon_after").cloned().unwrap_or(Value::Null),
           "us_evening": b.get("us_evening_after").cloned().unwrap_or(Value::Null)})
}

/// app.order_log: every order sent and fill recorded, newest first, each line once.
pub fn order_log(real: &[Value], n: usize) -> Value {
    let mut out: Vec<Value> = vec![];
    for r in real {
        for o in r["orders"].as_array().into_iter().flatten() {
            out.push(json!({"at": r["at"], "kind": "sent", "text": o, "run": r["cmd"]}));
        }
        for x in r["fills"].as_array().into_iter().flatten() {
            let t = x.as_str().unwrap_or("");
            let kind = if t.starts_with("ALERT") || t.starts_with("STOP") { "alert" } else { "fill" };
            out.push(json!({"at": r["at"], "kind": kind, "text": x, "run": r["cmd"]}));
        }
    }
    let mut seen: Vec<(String, String)> = vec![];
    let mut uniq = vec![];
    for e in out {
        let key = (common::s(&e, "kind").to_string(), bots::pyjson::dumps(&e["text"], None));
        if !seen.contains(&key) {
            seen.push(key);
            uniq.push(e);
        }
    }
    Value::Array(uniq.into_iter().rev().take(n).collect())
}

/// The plain sentence of each bot (src/bots/registry.py `what`).
pub fn what(name: &str) -> &'static str {
    match name {
        "live" => "Runs continuously while a market is open: within a minute it records fills, sets each new position's stop under its real fill price and retries a buy that missed the open because of a gap. Only acts on the tested daily rules' orders.",
        "guard_am" => "Records last night's fills and puts the stop-loss of every new position at IBKR.",
        "guard_pm" => "Same check after the US open: records US fills and places their stops.",
        "data_eu" => "Downloads today's prices of the core and ETF sleeve ETFs, the EU stocks and the EUR/USD rate after the 17:30 close.",
        "scan_eu" => "Works out the watchlist and tonight's plan from those prices, without touching the broker.",
        "trader_eu" => "Checks IBKR matches the books, applies the rules and sends tonight's orders for the 09:00 open.",
        "data_us" => "Downloads today's US stock prices (Nasdaq-100 sleeve + S&P 500 watch list) after the 22:00 US close.",
        "scan_us" => "US watchlist and tonight's US plan.",
        "trader_us" => "Sends tonight's US stock orders for the 15:30 US open.",
        "radar_us" => "Every 15 min in US hours: the tested breakout rule on live prices of ~550 US stocks, as if the market closed now. Shows what is breaking out; never trades (the close decides).",
        "watchdog" => "Every 15 min while a market is open (30 min otherwise): IBKR vs the books, stops in place, data arrived, no bot failed. Read-only.",
        "review" => "Once a night after the US trader: one plain digest of the day to the phone (book value, holdings, orders, fills, closed trades, which bots ran, house rules re-checked). Read-only: never touches IBKR or the books.",
        "scout" => "Every tick: safe fixes only (stale locks, oversized logs) and collects finished research. Anything that changes what is traded waits for your Approve on the Strategies tab.",
        "research" => "Trains every rule idea not yet tried on a basket (2022-2024 only, fixed gates, no tuning) and proposes the survivors to you. Runs detached so it is never cut off.",
        "lab" => "Every 30 min: builds a new rule from fixed building blocks, backtests it (training, nearby settings, a luck check that gets stricter with every idea tried, one locked test) and adds it at full size if it passes. Retires lab rules that lose on paper. Runs detached.",
        "retire" => "Nightly: every strategy must still pass training, the 2015-2021 history test and its locked test ([retire] thresholds). A failure stops opening trades and its basket goes to the research queue, which the algo lab works on first.",
        _ => "",
    }
}

/// app.bots: every bot with its window, last run and result.
pub fn bots_list(ctx: &Ctx, s: &Value, today: &str) -> Result<Value, String> {
    let st = ctx.read("bots/state.json", json!({}));
    let mut out = vec![];
    for b in bots::registry::BOTS {
        let e = st.get(b.name).cloned().unwrap_or(json!({}));
        let (after, until) = bots::registry::window(s, b).map_err(|e| format!("KeyError: {e}"))?;
        let code = e.get("last_code").cloned().unwrap_or(Value::Null);
        let empty = !truthy(&e);
        let ci = code.as_f64();
        let result = if empty {
            "never ran".to_string()
        } else if ci == Some(0.0) {
            "done".into()
        } else if ci == Some(2.0) {
            "stopped itself".into()
        } else if ci == Some(3.0) {
            "waiting (data not in yet)".into()
        } else {
            format!("FAILED (exit {})", py_str(&code))
        };
        let ok = code.is_null() || matches!(ci, Some(x) if x == 0.0 || x == 2.0 || x == 3.0);
        let today_v = if e.get("date").and_then(Value::as_str) == Some(today) {
            e.get("done").cloned().unwrap_or(Value::Bool(false))
        } else {
            Value::Bool(false)
        };
        out.push(json!({"name": b.name, "title": b.title, "what": what(b.name), "when": format!("{after}–{until}"),
                        "repeat": b.repeat, "needs": b.needs, "last": e.get("last_start").cloned().unwrap_or(Value::Null),
                        "secs": e.get("secs").cloned().unwrap_or(Value::Null),
                        "summary": e.get("summary").cloned().unwrap_or(json!("")), "result": result, "ok": ok, "today": today_v}));
    }
    Ok(Value::Array(out))
}

/// app.rules: the house rules in words, numbers from settings.
pub fn rules(s: &Value) -> Value {
    let (r, b) = (&s["risk"], &s["bot"]);
    let mow = r.get("max_order_weight").map(num).unwrap_or(1.0);
    json!([
        "Paper account only: the bot refuses to start unless broker.mode = paper and the IBKR account id starts with DU.",
        format!("No single buy above {} of the bot's money (backstop against a runaway order; sizing as tested since 11 Dec); a share that costs more is skipped.", pct(mow, 0)),
        format!("Never more than {} of the bot's money invested: no borrowing. Stocks only use idle cash.", pct(num(&b["max_gross"]), 0)),
        format!("If the account falls {} in a day: no new sleeve trades that night. At {}: the PAUSE file is created (only core and exits keep running).",
                pct(num(&r["max_daily_loss_no_new_sleeves"]), 0), pct(num(&r["max_daily_loss_pause"]), 0)),
        format!("Every order is a limit order at most {} from the last price, so a wild opening price can't fill it.", pct(num(&b["limit_collar"]), 1)),
        "Before trading, IBKR's positions must equal the bot's books exactly; any difference stops the trader.",
        "Never trades on old prices: no bar for today = no trading tonight.",
        "Every sleeve buy is sent together with its stop-loss (a bracket): live the moment the buy fills, moved to 10% (EU stocks 8%) under the actual fill price by the guard. The core has no stop: its exit is the trend switch.",
        "Signals use the day's close; orders fill at the next open (the same as the backtest).",
    ])
}

/// app.latest_review: the newest reports/review/<day>.md
pub fn latest_review(ctx: &Ctx) -> Value {
    let mut files: Vec<_> = std::fs::read_dir(ctx.root.join("reports").join("review")).into_iter().flatten().flatten()
        .map(|e| e.path()).filter(|p| p.extension().map(|x| x == "md").unwrap_or(false)).collect();
    files.sort();
    match files.last() {
        None => Value::Null,
        Some(p) => json!({"day": p.file_stem().unwrap().to_string_lossy(),
                          "text": crate::read_text_py(p).unwrap_or_default()}),
    }
}

/// state.json (None when missing)
pub fn load_state(ctx: &Ctx) -> Result<Value, String> {
    let p = ctx.logs("state.json");
    if p.exists() { load_json(&p) } else { Ok(Value::Null) }
}

fn brief(r: &Value) -> Value {
    let cmd = common::s(r, "cmd");
    let len = |k: &str| r.get(k).and_then(Value::as_array).map_or(0, |a| a.len());
    let what = if ["evening", "us-evening", "now", "trim-core"].contains(&cmd) {
        if truthy(r.get("stopped").unwrap_or(&Value::Null)) {
            format!("STOPPED: {}", py_str(&r["stopped"]))
        } else {
            let core = if cmd == "evening" || cmd == "now" {
                let t = r.get("core_target").filter(|v| truthy(v)).map(py_str).unwrap_or("cash".into());
                format!(", core → {t}")
            } else {
                String::new()
            };
            format!("{} order(s) sent{core}", len("orders"))
        }
    } else {
        format!("{} fill message(s), {} stop(s) placed", len("fills"), len("stops"))
    };
    json!({"at": r["at"], "cmd": r["cmd"], "dry_run": r.get("dry_run").cloned().unwrap_or(json!(false)), "what": what,
           "ok": !truthy(r.get("stopped").unwrap_or(&Value::Null)), "orders": r.get("orders").cloned().unwrap_or(json!([])),
           "notes": r.get("notes").cloned().unwrap_or(json!([]))})
}

/// app.status: everything the page shows.
pub fn status(ctx: &Ctx) -> Result<Value, String> {
    let s = tradecore::config::load_settings(&ctx.root).map_err(|e| e.to_string())?;
    let now = common::now_nl();
    let state = load_state(ctx)?;
    let runs = json_lines(&tail(&ctx.logs("runs.jsonl"), 400))?;
    let real: Vec<Value> = runs.iter().filter(|r| !truthy(r.get("dry_run").unwrap_or(&Value::Null))).cloned().collect();
    let mut held: BTreeSet<String> = BTreeSet::new();
    if !state.is_null() {
        if let Some(t) = state["core"]["ticker"].as_str().filter(|t| !t.is_empty()) {
            held.insert(t.into());
        }
        for k in ["sleeves", "pending"] {
            for t in state[k].as_array().into_iter().flatten() {
                held.insert(common::s(t, "ticker").into());
            }
        }
    }
    held.insert(common::s(&s["core"], "risk_asset").into());
    held.insert(common::s(&s["core"], "safe_asset").into());
    // Python iterates a set here (its order changes per process): sorted is the stable choice
    let px = last_prices(ctx, &held.into_iter().collect::<Vec<_>>())?;

    let eur = cached("fx", 3600.0, eur_per_usd);
    let eur_f = eur.as_f64();
    let usd_eur = eur_f.filter(|x| *x != 0.0).map(|x| 1.0 / x);
    let mut names: Map<String, Value> = Map::new();
    names.insert("core".into(), json!("Core"));
    names.insert("sleeve".into(), json!("ETF sleeve"));
    for (k, v) in s["equity"].as_object().into_iter().flatten() {
        names.insert(k.clone(), v.get("name").cloned().unwrap_or(json!(k)));
    }
    let close_of = |t: &str| -> Result<(f64, Value), String> {
        let e = px.get(t).ok_or(format!("KeyError: '{t}'"))?;
        Ok((num(&e["close"]), e.get("date").cloned().unwrap_or(Value::Null)))
    };
    let mut positions = vec![];
    let mut value = Value::Null;
    if !state.is_null() {
        let mut v = num(&state["cash"]);
        let c = &state["core"];
        if truthy(&c["ticker"]) {
            let t = common::s(c, "ticker");
            let (p, pdate) = close_of(t)?;
            let sh = num(&c["shares"]);
            v += sh * p;
            let e = c.get("entry_px").cloned().unwrap_or(Value::Null);
            let (pnl, pnl_usd) = if truthy(&e) { (f(p / num(&e) - 1.0), f(sh * (p - num(&e)))) } else { (Value::Null, Value::Null) };
            positions.push(json!({"book": "core", "book_name": names["core"], "currency": "USD", "ticker": t, "shares": c["shares"],
                                  "price": f(p), "value": f(sh * p), "entry": e, "pnl": pnl, "pnl_usd": pnl_usd, "stop": null,
                                  "since": c.get("entry_date").cloned().unwrap_or(Value::Null), "price_date": pdate}));
        }
        for t in state["sleeves"].as_array().into_iter().flatten() {
            let tk = common::s(t, "ticker");
            let (p, pdate) = close_of(tk)?;
            let cur = s["universe"].get(tk).and_then(|u| u["ibkr"]["currency"].as_str()).ok_or(format!("KeyError: '{tk}'"))?;
            let r = match cur {
                "USD" => 1.0,
                "EUR" => usd_eur.unwrap_or(1.0),
                _ => 1.0,
            };
            let sh = num(&t["shares"]);
            v += sh * p * r;
            let b = t.get("book").and_then(Value::as_str).unwrap_or("sleeve").to_string();
            let ep = num(&t["entry_px"]);
            positions.push(json!({"book": b, "book_name": names.get(&b).cloned().unwrap_or(json!(b)), "currency": cur, "ticker": tk,
                                  "shares": t["shares"], "price": f(p), "value": f(sh * p * r), "entry": t["entry_px"],
                                  "pnl": f(p / ep - 1.0), "pnl_usd": f(sh * (p - ep) * r), "stop": t["stop_px"],
                                  "since": t["entry_date"], "price_date": pdate}));
        }
        value = if state["cash"].is_i64() && positions.is_empty() { state["cash"].clone() } else { f(v) };
    }
    let trades: Vec<Value> = csv_rows(&ctx.logs("trades.csv"), Some(50));

    let sl = &s["sleeves"];
    let slots = (num(&sl["total_weight"]) / num(&sl["slot_weight"])).round_ties_even() as i64;
    let pause = ctx.root.join("PAUSE");
    let last_cmd = |c: &str| real.iter().rev().find(|r| r["cmd"] == c).map(|r| r["at"].clone()).unwrap_or(Value::Null);
    let readiness_runs = json_lines(&tail(&ctx.logs("runs.jsonl"), 3000))?;
    let equity: Vec<Value> = real.iter().filter(|r| r["cmd"] == "evening" && truthy(r.get("equity").unwrap_or(&Value::Null)))
        .map(|r| json!([r["day"], r["equity"]])).collect();
    let watch = ctx.logs("watchlist.json");
    let bh = json_lines(&tail(&ctx.logs("bots/history.jsonl"), 60))?;
    let alerts = tail(&ctx.logs("alerts.log"), 15);
    let n = runs.len();
    let backtest = cached("bt", 3600.0, || backtest_curve(ctx).map_err(Value::String).unwrap_or_else(|e| json!({"__error": e})));
    if let Some(e) = backtest.get("__error") {
        return Err(py_str(e));
    }
    let watchlist = if watch.exists() { load_json(&watch)? } else { json!({}) };
    let bots_v = bots_list(ctx, &s, &common::today(&now))?;
    let groups = crate::charts::groups(ctx, &s, &state)?;
    let ready = crate::readiness::readiness(ctx, &s, &readiness_runs, &now)?;
    let sched = cached("sched", 60.0, scheduler);
    let tg = cached("tg", 60.0, || json!(common::notify_enabled(&ctx.root)));
    let pause_reason = if pause.exists() { crate::read_text_py(&pause).unwrap_or_default().trim().to_string() } else { String::new() };
    let last_runs: Vec<Value> = runs[n.saturating_sub(15)..].iter().map(brief).rev().collect();
    let pending = if state.is_null() { json!([]) } else { state["pending"].clone() };
    let plans = json!({"evening": ctx.read("plan_evening.json", Value::Null), "us_evening": ctx.read("plan_us_evening.json", Value::Null)});
    let settings = json!({"core_weight": s["core"]["weight"], "slots": slots,
                          "us_evening_after": s["bot"].get("us_evening_after").cloned().unwrap_or(Value::Null),
                          "afternoon_after": s["bot"].get("afternoon_after").cloned().unwrap_or(Value::Null),
                          "evening_after": s["bot"]["evening_after"], "morning_after": s["bot"]["morning_after"]});
    let health = json!({"scheduler": sched, "gateway": gateway_up(), "telegram": tg, "paused": pause.exists(),
                        "pause_reason": pause_reason, "last_evening": last_cmd("evening"), "last_morning": last_cmd("morning")});
    let alerts_v: Vec<String> = alerts.into_iter().rev().collect();
    let bh_v: Vec<Value> = bh.into_iter().rev().collect();
    let trades_v: Vec<Value> = trades.into_iter().rev().collect();
    let core_signal = json!({"risk": s["core"]["risk_asset"], "safe": s["core"]["safe_asset"], "prices": px});
    Ok(json!({
        "now": common::iso(&now),
        "market": market(&s, &now),
        "eur_per_usd": eur,
        "watchlist": watchlist,
        "start_cash": s["project"]["starting_cash"],
        "settings": settings,
        "health": health,
        "state": state, "value": value, "positions": positions,
        "pending": pending,
        "order_log": order_log(&real, 12),
        "bots": bots_v,
        "health_checks": ctx.read("health.json", json!({})),
        "plans": plans,
        "radar": ctx.read("radar_us.json", json!({})),
        "data_status": ctx.read("data_status.json", json!({})),
        "rules": rules(&s),
        "chart_groups": groups,
        "equity": equity,
        "runs": last_runs,
        "alerts": alerts_v,
        "review": latest_review(ctx),
        "proposals": ctx.read("bots/proposals.json", json!([])),
        "running": ctx.read("bots/running.json", Value::Null),
        "scout": ctx.read("bots/scout_ops.json", json!({})),
        "bot_history": bh_v,
        "trades": trades_v,
        "backtest": backtest,
        "readiness": ready,
        "core_signal": core_signal
    }))
}

/// /api/live: cheap, polled every few seconds by the Live tab.
pub fn live(ctx: &Ctx) -> Result<Value, String> {
    let s = tradecore::config::load_settings(&ctx.root).map_err(|e| e.to_string())?;
    let now = common::now_nl();
    let h = json_lines(&tail(&ctx.logs("bots/history.jsonl"), 25))?;
    Ok(json!({"now": common::iso(&now), "running": ctx.read("bots/running.json", Value::Null),
              "bots": bots_list(ctx, &s, &common::today(&now))?, "history": h.into_iter().rev().collect::<Vec<_>>(),
              "heart": ctx.read("bots/live.json", json!({}))}))
}

/// /api/live/day?d=YYYY-MM-DD: every bot run of one day (default today, NL) for the Live tab's timeline,
/// oldest first, plus the days the recent log covers so the page can step back. Read-only.
pub fn live_day(ctx: &Ctx, day: &str) -> Result<Value, String> {
    let now = common::now_nl();
    let today = common::today(&now);
    let ok = day.len() == 10 && day.bytes().enumerate().all(|(i, c)| if i == 4 || i == 7 { c == b'-' } else { c.is_ascii_digit() });
    let day = if day.is_empty() { today.clone() } else if ok { day.to_string() } else { return Err("bad day: use YYYY-MM-DD".into()) };
    let all = json_lines(&tail(&ctx.logs("bots/history.jsonl"), 4000))?;
    let mut days: Vec<String> = vec![];
    for x in &all {
        if let Some(d) = x.get("at").and_then(|v| v.as_str()).map(|a| a.chars().take(10).collect::<String>()) {
            if !days.contains(&d) { days.push(d); }
        }
    }
    let runs: Vec<Value> = all.into_iter().filter(|x| x.get("at").and_then(|v| v.as_str()).map_or(false, |a| a.starts_with(&day))).collect();
    Ok(json!({"now": common::iso(&now), "today": today, "day": day, "days": days, "history": runs}))
}

/// Unused helper kept for symmetry with app.read on absolute paths.
pub fn read_abs(p: &std::path::Path) -> Option<Value> {
    read_json_file(p)
}
