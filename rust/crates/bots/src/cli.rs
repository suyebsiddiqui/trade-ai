//! The bot program (src/bot.py `main()`): `tb evening | us-evening | now | morning | trim-core | watch | status |
//! pause | resume` with `--dry-run`, `--offline`, `--asof YYYY-MM-DD`, `--cached`. Same gates, same exit codes
//! (0 done, 2 stopped, 3 not yet; 1 = Python's SystemExit / crash), same logs/bot.log lines, same SUMMARY line,
//! same logs/runs.jsonl record and the same phone message.
//!
//! Broker: `--offline` builds the fake account from the state exactly like Python's `connect()`. The IBKR paper
//! connection is phase 8: until then a run without `--offline` refuses to start (exit 1, nothing sent). Live mode
//! is never opened by Rust (house rule 2): `broker.mode = "live"` refuses too.
use crate::bot::{self, Rt, EXIT_NOT_YET, EXIT_STOPPED};
use crate::common::{self, fnum, inum, py_str, truthy};
use crate::pyjson;
use broker::{Broker, FakeBroker, OpenOrder};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, Timelike};
use decide::pyfmt::comma0;
use serde_json::{json, Value};
use std::collections::HashMap;
use tradecore::bars::Panel;

pub const USAGE: &str = "usage: tb {evening,us-evening,now,morning,trim-core,watch,status,pause,resume} [--dry-run] [--offline] [--asof ASOF] [--cached]";

#[derive(Debug, Default, Clone)]
pub struct Args {
    pub cmd: String,
    pub dry_run: bool,
    pub offline: bool,
    pub asof: Option<String>,
    pub cached: bool,
}

/// argparse: Err(message) = exit 2 with the usage line.
pub fn parse(args: &[String]) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = args.iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "--dry-run" => a.dry_run = true,
            "--offline" => a.offline = true,
            "--cached" => a.cached = true,
            "--asof" => a.asof = Some(it.next().ok_or("argument --asof: expected one argument")?.clone()),
            s if s.starts_with("--asof=") => a.asof = Some(s[7..].to_string()),
            s if s.starts_with('-') => return Err(format!("unrecognized arguments: {s}")),
            s if a.cmd.is_empty() => {
                if !["evening", "us-evening", "now", "morning", "trim-core", "watch", "status", "pause", "resume"].contains(&s) {
                    return Err(format!("argument cmd: invalid choice: '{s}'"));
                }
                a.cmd = s.to_string();
            }
            s => return Err(format!("unrecognized arguments: {s}")),
        }
    }
    if a.cmd.is_empty() {
        return Err("the following arguments are required: cmd".into());
    }
    Ok(a)
}

// ---------------------------------------------------------------- prices

/// data.download into data/<folder>/<key>.csv (Yahoo daily bars, see crate::yahoo). A failure keeps the old file
/// and the callers fall back to it, exactly as Python does when Yahoo is down.
pub fn download(rt: &Rt, key: &str, yahoo: &str, start: &str, folder: &str) -> Result<(), String> {
    crate::yahoo::download(&rt.data, key, yahoo, start, folder).map(|_| ())
}

fn live_file(rt: &Rt, key: &str) -> std::path::PathBuf {
    rt.data.join("data").join("live").join(format!("{key}.csv"))
}

fn yahoo(s: &Value, key: &str) -> String {
    s["universe"].get(key).and_then(|u| u["yahoo"].as_str()).unwrap_or(key).to_string()
}

