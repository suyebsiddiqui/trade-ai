//! src/bots/radar.py: every 15 min in US market hours, the TESTED breakout rule (signals `breakout`) on the live
//! price, as if the market closed now. It never trades. `tb radar` writes logs/radar_us.json.
use crate::bot::Rt;
use crate::cli;
use crate::common::{self, fnum, iso, summary, write_json, DONE, NOT_YET};
use chrono::{Datelike, NaiveDate};
use decide::pyfmt::pct;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tradecore::bars::Panel;

pub const NEAR: f64 = 0.02;

/// ticker -> names of the US lists it is on (books decided at the US evening run), in books() order.
pub fn us_lists(s: &Value) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = vec![];
    for (b, c) in tradecore::config::books(s) {
        if c["run"].as_str() != Some("us_evening") {
            continue;
        }
        for tk in c["candidates"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
            match out.iter_mut().find(|e| e.0 == tk) {
                Some(e) => e.1.push(b.clone()),
                None => out.push((tk.to_string(), vec![b.clone()])),
            }
        }
    }
    out
}

/// radar.check: the breakout rule on the history before today + today's live price. Pure.
pub fn check(dates: &[NaiveDate], close: &[f64], price: f64, today: NaiveDate, params: &signals::Params) -> Result<Value, String> {
    let mut d: Vec<NaiveDate> = vec![];
    let mut c: Vec<f64> = vec![];
    for (x, y) in dates.iter().zip(close) {
        if *x < today && !y.is_nan() {
            d.push(*x);
            c.push(*y);
        }
    }
    d.push(today);
    c.push(price);
    let mut fields = BTreeMap::new();
    fields.insert("close".to_string(), vec![c.clone()]);
    let panel = Panel { dates: d, keys: vec!["X".into()], fields };
    let ctx = signals::Ctx::new(&panel);
    let sig = signals::rule(&ctx, "breakout", "X", params)?;
    let hd = params.get("high_days").and_then(|x| x.as_u64()).unwrap_or(50) as usize;
    let n = c.len();
    let hi = c[n.saturating_sub(hd)..].iter().copied().fold(f64::NAN, |a, b| if a.is_nan() || b > a { b } else { a });
    let ma200 = if n >= 200 { signals::num::mean(&c[n - 200..]) } else { f64::NAN };
    let prev = if n > 1 { c[n - 2] } else { f64::NAN };
    Ok(json!({"price": crate::pyjson::f(tradecore::pyfmt::round(price, 4)), "chg_today": crate::pyjson::f(price / prev - 1.0),
              "from_high": crate::pyjson::f(price / hi - 1.0), "high_50d": crate::pyjson::f(tradecore::pyfmt::round(hi, 4)),
              "above_200d": price > ma200, "breakout": *sig.entry.last().unwrap_or(&false)}))
}

/// Today's latest price per ticker (Yahoo daily bar of today, 8 requests at a time).
fn live_prices(s: &Value, tickers: &[String], today: NaiveDate) -> Vec<(String, f64)> {
    let got: std::sync::Mutex<Vec<(usize, f64)>> = std::sync::Mutex::new(vec![]);
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|sc| {
        for _ in 0..8 {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some(tk) = tickers.get(i) else { break };
                let sym = s["universe"].get(tk).and_then(|u| u["yahoo"].as_str()).unwrap_or(tk);
                if let Some(px) = crate::yahoo::today_close(sym, today) {
                    got.lock().unwrap().push((i, px));
                }
            });
        }
    });
    let mut g = got.into_inner().unwrap();
    g.sort_by_key(|x| x.0);
    g.into_iter().map(|(i, p)| (tickers[i].clone(), p)).collect()
}

