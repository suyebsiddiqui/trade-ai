//! src/bots/live.py: the always-on executor. While a market is open (09:00-22:00 NL on weekdays) it looks at the
//! broker every bot.live_poll_seconds when the books have orders waiting or positions whose stop isn't final yet:
//! records fills, puts / moves each new position's stop under its real fill price, and re-prices ONCE a sleeve buy
//! that missed the open (gap retry). It never makes a trading decision of its own.
//!
//! `tb live` runs in the foreground until both markets have closed; `tb live --start` (scheduler) starts it in the
//! background unless it is already running. Heartbeat: logs/bots/live.json.
//!
//! Python behaviour kept on purpose (see HANDOVER "For the user"): open_time() treats only the book named "us" as
//! a 15:30 market, so us_rs / sp_rs orders count as 09:00 orders (connects in the morning; their gap retry window
//! is 09:05-10:00, before the US open, where Yahoo has no bar of today yet -> "skipped").
use crate::bot::{self, Rt};
use crate::cli;
use crate::common::{self, fnum, inum, iso, now_nl, read_json_or, summary, truthy, write_json, DONE};
use crate::pyjson::{self, repr};
use broker::Broker;
use chrono::{DateTime, Datelike, FixedOffset, Timelike};
use decide::pyfmt::{fixed, pct};
use serde_json::{json, Value};

pub fn heart(rt: &Rt) -> std::path::PathBuf {
    common::bots_dir(&rt.home).join("live.json")
}

fn bs<'a>(s: &'a Value, k: &str) -> &'a str {
    s["bot"][k].as_str().unwrap_or("")
}

/// When the market of this book opens (NL time): the "us" book 15:30, everything else 09:00 (Python as is).
pub fn open_time<'a>(s: &'a Value, book: &str) -> &'a str {
    if book == "us" { bs(s, "us_market_open") } else { bs(s, "market_open") }
}

/// New limit for a buy that missed the open, or None if the open ran too far from the planned close.
pub fn retry_price(ref_px: f64, today_open: Option<f64>, collar: f64, max_chase: f64) -> Option<f64> {
    let o = today_open.filter(|o| *o != 0.0)?;
    if o > ref_px * (1.0 + max_chase) {
        return None;
    }
    Some(o * (1.0 + collar))
}

/// The first price of today's session (Yahoo 1-minute bars, the exchange's own date).
/// Test hook: TB_LIVE_OPENS = a JSON object {ticker: open or null} answers instead of Yahoo.
pub fn todays_open(s: &Value, ticker: &str, now: &DateTime<FixedOffset>) -> Option<f64> {
    if let Ok(t) = std::env::var("TB_LIVE_OPENS") {
        let v: Value = serde_json::from_str(&t).ok()?;
        return v.get(ticker).and_then(|x| x.as_f64());
    }
    let sym = s["universe"].get(ticker).and_then(|u| u["yahoo"].as_str()).unwrap_or(ticker);
    let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?range=1d&interval=1m", sym.replace('^', "%5E"));
    let body = common::curl(&[("url", url), ("user-agent", "Mozilla/5.0".into())], 20).ok()?;
    let v: Value = serde_json::from_slice(&body).ok()?;
    let r = &v["chart"]["result"][0];
    let off = r["meta"]["gmtoffset"].as_i64().unwrap_or(0);
    let ts = r["timestamp"].as_array()?;
    let opens = r["indicators"]["quote"][0]["open"].as_array()?;
    let (t, o) = ts.iter().zip(opens).find(|(_, o)| o.as_f64().is_some())?;
    let day = chrono::DateTime::from_timestamp(t.as_i64()? + off, 0)?.date_naive();
    if day != now.date_naive() {
        return None;
    }
    o.as_f64()
}

fn market_of_book_open(s: &Value, book: &str, now: &DateTime<FixedOffset>) -> bool {
    if now.weekday().num_days_from_monday() >= 5 {
        return false;
    }
    let hm = common::hm(now);
    let (o, c) = if book == "us" { (bs(s, "us_market_open"), bs(s, "us_market_close")) } else { (bs(s, "market_open"), bs(s, "market_close")) };
    o <= hm.as_str() && hm.as_str() < c
}

/// Only connect when something can happen right now: an order waiting in a market that is open, or a position
/// whose stop isn't final yet.
pub fn needs_broker(s: &Value, state: &Value, now: &DateTime<FixedOffset>) -> bool {
    state["pending"].as_array().into_iter().flatten().any(|p| market_of_book_open(s, common::s(p, "book"), now))
        || state["sleeves"].as_array().into_iter().flatten().any(|t| !t.get("stop_final").map(truthy).unwrap_or(false))
}

