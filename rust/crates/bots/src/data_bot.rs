//! src/bots/data_bot.py: downloads tonight's prices into data/live/ so the scanner and the trader don't have to.
//! `tb data_bot eu|us`. Writes logs/data_status.json; exit 3 (try again next tick) while Yahoo doesn't have today's bar.
use crate::bot::{self, Rt};
use crate::cli;
use crate::common::{self, read_json_or, summary, write_json, DONE, NOT_YET};
use serde_json::{json, Value};

pub fn run_of(session: &str) -> Option<&'static str> {
    match session {
        "eu" => Some("evening"),
        "us" => Some("us_evening"),
        _ => None,
    }
}

pub fn main(rt: &Rt, session: &str) -> Result<i32, String> {
    let run = run_of(session).ok_or("usage: python -m src.bots.data_bot eu|us")?;
    let s = tradecore::config::load_settings(&rt.data).map_err(|e| e.to_string())?;
    let state = cli::load_state(rt, &s)?;
    let keys = bot::needed_keys(&s, &state, run);
    let pairs: Vec<(String, String)> = keys.iter().map(|k| {
        (k.clone(), s["universe"].get(k).and_then(|u| u["yahoo"].as_str()).unwrap_or(k).to_string())
    }).collect();
    let (ok, failed, fx, secs, day);
    {
        let _lock = common::BotLock::take(&rt.home, &format!("data_{session}"), 3600.0)?;
        let t0 = common::now_ts();
        let start = s["data"]["download_start"].as_str().unwrap_or("").to_string();
        (ok, failed) = crate::yahoo::download_many(&rt.data, &pairs, &start, "live");
        fx = if session == "eu" { cli::fx_rates(rt, &s, false)? } else { vec![] };
        secs = tradecore::pyfmt::round(common::now_ts() - t0, 1);
        let have: Vec<String> = keys.iter().filter(|k| ok.contains(k) || rt.data.join("data").join("live").join(format!("{k}.csv")).exists())
            .cloned().collect();
        let panel = tradecore::bars::load_panel(&rt.data, &have, true, "live")?;
        day = bot::session_day(&panel, &s, run)?;
    }
    let now = common::now_nl();
    let status = rt.logs("data_status.json");
    let mut st = read_json_or(&status, json!({}));
    if !st.is_object() {
        st = json!({});
    }
    let fxm: serde_json::Map<String, Value> = fx.iter().map(|(k, v)| (k.clone(), crate::pyjson::f(*v))).collect();
    st[session] = json!({"at": common::iso(&now), "day": day.format("%Y-%m-%d").to_string(), "tickers": keys.len(), "saved": ok.len(),
                         "failed": failed, "seconds": crate::pyjson::f(secs), "fx": fxm});
    write_json(&status, &st)?;
    let fail_txt = if failed.is_empty() { String::new() } else {
        format!(", {} failed ({}{})", failed.len(), failed.iter().take(5).cloned().collect::<Vec<_>>().join(", "),
                if failed.len() > 5 { "…" } else { "" })
    };
    let secs_s = crate::pyjson::repr(secs);
    let today = now.date_naive();
    if day != today {
        summary(&format!("{}/{} saved in {secs_s}s, but the latest bar is {day}: no {today} bar yet{fail_txt}", ok.len(), keys.len()));
        return Ok(NOT_YET);
    }
    summary(&format!("{}/{} tickers saved in {secs_s}s, bars of {day}{fail_txt}", ok.len(), keys.len()));
    Ok(DONE)
}
