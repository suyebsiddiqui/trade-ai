//! src/bots/watchdog.py: every tick on weekdays, checks that everything is as the bot believes. Read-only: it never
//! places, changes or cancels anything. `tb watchdog [--offline]` (--offline skips the IBKR checks).
//! Writes logs/health.json; a new warning or problem goes to the phone once per day.
use crate::bot::{self, Rt};
use crate::cli;
use crate::common::{self, fnum, iso, py_repr, py_str, read_json_or, summary, write_json, DONE};
use chrono::{DateTime, Datelike, FixedOffset};
use decide::pyfmt::comma0;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const OK: &str = "ok";
const WARN: &str = "warn";
const BAD: &str = "bad";

struct Checks(Vec<Value>);

impl Checks {
    fn add(&mut self, name: &str, level: &str, detail: String) {
        self.0.push(json!({"name": name, "level": level, "detail": detail}));
    }
}

fn strs(v: &[String]) -> String {
    py_repr(&json!(v))
}

fn chars(s: &str, a: usize, b: usize) -> String {
    s.chars().skip(a).take(b.saturating_sub(a)).collect()
}

fn ibkr_checks(rt: &Rt, s: &Value, state: &Value, c: &mut Checks, now: &DateTime<FixedOffset>) -> Result<(), String> {
    let keys = bot::broker_keys(s, state, None);
    let mut broker = match cli::connect_with(&rt.home, s, false, state, &[], Some(keys), true, 5) {
        Ok(b) => b,
        Err(e) => {
            let e = e.strip_prefix("RuntimeError: ").unwrap_or(&e).to_string();
            c.add("IB Gateway", BAD, format!("can't connect read-only: {}. Start IB Gateway and log in (paper).", chars(&e, 0, 160)));
            return Ok(());
        }
    };
    let res = (|| -> Result<(), String> {
        c.add("IB Gateway", OK, format!("connected read-only to the paper account ({}...)", chars(&broker.account_id(), 0, 2)));
        let exp = bot::expected_positions(state);
        let got = broker.positions();
        let get = |v: &[(String, i64)], k: &str| v.iter().find(|e| e.0 == k).map_or(0, |e| e.1);
        let mut keys: Vec<String> = exp.iter().map(|e| e.0.clone()).collect();
        for (k, _) in &got {
            if !keys.contains(k) {
                keys.push(k.clone());
            }
        }
        keys.sort();         // Python iterates a set here (order changes per process): sorted is the stable choice
        let diff: Vec<String> = keys.iter().filter(|k| get(&exp, k) != get(&got, k))
            .map(|k| format!("{}: ({}, {})", common::py_str_repr(k), get(&exp, k), get(&got, k))).collect();
        let total: i64 = exp.iter().map(|e| e.1).sum();
        c.add("Positions", if diff.is_empty() { OK } else { BAD }, if diff.is_empty() {
            format!("IBKR matches the bot's books ({total} shares in {} position(s))", exp.len())
        } else {
            format!("bot vs IBKR differ (bot, IBKR): {{{}}}. The trader will refuse to trade until this is fixed.", diff.join(", "))
        });
        let other = broker.other_positions();
        if !other.is_empty() {
            c.add("Other positions", WARN, format!("the paper account also holds positions the bot doesn't manage: {}", strs(&other)));
        }
        let orders: Vec<String> = broker.open_orders().into_iter().map(|o| o.r#ref).collect();
        let guard_ran = now.weekday().num_days_from_monday() < 5
            && common::mins(&common::hm(now)) >= common::mins(s["bot"]["morning_after"].as_str().unwrap_or("")) + 30;
        let sleeves = state["sleeves"].as_array().cloned().unwrap_or_default();
        let missing: Vec<String> = sleeves.iter().filter(|t| !orders.iter().any(|r| r == common::s(t, "stop_ref")))
            .map(|t| common::s(t, "ticker").to_string()).collect();
        if !sleeves.is_empty() {
            let lvl = if missing.is_empty() { OK } else if guard_ran { BAD } else { WARN };
            c.add("Stop-losses", lvl, if missing.is_empty() {
                format!("all {} sleeve position(s) have their stop at IBKR", sleeves.len())
            } else {
                format!("no stop at IBKR for {}{}", strs(&missing), if guard_ran { "" } else { " (the morning guard will place them)" })
            });
        }
        let pending = state["pending"].as_array().cloned().unwrap_or_default();
        let lost: Vec<String> = pending.iter().map(|p| common::s(p, "ref").to_string()).filter(|r| !orders.contains(r)).collect();
        if !pending.is_empty() {
            c.add("Waiting orders", if lost.is_empty() { OK } else { WARN }, if lost.is_empty() {
                format!("{} order(s) waiting at IBKR as expected", pending.len())
            } else {
                format!("not at IBKR any more (filled or expired; the next guard run records it): {}", strs(&lost))
            });
        }
        let held: Vec<String> = exp.iter().map(|e| e.0.clone()).collect();
        let book = if held.is_empty() {
            fnum(&state["cash"])
        } else {
            let panel = tradecore::bars::load_panel(&rt.data, &held, true, "live")?;
            let last = panel.dates.len().checked_sub(1).ok_or("IndexError: single positional indexer is out-of-bounds")?;
            let px = |tk: &str| -> Result<f64, String> {
                let j = panel.keys.iter().position(|k| k == tk).ok_or(format!("KeyError: '{tk}'"))?;
                let col = &panel.fields["close"][j];
                Ok((0..=last).rev().map(|i| col[i]).find(|x| !x.is_nan()).unwrap_or(f64::NAN))
            };
            let ds = read_json_or(&rt.logs("data_status.json"), json!({}));
            let mut fx: HashMap<String, f64> = HashMap::new();
            fx.insert("USD".into(), 1.0);
            if let Some(m) = ds.get("eu").and_then(|e| e.get("fx")).and_then(|f| f.as_object()) {
                for (k, v) in m {
                    fx.insert(k.clone(), fnum(v));
                }
            }
            bot::book_equity(state, &px, s, &fx)?
        };
        match broker.net_liq_usd() {
            Err(e) => c.add("Book vs IBKR", WARN, format!("IBKR net value not available: {e}")),
            Ok(net) => {
                let ok = net >= book * 0.97;
                c.add("Book vs IBKR", if ok { OK } else { WARN }, format!("bot's book {} USD; the IBKR paper account holds {} USD in total{}",
                      comma0(book), comma0(net), if ok { "" } else { ": LESS than the bot thinks it has" }));
            }
        }
        Ok(())
    })();
    broker.close();
    res
}

fn local_checks(rt: &Rt, s: &Value, c: &mut Checks, now: &DateTime<FixedOffset>) {
    let hm = common::mins(&common::hm(now));
    let weekday = now.weekday().num_days_from_monday() < 5;
    let today = common::today(now);
    let ds = read_json_or(&rt.logs("data_status.json"), json!({}));
    for (session, run_after, label) in [("eu", "evening_after", "EU/UK"), ("us", "us_evening_after", "US")] {
        let due = weekday && hm >= common::mins(s["bot"][run_after].as_str().unwrap_or("")) + 45;
        let d = ds.get(session).cloned().unwrap_or(json!({}));
        let empty = d.as_object().map_or(true, |m| m.is_empty());
        if due && d.get("day").and_then(|x| x.as_str()) != Some(today.as_str()) {
            let last = d.get("day").map(py_str).unwrap_or("never".into());
            c.add(&format!("Data {label}"), WARN, format!("tonight's {label} prices not in yet (last: {last})"));
        } else if !empty {
            let failed = d.get("failed").filter(|f| common::truthy(f)).and_then(|f| f.as_array())
                .map(|f| format!(", failed {}", py_repr(&json!(f.iter().take(5).cloned().collect::<Vec<_>>())))).unwrap_or_default();
            c.add(&format!("Data {label}"), OK, format!("latest bars {}, {}/{} saved at {}{failed}", py_str(&d["day"]), py_str(&d["saved"]),
                  py_str(&d["tickers"]), chars(common::s(&d, "at"), 11, 16)));
        }
    }
    let st = read_json_or(&common::bots_dir(&rt.home).join("state.json"), json!({}));
    let mut failed = vec![];
    for (n, v) in st.as_object().into_iter().flatten() {
        if !v.is_object() || v.get("date").and_then(|x| x.as_str()) != Some(today.as_str()) {
            continue;
        }
        let code = v.get("last_code").cloned().unwrap_or(Value::Null);
        if !(code.is_null() || [0, 2, 3].iter().any(|k| code.as_f64() == Some(*k as f64))) {
            failed.push(format!("{n} (exit {})", py_str(&code)));
        }
    }
    c.add("Bots", if failed.is_empty() { OK } else { BAD },
          if failed.is_empty() { "no bot failed today".into() } else { format!("failed today: {}", strs(&failed)) });
    if crate::live::markets_open(s, now) {
        let h = read_json_or(&crate::live::heart(rt), json!({}));
        let alive = crate::live::alive(rt, s);
        c.add("Live executor", if alive { OK } else { WARN }, if alive {
            format!("running, {} checks, last at {}", h.get("cycles").map(py_str).unwrap_or("0".into()),
                    chars(h.get("last_cycle").and_then(|x| x.as_str()).unwrap_or("?"), 11, 16))
        } else {
            "not running while a market is open (the scheduler restarts it on its next tick)".into()
        });
    }
    let mut files = vec![rt.home.join("logs").join("bot.lock")];
    if let Ok(rd) = std::fs::read_dir(common::bots_dir(&rt.home)) {
        files.extend(rd.flatten().map(|e| e.path()).filter(|p| p.extension().map_or(false, |x| x == "lock")));
    }
    let stale: Vec<String> = files.iter().filter(|f| common::age_secs(f).map_or(false, |a| a > 3600.0))
        .map(|f| f.file_name().unwrap().to_string_lossy().to_string()).collect();
    if !stale.is_empty() {
        c.add("Lock files", WARN, format!("left over from a crash (removed automatically after 1 h): {}", strs(&stale)));
    }
    let pause = rt.pause_file();
    if pause.exists() {
        let t = std::fs::read_to_string(&pause).unwrap_or_default();
        c.add("Pause", WARN, format!("new sleeve trades PAUSED: {}", chars(t.trim(), 0, 120)));
    } else {
        c.add("Pause", OK, "new sleeve trades allowed".into());
    }
}

pub fn main(rt: &Rt, args: &[String]) -> Result<i32, String> {
    let mut offline = false;
    for a in args {
        match a.as_str() {
            "--offline" => offline = true,
            x => return Err(format!("usage: watchdog [--offline]\nwatchdog: error: unrecognized arguments: {x}")),
        }
    }
    let s = tradecore::config::load_settings(&rt.data).map_err(|e| e.to_string())?;
    let now = common::now_nl();
    let state = cli::load_state(rt, &s)?;
    let mut c = Checks(vec![]);
    {
        let _lock = common::BotLock::take(&rt.home, "watchdog", 900.0)?;
        if !offline {
            ibkr_checks(rt, &s, &state, &mut c, &now)?;
        }
        local_checks(rt, &s, &mut c, &now);
    }
    write_json(&rt.logs("health.json"), &json!({"at": iso(&now), "checks": c.0}))?;
    let sent_f = common::bots_dir(&rt.home).join("watchdog_alerted.json");
    let today = common::today(&now);
    let mut sent = Map::new();
    for (k, v) in read_json_or(&sent_f, json!({})).as_object().cloned().unwrap_or_default() {
        if v.as_str() == Some(today.as_str()) {
            sent.insert(k, v);
        }
    }
    let new: Vec<&Value> = c.0.iter().filter(|x| x["level"] != OK && !sent.contains_key(common::s(x, "name"))).collect();
    if !new.is_empty() {
        let lines: Vec<String> = new.iter().map(|x| format!("{} {}: {}", if x["level"] == BAD { "🔴" } else { "🟠" },
                                                             common::s(x, "name"), common::s(x, "detail"))).collect();
        common::notify(&rt.data, &format!("🐕 Watchdog\n{}", lines.join("\n")));
        let mut al = String::new();
        for x in &new {
            al += &format!("{} [ALERT] watchdog {}: {}\n", iso(&now), common::s(x, "name"), common::s(x, "detail"));
            sent.insert(common::s(x, "name").to_string(), json!(today));
        }
        common::append(&rt.logs("alerts.log"), &al);
    }
    write_json(&sent_f, &Value::Object(sent))?;
    let names = |lvl: &str| c.0.iter().filter(|x| x["level"] == lvl).map(|x| common::s(x, "name").to_string()).collect::<Vec<_>>();
    let (bad, warn) = (names(BAD), names(WARN));
    summary(&format!("{} ok{}{}", c.0.len() - bad.len() - warn.len(),
                     if bad.is_empty() { String::new() } else { format!(", problems: {}", bad.join(", ")) },
                     if warn.is_empty() { String::new() } else { format!(", warnings: {}", warn.join(", ")) }));
    Ok(DONE)
}