pub fn gap_retries(s: &Value, broker: &mut dyn Broker, state: &mut Value, now: &DateTime<FixedOffset>,
                   price_fn: &dyn Fn(&Value, &str, &DateTime<FixedOffset>) -> Option<f64>) -> Result<Vec<String>, String> {
    let b = &s["bot"];
    let mut msgs = vec![];
    let hm = (now.hour() * 60 + now.minute()) as i64;
    let last_equity = state.get("last_equity").map(fnum).unwrap_or(0.0);
    let n = state["pending"].as_array().map_or(0, |a| a.len());
    for i in 0..n {
        let p = state["pending"][i].clone();
        if common::s(&p, "action") != "BUY" || common::s(&p, "book") == "core" || p.get("filled").map(truthy).unwrap_or(false)
            || p.get("retried").map(truthy).unwrap_or(false) {
            continue;
        }
        let since_open = hm - common::mins(open_time(s, common::s(&p, "book")));
        if !(inum(&b["retry_after_minutes"]) <= since_open && since_open <= inum(&b["retry_until_minutes"])) {
            continue;
        }
        let tk = common::s(&p, "ticker").to_string();
        let o = price_fn(s, &tk, now);
        let ref_px = p.get("ref_px").map(fnum).unwrap_or(0.0);
        let new = retry_price(ref_px, o, fnum(&b["limit_collar"]), fnum(&b["max_chase"]));
        let Some(new) = new else {
            state["pending"][i]["retried"] = json!("skipped");
            let os = o.map_or("None".to_string(), repr);
            msgs.push(format!("no retry for {tk}: opened at {os} (more than {} above the planned {}) or no open price",
                              pct(fnum(&b["max_chase"]), 0, false), fixed(ref_px, 2)));
            continue;
        };
        let lmt = broker.round_price(&tk, new, "BUY");
        let fx = p.get("fx").map(fnum).unwrap_or(1.0);
        if fnum(&p["qty"]) * lmt * fx > fnum(&s["risk"]["max_order_weight"]) * last_equity * 1.0001 {
            state["pending"][i]["retried"] = json!("skipped");
            msgs.push(format!("no retry for {tk}: at {} the order would exceed the 1% rule", repr(lmt)));
            continue;
        }
        broker.modify_limit(common::s(&p, "ref"), lmt)?;
        state["pending"][i]["retried"] = pyjson::f(lmt);
        let cur = decide::currency(s, &tk);
        let m = format!("retry {tk}: missed the open ({}); limit moved to {} {}", fixed(o.unwrap(), 2), repr(lmt),
                        if cur == "USD" { String::new() } else { cur.to_string() });
        msgs.push(m.trim_end().to_string());
    }
    Ok(msgs)
}