/// bot.fresh_panel: download every key into data/live (a failure keeps the saved copy), then the outer panel.
pub fn fresh_panel(rt: &Rt, s: &Value, keys: &[String]) -> Result<Panel, String> {
    let keys: Vec<String> = if keys.is_empty() { s["universe"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default() } else { keys.to_vec() };
    let start = s["data"]["download_start"].as_str().unwrap_or("").to_string();
    let failed: Vec<Value> = keys.iter().filter(|k| download(rt, k, &yahoo(s, k), &start, "live").is_err()).map(|k| json!(k)).collect();
    if !failed.is_empty() {
        bot::log(rt, &format!("price download failed for {}; using the last saved copy", common::py_repr(&Value::Array(failed))), "ALERT");
    }
    tradecore::bars::load_panel(&rt.data, &keys, true, "live")
}

/// bot.live_panel: the prices the data bot saved (no network); a ticker with no saved file is downloaded.
pub fn live_panel(rt: &Rt, s: &Value, keys: &[String]) -> Result<Panel, String> {
    let start = s["data"]["download_start"].as_str().unwrap_or("").to_string();
    for k in keys {
        if !live_file(rt, k).exists() {
            let _ = download(rt, k, &yahoo(s, k), &start, "live");
        }
    }
    let have: Vec<String> = keys.iter().filter(|k| live_file(rt, k).exists()).cloned().collect();
    tradecore::bars::load_panel(&rt.data, &have, true, "live")
}

/// bot.fx_rates: USD per 1 unit of every non-USD currency the bot trades; cached = the saved rate.
pub fn fx_rates(rt: &Rt, s: &Value, cached: bool) -> Result<Vec<(String, f64)>, String> {
    let mut curs: Vec<String> = s["universe"].as_object().ok_or("universe")?.values()
        .map(|u| u["ibkr"]["currency"].as_str().unwrap_or("").to_string()).filter(|c| c != "USD").collect();
    curs.sort();
    curs.dedup();
    let mut out = vec![];
    for cur in curs {
        let key = format!("FX_{cur}USD");
        if !cached || !live_file(rt, &key).exists() {
            let _ = download(rt, &key, &format!("{cur}USD=X"), "2024-01-01", "live");
        }
        let b = tradecore::bars::load(&rt.data, "live", &key)?;
        let x = b.cols[3].iter().rev().copied().find(|x| !x.is_nan()).ok_or("IndexError: single positional indexer is out-of-bounds")?;
        out.push((cur, x));
    }
    Ok(out)
}

/// The first `n` rows of a panel (df.loc[:day], df.loc[df.index < today]).
fn head(panel: &Panel, n: usize) -> Panel {
    Panel {
        dates: panel.dates[..n].to_vec(),
        keys: panel.keys.clone(),
        fields: panel.fields.iter().map(|(f, cols)| (f.clone(), cols.iter().map(|c| c[..n].to_vec()).collect())).collect(),
    }
}

/// panel["close"].ffill().loc[day].dropna(): the fake account's marks.
fn marks_at(panel: &Panel, gi: usize) -> Vec<(String, f64)> {
    let close = &panel.fields["close"];
    panel.keys.iter().enumerate().filter_map(|(j, k)| (0..=gi).rev().map(|i| close[j][i]).find(|x| !x.is_nan()).map(|x| (k.clone(), x))).collect()
}

// ---------------------------------------------------------------- broker

/// bot.connect: the offline fake account built from the state; IBKR paper is phase 8 (refused for now).
pub fn connect(s: &Value, offline: bool, state: &Value, fx: &[(String, f64)]) -> Result<Box<dyn Broker>, String> {
    connect_with(&common::root(), s, offline, state, fx, None, false, 0)
}

/// `tb ibkr-snapshot [client offset]`: a READ-ONLY connection (every client's open orders, no orders placed) that
/// prints positions, other positions, open orders and the last 7 days' executions as JSON, for comparing the Rust
/// client with Python's IBKRBroker on the real paper gateway. The account id is not printed (only its DU prefix check).
pub fn ibkr_snapshot(root: &std::path::Path, client_offset: i64) -> Result<Value, String> {
    let s = tradecore::config::load_settings(root).map_err(|e| e.to_string())?;
    if s["broker"]["mode"].as_str() != Some("paper") {
        return Err("broker.mode is not 'paper': refusing to connect".into());
    }
    let mut b = connect_with(root, &s, false, &json!({}), &[], None, true, client_offset)?;
    let oo: Vec<Value> = b.open_orders().iter().map(|o| json!([o.r#ref, o.ticker, o.action, o.qty, o.kind, o.price, o.parent])).collect();
    let ex: Vec<Value> = b.executions().iter().map(|e| json!([e.r#ref, e.ticker, e.action, e.qty, e.price, e.commission])).collect();
    let out = json!({"paper": b.account_id().starts_with("DU"), "positions": b.positions(), "other_positions": b.other_positions(),
                     "open_orders": oo, "executions": ex});
    b.close();
    Ok(out)
}

/// bot.connect with keys / readonly / client_offset (the watchdog reads with its own client id).
#[allow(clippy::too_many_arguments)]
pub fn connect_with(root: &std::path::Path, s: &Value, offline: bool, state: &Value, fx: &[(String, f64)], keys: Option<Vec<String>>,
                    readonly: bool, client_offset: i64) -> Result<Box<dyn Broker>, String> {
    if offline {
        let mut b = FakeBroker { cash: fnum(&state["cash"]), fx: fx.iter().cloned().collect(), ..Default::default() };
        for (k, u) in s["universe"].as_object().ok_or("universe")? {
            let c = u["ibkr"]["currency"].as_str().unwrap_or("");
            if c != "USD" {
                b.ccy.insert(k.clone(), c.to_string());
            }
        }
        for (k, q) in bot::expected_positions(state) {
            b.pos.set(&k, q);
        }
        let zero = json!(0);
        for p in state["pending"].as_array().into_iter().flatten() {
            let r = p["ref"].as_str().unwrap_or("").to_string();
            let left = (fnum(&p["qty"]) - fnum(p.get("filled").unwrap_or(&zero))) as i64;
            b.orders.set(&r, OpenOrder { r#ref: r.clone(), ticker: common::s(p, "ticker").into(), action: common::s(p, "action").into(),
                                         qty: left, kind: "LMT".into(), price: p.get("ref_px").map(fnum).unwrap_or(0.0), parent: String::new() });
        }
        for t in state["sleeves"].as_array().into_iter().flatten() {
            let r = t["stop_ref"].as_str().ok_or("KeyError: 'stop_ref'")?.to_string();
            b.orders.set(&r, OpenOrder { r#ref: r.clone(), ticker: common::s(t, "ticker").into(), action: "SELL".into(),
                                         qty: inum(&t["shares"]), kind: "STP".into(), price: fnum(&t["stop_px"]), parent: String::new() });
        }
        return Ok(Box::new(b));
    }
    match s["broker"]["mode"].as_str() {
        Some("live") => Err("LIVE BLOCKED, nothing traded: the Rust port never trades live (house rule 2)".into()),
        Some("paper") => {
            let env = |k: &str| common::env_value(root, k);
            let (Some(host), Some(port), Some(cid)) = (env("IBKR_HOST"), env("IBKR_PORT"), env("IBKR_CLIENT_ID")) else {
                return Err("RuntimeError: .env is missing IBKR_HOST / IBKR_PORT / IBKR_CLIENT_ID".into());
            };
            let keys = keys.unwrap_or_else(|| s["universe"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default());
            let specs = keys.iter().map(|k| Ok((k.clone(), s["universe"].get(k).ok_or(format!("KeyError: '{k}'"))?["ibkr"].clone())))
                .collect::<Result<Vec<_>, String>>()?;
            let args = broker::ibkr::ConnectArgs {
                host, port: port.trim().parse().map_err(|_| "RuntimeError: IBKR_PORT is not a number".to_string())?,
                client_id: cid.trim().parse::<i64>().map_err(|_| "RuntimeError: IBKR_CLIENT_ID is not a number".to_string())? + client_offset,
                readonly, live_account: None, specs, timeout_s: 20 };
            Ok(Box::new(broker::ibkr::Ibkr::connect(&args).map_err(|e| format!("RuntimeError: {e}"))?))
        }
        _ => Err("broker.mode must be 'paper' or 'live': refusing to run".into()),
    }
}

// ---------------------------------------------------------------- state

pub fn load_state(rt: &Rt, s: &Value) -> Result<Value, String> {
    let f = rt.home.join("logs").join("state.json");
    match std::fs::read_to_string(&f) {
        Ok(t) => tradecore::config::parse_py_json(&t),
        Err(_) => Ok(bot::new_state(s)),
    }
}

/// bot.save_state: json.dumps(indent=2) via state.tmp
pub fn save_state(rt: &Rt, state: &Value) -> Result<(), String> {
    common::write_atomic(&rt.logs("state.json"), &pyjson::dumps(state, Some(2)), ".tmp")
}

// ---------------------------------------------------------------- main

fn hm_now(now: &DateTime<FixedOffset>) -> String {
    format!("{:02}:{:02}", now.hour(), now.minute())
}

fn weekend(now: &DateTime<FixedOffset>) -> bool {
    now.weekday().num_days_from_monday() >= 5
}

fn date_str(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

/// The bot program. `now` = the Netherlands time of this run. Returns the exit code; Err = Python's SystemExit /
/// exception (exit 1, message on stderr).
pub fn main_bot(rt: &Rt, a: &Args, now: DateTime<FixedOffset>) -> Result<i32, String> {
    let s = tradecore::config::load_settings(&rt.data).map_err(|e| e.to_string())?;
    let b = &s["bot"];
    if a.cmd == "pause" {
        std::fs::write(rt.pause_file(), format!("created by hand on {}\n", now.format("%Y-%m-%d %H:%M"))).map_err(|e| e.to_string())?;
        println!("Paused: no new sleeve trades. Core and exits keep running. `python -m src.bot resume` to undo.");
        return Ok(0);
    }
    if a.cmd == "resume" {
        let _ = std::fs::remove_file(rt.pause_file());
        println!("Resumed: new sleeve trades allowed from the next evening run.");
        return Ok(0);
    }
    let state = load_state(rt, &s)?;
    if a.cmd == "status" {
        println!("{}", pyjson::dumps(&state, Some(2)));
        println!("{}", if rt.pause_file().exists() { "PAUSED" } else { "not paused" });
        return Ok(0);
    }
    if a.cmd == "watch" {
        for run in ["evening", "us_evening"] {
            let p = fresh_panel(rt, &s, &bot::needed_keys(&s, &state, run))?;
            bot::write_watchlist(rt, &s, &p, &state, run)?;
        }
        println!("watchlist written: logs/watchlist.json");
        return Ok(0);
    }
    if (a.offline || a.asof.is_some()) && !a.dry_run {
        return Err("--offline / --asof are for dry runs only".into());
    }

    let _lock = common::BotLock::take_file(&rt.logs("bot.lock"), "bot", 3600.0, 180.0)?;
    let mut work = state.clone();
    let mut tag = if a.dry_run { "DRY RUN ".to_string() } else { String::new() };
    let mut msg: Vec<String> = vec![];
    let today = common::today(&now);
    let rep: Value;
    let mut code = 0;
    let (mo, mc) = (b["market_open"].as_str().unwrap_or(""), b["market_close"].as_str().unwrap_or(""));
    if a.cmd == "trim-core" {
        let hm = hm_now(&now);
        if !a.dry_run && (weekend(&now) || !(mo <= hm.as_str() && hm.as_str() < mc)) {
            bot::log(rt, &format!("trim-core needs the market open ({mo}-{mc} NL); it's {}", now.format("%a %H:%M")), "info");
            return Ok(EXIT_NOT_YET);
        }
        let tk = work["core"]["ticker"].as_str().unwrap_or("").to_string();
        let price = if tk.is_empty() {
            0.0
        } else {
            let p = fresh_panel(rt, &s, std::slice::from_ref(&tk))?;
            p.fields["close"][0].iter().rev().copied().find(|x| !x.is_nan()).ok_or("IndexError: single positional indexer is out-of-bounds")?
        };
        let mut broker = connect_with(&rt.home, &s, a.offline, &work, &[], None, false, 0)?;
        if a.offline && !tk.is_empty() {
            broker.set_marks(&[(tk.clone(), price)]);
        }
        let fx = fx_rates(rt, &s, false);
        let r = fx.and_then(|_| bot::run_trim(rt, &s, broker.as_mut(), &mut work, price, &today, a.dry_run));
        broker.close();
        let r = r?;
        let stopped = r["stopped"].as_str().map(String::from);
        let mut parts: Vec<String> = vec![];
        for x in r["orders"].as_array().into_iter().flatten().chain(r["notes"].as_array().into_iter().flatten()) {
            parts.push(x.as_str().unwrap_or("").to_string());
        }
        let text = match &stopped {
            Some(st) => format!("STOPPED: {st}"),
            None if parts.is_empty() => "nothing to do".into(),
            None => parts.join("; "),
        };
        bot::log(rt, &format!("{tag}trim-core: {text}"), if stopped.is_some() { "ALERT" } else { "info" });
        let mut lines = parts.clone();
        lines.push(stopped.clone().unwrap_or_default());
        msg.push(format!("✂️ {tag}Core trim {}\n{}", common::s(&r, "day"), lines.join("\n")));
        code = if stopped.is_some() { EXIT_STOPPED } else { 0 };
        rep = r;
    } else if ["evening", "us-evening", "now"].contains(&a.cmd.as_str()) {
        let run = if a.cmd == "us-evening" { "us_evening" } else { "evening" };
        let title = if run == "us_evening" { "US evening" } else { "Evening" };
        if a.cmd != "now" && !a.dry_run {
            let after = b[format!("{run}_after").as_str()].as_str().unwrap_or("");
            if weekend(&now) || (now.hour() as i64 * 60 + now.minute() as i64) < common::mins(after) {
                bot::log(rt, &format!("{title} run skipped: {} Netherlands time is not a weekday after {after}", now.format("%a %H:%M")), "info");
                return Ok(EXIT_NOT_YET);
            }
        }
        if a.cmd == "now" && !a.dry_run {
            let hm = hm_now(&now);
            if weekend(&now) || !(mo <= hm.as_str() && hm.as_str() < mc) {
                bot::log(rt, &format!("'now' needs the market open ({mo}-{mc} NL); it's {}. Use the evening run.", now.format("%a %H:%M")), "info");
                return Ok(EXIT_NOT_YET);
            }
        }
        let keys = bot::needed_keys(&s, &work, run);
        let mut panel = if a.cached { live_panel(rt, &s, &keys)? } else { fresh_panel(rt, &s, &keys)? };
        let fx = fx_rates(rt, &s, a.cached)?;
        let fxm: HashMap<String, f64> = fx.iter().cloned().collect();
        if a.cmd == "now" {
            let d = now.date_naive();
            let n = panel.dates.iter().filter(|x| **x < d).count();
            panel = head(&panel, n);
        }
        if let Some(asof) = &a.asof {
            let d = backtest::date(asof)?;
            let n = panel.dates.iter().filter(|x| **x <= d).count();
            panel = head(&panel, n);
        }
        let day = bot::session_day(&panel, &s, run)?;
        if a.cmd != "now" && a.asof.is_none() && day != now.date_naive() {
            bot::log(rt, &format!("{title}: no bar for today ({}); last bar {}: holiday or data not in yet. Nothing to do.",
                                  date_str(now.date_naive()), date_str(day)), "info");
            println!("SUMMARY: waiting: no {} -> {} bar yet", date_str(day), date_str(now.date_naive()));
            return Ok(EXIT_NOT_YET);
        }
        if a.cmd == "now" {
            tag += &format!("CATCH-UP (orders sent now, on the close of {}) ", day.format("%a %d %b"));
        }
        let gi = panel.dates.iter().position(|x| *x == day).ok_or("session day not in the panel")?;
        let mut broker = connect_with(&rt.home, &s, a.offline, &work, &fx, Some(bot::broker_keys(&s, &work, Some(run))), false, 0)?;
        if a.offline {
            broker.set_marks(&marks_at(&panel, gi));
        }
        let r = bot::run_evening(rt, &s, broker.as_mut(), &bot::upto(&panel, gi), &mut work, a.dry_run, run, &fxm);
        broker.close();
        let mut r = r?;
        r["fx"] = Value::Object(fx.iter().map(|(k, v)| (k.clone(), pyjson::f(*v))).collect());
        let strs = |k: &str| -> Vec<String> { r[k].as_array().into_iter().flatten().map(|x| x.as_str().unwrap_or("").to_string()).collect() };
        let (orders, notes) = (strs("orders"), strs("notes"));
        let stopped = r["stopped"].as_str().map(String::from);
        let day_s = common::s(&r, "day").to_string();
        if let Some(st) = &stopped {
            code = EXIT_STOPPED;
            bot::log(rt, &format!("{tag}{title} run STOPPED: {st}"), "ALERT");
            msg.push(format!("🛑 {tag}{title} {day_s}: bot STOPPED, nothing traded.\n{st}"));
        } else {
            let core = if truthy(&r["core_target"]) { py_str(&r["core_target"]) } else { "cash".into() };
            bot::log(rt, &format!("{tag}{} {day_s}: equity {} USD, core -> {core}, exposure after {}, {} order(s)",
                                  title.to_lowercase(), comma0(fnum(&r["equity"])), bot::pct0(fnum(&r["gross_after"])), orders.len()), "info");
            for o in &orders {
                bot::log(rt, &format!("  {o}"), "info");
            }
            let sl: Vec<String> = work["sleeves"].as_array().into_iter().flatten()
                .map(|t| format!("{} {} ({})", common::s(t, "ticker"), py_str(&t["shares"]), t.get("book").map(py_str).unwrap_or("sleeve".into()))).collect();
            let sl = if sl.is_empty() { "none".to_string() } else { sl.join(", ") };
            let mut head = format!("🌙 {tag}{title} {day_s}\nBook value: {} USD\n", comma0(fnum(&r["equity"])));
            if run == "evening" {
                head += &format!("Core holds tomorrow: {core}\n");
            }
            let ol = if orders.is_empty() { "none".to_string() } else { format!("\n• {}", orders.join("\n• ")) };
            msg.push(format!("{head}Sleeves open: {sl}\nOrders for the open: {ol}"));
        }
        for n in &notes {
            bot::log(rt, &format!("  note: {n}"), "info");
        }
        if !notes.is_empty() {
            msg.push(format!("Notes:\n• {}", notes.join("\n• ")));
        }
        println!("SUMMARY: {}", match &stopped {
            Some(st) => format!("STOPPED: {st}"),
            None => format!("{} order(s) {}, book {} USD, invested after orders {}", orders.len(),
                            if a.dry_run { "planned (dry run)" } else { "sent" }, comma0(fnum(&r["equity"])), bot::pct0(fnum(&r["gross_after"]))),
        });
        rep = r;
    } else {
        let mut broker = connect_with(&rt.home, &s, a.offline, &work, &[], Some(bot::broker_keys(&s, &work, None)), false, 0)?;
        let r = bot::run_morning(rt, &s, broker.as_mut(), &mut work, &today, a.dry_run);
        broker.close();
        let r = r?;
        let strs = |k: &str| -> Vec<String> { r[k].as_array().into_iter().flatten().map(|x| x.as_str().unwrap_or("").to_string()).collect() };
        let (fills, stops, notes) = (strs("fills"), strs("stops"), strs("notes"));
        bot::log(rt, &format!("{tag}morning check: {} fill message(s), {} stop(s) placed", fills.len(), stops.len()), "info");
        let lines: Vec<String> = fills.iter().chain(&stops).chain(&notes).cloned().collect();
        for m in &lines {
            bot::log(rt, &format!("  {m}"), if m.starts_with("ALERT") || m.starts_with("STOP filled") { "ALERT" } else { "info" });
        }
        println!("SUMMARY: {} fill(s) recorded, {} stop(s) placed, {} order(s) still open", fills.len(), stops.len(), notes.len());
        let body = if lines.is_empty() { "nothing to do".to_string() } else { format!("• {}", lines.join("\n• ")) };
        msg.push(format!("☀️ {tag}Fill check {}\n{body}", common::s(&r, "day")));
        rep = r;
    }
    let mut line = serde_json::Map::new();
    line.insert("at".into(), json!(common::iso(&now)));
    line.insert("cmd".into(), json!(a.cmd));
    line.insert("dry_run".into(), json!(a.dry_run));
    for (k, v) in rep.as_object().into_iter().flatten() {
        line.insert(k.clone(), v.clone());
    }
    common::append(&rt.logs("runs.jsonl"), &format!("{}\n", pyjson::dumps(&Value::Object(line), None)));
    if !a.dry_run {
        save_state(rt, &work)?;
        common::notify(&rt.data, &msg.join("\n\n"));
    }
    Ok(code)
}
