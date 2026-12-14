//! The scanner bot (src/bots/scanner.py): from the prices the data bot saved, logs/watchlist.json and
//! logs/plan_<run>.json ("tonight's plan": a dry run of the trader on a copy of the books and a fake broker).
//! `tb scanner eu|us`. Never touches the broker.
use crate::bot::{self, Rt};
use crate::cli;
use crate::common;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn run_of(session: &str) -> Option<&'static str> {
    match session {
        "eu" => Some("evening"),
        "us" => Some("us_evening"),
        _ => None,
    }
}

/// scanner.plan: tonight's trader decision as a dry run on a copy of the state.
pub fn plan(rt: &Rt, s: &Value, state: &Value, panel: &tradecore::bars::Panel, run: &str, fx: &[(String, f64)]) -> Result<Value, String> {
    let mut work = state.clone();
    let day = bot::session_day(panel, s, run)?;
    let gi = panel.dates.iter().position(|x| *x == day).ok_or("session day not in the panel")?;
    let mut broker = cli::connect(s, true, &work, fx)?;
    let close = &panel.fields["close"];
    let marks: Vec<(String, f64)> = panel.keys.iter().enumerate()
        .filter_map(|(j, k)| (0..=gi).rev().map(|i| close[j][i]).find(|x| !x.is_nan()).map(|x| (k.clone(), x))).collect();
    broker.set_marks(&marks);
    let fxm: HashMap<String, f64> = fx.iter().cloned().collect();
    let rep = bot::run_evening(rt, s, broker.as_mut(), &bot::upto(panel, gi), &mut work, true, run, &fxm)?;
    let g = |k: &str| rep.get(k).cloned().unwrap_or(Value::Null);
    Ok(json!({"run": run, "day": day.format("%Y-%m-%d").to_string(), "orders": g("orders"), "notes": g("notes"),
              "stopped": g("stopped"), "equity": g("equity"), "gross_after": g("gross_after"),
              "core_target": g("core_target"), "paused": rt.pause_file().exists()}))
}

/// scanner.main
pub fn main(rt: &Rt, session: &str) -> Result<i32, String> {
    let run = run_of(session).ok_or("usage: python -m src.bots.scanner eu|us")?;
    let s = tradecore::config::load_settings(&rt.data).map_err(|e| e.to_string())?;
    let state = cli::load_state(rt, &s)?;
    let mut p = {
        let _lock = common::BotLock::take(&rt.home, &format!("scan_{session}"), 3600.0)?;
        let panel = cli::live_panel(rt, &s, &bot::needed_keys(&s, &state, run))?;
        bot::write_watchlist(rt, &s, &panel, &state, run)?;
        plan(rt, &s, &state, &panel, run, &cli::fx_rates(rt, &s, true)?)?
    };
    p["made_at"] = json!(common::iso(&common::now_nl()));
    common::write_json(&rt.logs(&format!("plan_{run}.json")), &p)?;
    let day = common::s(&p, "day").to_string();
    match p["stopped"].as_str() {
        Some(st) => common::summary(&format!("plan for {day}: the trader would STOP: {st}")),
        None => common::summary(&format!("plan for {day}: {} order(s), {} note(s); watchlist updated",
                                         p["orders"].as_array().map_or(0, Vec::len), p["notes"].as_array().map_or(0, Vec::len))),
    }
    Ok(common::DONE)
}