/// One look at the broker. Returns what happened (empty = nothing). `offline` = the fake broker built from the
/// state (tests); otherwise IBKR as the bot itself.
pub fn cycle(rt: &Rt, s: &Value, now: &DateTime<FixedOffset>, offline: bool) -> Result<Vec<String>, String> {
    let state = cli::load_state(rt, s)?;
    if !needs_broker(s, &state, now) {
        return Ok(vec![]);
    }
    let msgs;
    let rep;
    {
        let _lock = common::BotLock::take_file(&rt.logs("bot.lock"), "bot", 3600.0, 120.0)?;
        let mut state = cli::load_state(rt, s)?;
        let keys = bot::broker_keys(s, &state, None);
        let mut broker = cli::connect_with(&rt.home, s, offline, &state, &[], Some(keys), false, 0)?;
        let today = common::today(now);
        let res = (|| -> Result<(Value, Vec<String>), String> {
            let rep = bot::run_morning(rt, s, broker.as_mut(), &mut state, &today, false)?;
            let open: Vec<String> = broker.open_orders().into_iter().map(|o| o.r#ref).collect();
            for t in state["sleeves"].as_array_mut().into_iter().flatten() {
                if open.iter().any(|r| r == common::s(t, "stop_ref")) {
                    t["stop_final"] = json!(true);
                }
            }
            let mut m: Vec<String> = rep["fills"].as_array().into_iter().flatten().chain(rep["stops"].as_array().into_iter().flatten())
                .map(|x| x.as_str().unwrap_or("").to_string()).collect();
            m.extend(gap_retries(s, broker.as_mut(), &mut state, now, &todays_open)?);
            Ok((rep, m))
        })();
        broker.close();
        let (r, m) = res?;
        cli::save_state(rt, &state)?;
        rep = r;
        msgs = m;
    }
    if !msgs.is_empty() {
        for m in &msgs {
            bot::log(rt, &format!("live: {m}"), if m.starts_with("ALERT") || m.starts_with("STOP filled") { "ALERT" } else { "info" });
        }
        let nf = rep["fills"].as_array().map_or(0, |a| a.len());
        let ns = rep["stops"].as_array().map_or(0, |a| a.len());
        let line = json!({"at": iso(now), "cmd": "live", "dry_run": false, "fills": rep["fills"], "stops": rep["stops"],
                          "notes": msgs[nf + ns..]});
        common::append(&rt.logs("runs.jsonl"), &format!("{}\n", pyjson::dumps(&line, None)));
        common::notify(&rt.data, &format!("⚡ Live executor\n• {}", msgs.join("\n• ")));
    }
    Ok(msgs)
}

pub fn markets_open(s: &Value, now: &DateTime<FixedOffset>) -> bool {
    let hm = common::hm(now);
    let h = hm.as_str();
    now.weekday().num_days_from_monday() < 5
        && ((bs(s, "market_open") <= h && h < bs(s, "market_close")) || (bs(s, "us_market_open") <= h && h < bs(s, "us_market_close")))
}

/// Is the executor running? (heartbeat younger than 3 polls + 60 s and running = true)
pub fn alive(rt: &Rt, s: &Value) -> bool {
    let h = read_json_or(&heart(rt), json!({}));
    let Some(last) = h.get("last_cycle").and_then(|x| x.as_str()).and_then(|x| DateTime::parse_from_rfc3339(x).ok()) else {
        return false;
    };
    let age = (now_nl() - last).num_milliseconds() as f64 / 1000.0;
    age < 3.0 * fnum(&s["bot"]["live_poll_seconds"]) + 60.0 && h.get("running").map(truthy).unwrap_or(false)
}

fn beat(rt: &Rt, v: Value) {
    let _ = write_json(&heart(rt), &v);
}

pub fn run_forever(rt: &Rt, s: &Value) -> Result<i32, String> {
    let started = now_nl();
    let (mut events, mut cycles, mut last_msg) = (0usize, 0i64, String::new());
    let pid = std::process::id();
    loop {
        let now = now_nl();
        if !markets_open(s, &now) {
            beat(rt, json!({"running": false, "pid": pid, "started": iso(&started), "last_cycle": iso(&now), "cycles": cycles,
                            "events": events, "last": last_msg, "stopped": "markets closed"}));
            return Ok(DONE);
        }
        match cycle(rt, s, &now, false) {
            Ok(msgs) => {
                if !msgs.is_empty() {
                    events += msgs.len();
                    last_msg = format!("{} {}", common::hm(&now), msgs.last().unwrap());
                }
            }
            Err(e) if e.starts_with("Another bot run is in progress") => last_msg = format!("{} waited: {e}", common::hm(&now)),
            Err(e) => {
                let e: String = e.chars().take(150).collect();
                last_msg = format!("{} error: {e}", common::hm(&now));
                bot::log(rt, &format!("live: {last_msg}"), "ALERT");
            }
        }
        cycles += 1;
        beat(rt, json!({"running": true, "pid": pid, "started": iso(&started), "last_cycle": iso(&now_nl()), "cycles": cycles,
                        "events": events, "last": last_msg}));
        std::thread::sleep(std::time::Duration::from_secs_f64(fnum(&s["bot"]["live_poll_seconds"]).max(1.0)));
    }
}

/// For the scheduler: make sure the executor is running (start it in the background if not).
pub fn start(rt: &Rt, s: &Value) -> Result<i32, String> {
    let h = read_json_or(&heart(rt), json!({}));
    if alive(rt, s) {
        let st = common::s(&h, "started");
        let last = common::s(&h, "last");
        summary(&format!("running since {}, {} checks, {} event(s){}", st.get(11..16).unwrap_or(""), common::py_str(&h["cycles"]),
                         common::py_str(&h["events"]), if last.is_empty() { String::new() } else { format!("; last: {last}") }));
        return Ok(DONE);
    }
    let now = now_nl();
    if !markets_open(s, &now) {
        summary("markets closed: not started");
        return Ok(DONE);
    }
    let out = rt.logs("live.out");
    common::spawn_detached(&[common::me(), "live".into()], &rt.home, &out, false)?;
    beat(rt, json!({"running": true, "pid": null, "started": iso(&now), "last_cycle": iso(&now), "cycles": 0, "events": 0, "last": ""}));
    summary(&format!("started in the background{}", if h.get("running").map(truthy).unwrap_or(false) { " (it had stopped)" } else { "" }));
    Ok(DONE)
}

/// `tb live [--start | --cycle-offline]`. --cycle-offline (tests): one cycle at TB_NOW on the offline fake broker.
pub fn main(rt: &Rt, args: &[String]) -> Result<i32, String> {
    let s = tradecore::config::load_settings(&rt.data).map_err(|e| e.to_string())?;
    match args.first().map(String::as_str) {
        None => run_forever(rt, &s),
        Some("--start") => start(rt, &s),
        Some("--cycle-offline") => {
            let msgs = cycle(rt, &s, &now_nl(), true)?;
            println!("{}", pyjson::dumps(&json!(msgs), None));
            Ok(DONE)
        }
        Some(x) => Err(format!("usage: tb live [--start]\ntb live: error: unrecognized arguments: {x}")),
    }
}