pub fn main(rt: &Rt, _args: &[String]) -> Result<i32, String> {
    let s = tradecore::config::load_settings(&rt.data).map_err(|e| e.to_string())?;
    let now = common::now_nl();
    let b = &s["bot"];
    let hm = common::hm(&now);
    if now.weekday().num_days_from_monday() >= 5
        || !(b["us_market_open"].as_str().unwrap_or("") <= hm.as_str() && hm.as_str() < b["us_market_close"].as_str().unwrap_or("")) {
        summary("US market closed: nothing to check");
        return Ok(DONE);
    }
    let lists = us_lists(&s);
    let params = signals::sleeve_ideas().into_iter().find(|x| x.0 == "breakout").map(|x| x.1.central).ok_or("breakout")?;
    let state = cli::load_state(rt, &s)?;
    let held: Vec<String> = state["sleeves"].as_array().into_iter().flatten().map(|t| common::s(t, "ticker").to_string()).collect();
    let le = state.get("last_equity").filter(|x| common::truthy(x)).map(fnum).unwrap_or(fnum(&s["project"]["starting_cash"]));
    let max_order = s["risk"].get("max_order_weight").map(fnum).unwrap_or(1.0) * le;
    let (rows, px, secs);
    {
        let _lock = common::BotLock::take(&rt.home, "radar_us", 900.0)?;
        let t0 = common::now_ts();
        let live = rt.data.join("data").join("live");
        let have: Vec<String> = lists.iter().map(|e| e.0.clone()).filter(|tk| live.join(format!("{tk}.csv")).exists()).collect();
        let today = now.date_naive();
        px = live_prices(&s, &have, today);
        if px.is_empty() {
            summary("no live prices for today yet");
            return Ok(NOT_YET);
        }
        let mut out: Vec<Value> = vec![];
        for tk in &have {
            let Some(p) = px.iter().find(|e| &e.0 == tk).map(|e| e.1) else { continue };
            let bars = tradecore::bars::load(&rt.data, "live", tk)?;
            let r = check(&bars.dates, &bars.cols[3], p, today, &params)?;
            let brk = r["breakout"].as_bool().unwrap_or(false);
            if brk || (r["above_200d"].as_bool().unwrap_or(false) && fnum(&r["from_high"]) >= -NEAR) {
                let l = &lists.iter().find(|e| &e.0 == tk).unwrap().1;
                let mut row = serde_json::Map::new();
                row.insert("ticker".into(), json!(tk));
                for (k, v) in r.as_object().unwrap() {
                    row.insert(k.clone(), v.clone());
                }
                row.insert("trades".into(), json!(l.iter().any(|x| x == "us")));
                row.insert("held".into(), json!(held.contains(tk)));
                row.insert("too_big".into(), json!(fnum(&r["price"]) > max_order));
                row.insert("lists".into(), json!(l.iter().map(|x| if x == "us" { "Nasdaq-100 sleeve" } else { "S&P 500 (watch)" }).collect::<Vec<_>>()));
                out.push(Value::Object(row));
            }
        }
        secs = tradecore::pyfmt::round(common::now_ts() - t0, 1);
        rows = out;
    }
    let mut rows = rows;
    let key = |r: &Value| (!r["breakout"].as_bool().unwrap_or(false), !r["trades"].as_bool().unwrap_or(false), -fnum(&r["from_high"]));
    rows.sort_by(|a, b| key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal));
    let n_brk = rows.iter().filter(|r| r["breakout"].as_bool().unwrap_or(false)).count();
    write_json(&rt.logs("radar_us.json"), &json!({"at": iso(&now), "checked": px.len(), "breakouts": n_brk, "near": rows.len() - n_brk,
                                                  "near_pct": NEAR, "seconds": crate::pyjson::f(secs), "rows": rows}))?;
    let traded: Vec<String> = rows.iter().filter(|r| r["breakout"].as_bool().unwrap_or(false) && r["trades"].as_bool().unwrap_or(false)
                                                    && !r["too_big"].as_bool().unwrap_or(false))
        .map(|r| common::s(r, "ticker").to_string()).collect();
    summary(&format!("{} US stocks checked: {n_brk} breaking out now{}, {} within {}", px.len(),
                     if traded.is_empty() { String::new() } else { format!(" (tradable: {})", traded.iter().take(8).cloned().collect::<Vec<_>>().join(", ")) },
                     rows.len() - n_brk, pct(NEAR, 0, false)));
    Ok(DONE)
}
