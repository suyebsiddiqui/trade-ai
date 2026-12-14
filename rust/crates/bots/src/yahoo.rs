//! Daily bars from Yahoo Finance, exactly as src/data.py gets them through yfinance 1.8 (`yf.download(..., start,
//! auto_adjust=True)` then `_clean`): the v8 chart API; each bar's timestamp in the exchange's time zone (with its
//! summer time), a 22:00/23:00 stamp moved to the next midnight (fix_Yahoo_dst_issue), the bar's date; when the
//! last two bars share a date the second-to-last is dropped (fix_Yahoo_returning_live_separate), duplicate dates keep
//! the first; auto_adjust (ratio = adjclose / close on open, high, low; close = adjclose); volume null -> 0; then
//! _clean: open and close present, open > 0. The CSV is what pandas' to_csv writes (repr floats, empty for NaN).
//! HTTP through curl.exe (common::curl); no crumb is needed for the chart API.
use crate::common;
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, Timelike, Weekday};
use serde_json::Value;
use std::path::Path;

fn nth_sunday(y: i32, m: u32, n: u32) -> NaiveDate {
    let mut d = NaiveDate::from_ymd_opt(y, m, 1).unwrap();
    while d.weekday() != Weekday::Sun {
        d = d.succ_opt().unwrap();
    }
    d + chrono::Duration::days(7 * (n as i64 - 1))
}

fn last_sunday(y: i32, m: u32) -> NaiveDate {
    let mut d = NaiveDate::from_ymd_opt(y, m + 1, 1).unwrap_or(NaiveDate::from_ymd_opt(y + 1, 1, 1).unwrap()).pred_opt().unwrap();
    while d.weekday() != Weekday::Sun {
        d = d.pred_opt().unwrap();
    }
    d
}

/// Seconds east of UTC of an exchange time zone at a UTC instant. EU zones (summer time from the last Sunday of
/// March 01:00 UTC to the last Sunday of October 01:00 UTC) and North American ones (second Sunday of March 02:00
/// local to the first Sunday of November 02:00 local) by rule; any other zone keeps Yahoo's current gmtoffset.
pub fn tz_offset(zone: &str, utc: NaiveDateTime, gmtoffset: i64) -> i64 {
    let y = utc.year();
    let eu = |base: i64| {
        let on = last_sunday(y, 3).and_hms_opt(1, 0, 0).unwrap();
        let off = last_sunday(y, 10).and_hms_opt(1, 0, 0).unwrap();
        base + if utc >= on && utc < off { 3600 } else { 0 }
    };
    let us = |base: i64| {
        let on = nth_sunday(y, 3, 2).and_hms_opt(0, 0, 0).unwrap() + chrono::Duration::seconds(2 * 3600 - base);
        let off = nth_sunday(y, 11, 1).and_hms_opt(0, 0, 0).unwrap() + chrono::Duration::seconds(2 * 3600 - base - 3600);
        base + if utc >= on && utc < off { 3600 } else { 0 }
    };
    match zone {
        "Europe/London" | "Europe/Dublin" | "Europe/Lisbon" => eu(0),
        "Europe/Helsinki" | "Europe/Athens" | "Europe/Riga" | "Europe/Vilnius" | "Europe/Tallinn" | "Europe/Bucharest" | "Europe/Sofia" => eu(7200),
        z if z.starts_with("Europe/") && !matches!(z, "Europe/Moscow" | "Europe/Istanbul" | "Europe/Minsk") => eu(3600),
        "America/New_York" | "America/Toronto" | "America/Detroit" => us(-5 * 3600),
        "America/Chicago" => us(-6 * 3600),
        "America/Denver" => us(-7 * 3600),
        "America/Los_Angeles" | "America/Vancouver" => us(-8 * 3600),
        _ => gmtoffset,
    }
}

/// One bar: date, open, high, low, close, volume (prices NaN when Yahoo has none).
pub type Bar = (NaiveDate, f64, f64, f64, f64, i64);

fn arr_f(v: &Value) -> Vec<f64> {
    v.as_array().map(|a| a.iter().map(|x| x.as_f64().unwrap_or(f64::NAN)).collect()).unwrap_or_default()
}

/// The chart API answer (period1 / period2 in seconds since 1970).
pub fn chart(symbol: &str, period1: i64, period2: i64, interval: &str) -> Result<Value, String> {
    chart_q(symbol, &format!("period1={period1}&period2={period2}&interval={interval}"))
}

/// The chart API answer for a query (`range=1d&interval=1d`, ...).
pub fn chart_q(symbol: &str, query: &str) -> Result<Value, String> {
    if let Ok(dir) = std::env::var("TB_YAHOO_DIR") {        // tests: recorded answers <dir>/<symbol>.json
        let t = std::fs::read_to_string(Path::new(&dir).join(format!("{symbol}.json"))).map_err(|e| format!("{symbol}: {e}"))?;
        return serde_json::from_str(&t).map_err(|e| e.to_string());
    }
    let enc: String = symbol.chars().map(|c| match c {
        'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '.' | '_' | '~' => c.to_string(),
        c => format!("%{:02X}", c as u32),
    }).collect();
    let url = format!("https://query2.finance.yahoo.com/v8/finance/chart/{enc}?{query}&includePrePost=false&events=div%2Csplits%2CcapitalGains");
    let body = common::curl(&[("url", url), ("user-agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)".into())], 30)?;
    let v: Value = serde_json::from_slice(&body).map_err(|e| format!("{symbol}: not JSON from Yahoo ({e})"))?;
    if !v["chart"]["error"].is_null() {
        return Err(format!("{symbol}: {}", v["chart"]["error"]));
    }
    Ok(v)
}

/// Daily bars from `start` (YYYY-MM-DD) to now: (the dates yfinance's history() returns, the bars after _clean).
pub fn daily(symbol: &str, start: &str) -> Result<(Vec<NaiveDate>, Vec<Bar>), String> {
    let start_d = NaiveDate::parse_from_str(start, "%Y-%m-%d").map_err(|e| e.to_string())?;
    let p1 = start_d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp() - 14 * 3600;
    let p2 = common::utc_now().and_utc().timestamp();
    let v = chart(symbol, p1, p2, "1d")?;
    Ok(parse_daily(&v, start_d))
}

/// The rows yfinance's history(auto_adjust=True, keepna=False) returns: (date, open, high, low, close, volume).
pub fn history_rows(v: &Value, start: NaiveDate) -> Vec<(NaiveDate, f64, f64, f64, f64, i64)> {
    let r = &v["chart"]["result"][0];
    let zone = r["meta"]["exchangeTimezoneName"].as_str().unwrap_or("UTC");
    let gmt = r["meta"]["gmtoffset"].as_i64().unwrap_or(0);
    let ts: Vec<i64> = r["timestamp"].as_array().map(|a| a.iter().filter_map(|x| x.as_i64()).collect()).unwrap_or_default();
    let q = &r["indicators"]["quote"][0];
    let (o, h, l, c) = (arr_f(&q["open"]), arr_f(&q["high"]), arr_f(&q["low"]), arr_f(&q["close"]));
    let vol: Vec<Option<f64>> = q["volume"].as_array().map(|a| a.iter().map(|x| x.as_f64()).collect()).unwrap_or_default();
    let adj = match r["indicators"].get("adjclose") {
        Some(a) => arr_f(&a[0]["adjclose"]),
        None => c.clone(),
    };
    let at = |a: &Vec<f64>, i: usize| a.get(i).copied().unwrap_or(f64::NAN);
    // rows sorted by time (parse_quotes: sort_index, stable)
    let mut idx: Vec<usize> = (0..ts.len()).collect();
    idx.sort_by_key(|&i| ts[i]);
    let mut rows: Vec<(NaiveDate, usize)> = idx.into_iter().map(|i| {
        let utc = DateTime::from_timestamp(ts[i], 0).unwrap().naive_utc();
        let mut local = utc + chrono::Duration::seconds(tz_offset(zone, utc, gmt));
        if local.minute() == 0 && (local.hour() == 22 || local.hour() == 23) {
            local += chrono::Duration::hours(24 - local.hour() as i64);
        }
        (local.date(), i)
    }).collect();
    if rows.len() > 1 && rows[rows.len() - 1].0 == rows[rows.len() - 2].0 {
        let n = rows.len();
        rows.remove(n - 2);
    }
    let mut hist = vec![];
    let mut seen = std::collections::HashSet::new();
    for (d, i) in rows {
        if !seen.insert(d) || d < start {
            continue;
        }
        let ratio = at(&adj, i) / at(&c, i);
        let (op, hi, lo, close) = (at(&o, i) * ratio, at(&h, i) * ratio, at(&l, i) * ratio, at(&adj, i));
        let v = vol.get(i).copied().flatten().map_or(0, |x| x as i64);
        // keepna=False: a row whose prices and volume are all NaN or 0 is not returned
        if [op, hi, lo, close].iter().all(|x| x.is_nan() || *x == 0.0) && v == 0 {
            continue;
        }
        hist.push((d, op, hi, lo, close, v));
    }
    hist
}

/// (the dates history() returns, the bars after src/data.py's _clean: open and close present, open > 0)
pub fn parse_daily(v: &Value, start: NaiveDate) -> (Vec<NaiveDate>, Vec<Bar>) {
    let rows = history_rows(v, start);
    let dates = rows.iter().map(|r| r.0).collect();
    (dates, rows.into_iter().filter(|r| !r.1.is_nan() && !r.4.is_nan() && r.1 > 0.0).collect())
}

/// radar.live_prices for one symbol: today's close (yf.download(period="1d"): the last row with a close, if it is
/// dated `today`).
pub fn today_close(symbol: &str, today: NaiveDate) -> Option<f64> {
    let v = chart_q(symbol, "range=1d&interval=1d").ok()?;
    let rows = history_rows(&v, NaiveDate::MIN);
    let last = rows.iter().rev().find(|r| !r.4.is_nan())?;
    (last.0 == today).then_some(last.4)
}



fn csv_f(x: f64) -> String {
    if x.is_nan() { String::new() } else { crate::pyjson::repr(x) }
}

/// The CSV pandas writes for the cleaned frame (index "Date"). `float_volume`: the volume column had NaN before
/// _clean (a multi-ticker download whose date union has days this ticker lacks), so pandas writes 1234.0.
pub fn to_csv(bars: &[Bar], float_volume: bool) -> String {
    let mut s = String::from("Date,Open,High,Low,Close,Volume\n");
    for b in bars {
        let v = if float_volume { crate::pyjson::repr(b.5 as f64) } else { b.5.to_string() };
        s += &format!("{},{},{},{},{},{v}\n", b.0.format("%Y-%m-%d"), csv_f(b.1), csv_f(b.2), csv_f(b.3), csv_f(b.4));
    }
    s
}

fn save(data_root: &Path, key: &str, folder: &str, bars: &[Bar], float_volume: bool) -> Result<(), String> {
    let f = data_root.join("data").join(folder).join(format!("{key}.csv"));
    common::write_atomic(&f, &to_csv(bars, float_volume), ".csv.tmp")
}

/// data.download: one key into data/<folder>/<key>.csv; Err (old file kept) when Yahoo has nothing.
pub fn download(data_root: &Path, key: &str, symbol: &str, start: &str, folder: &str) -> Result<usize, String> {
    let (_, bars) = daily(symbol, start).map_err(|e| format!("No data returned for {key} ({symbol}): {e}"))?;
    if bars.is_empty() {
        return Err(format!("No data returned for {key} ({symbol})"));
    }
    save(data_root, key, folder, &bars, false)?;
    Ok(bars.len())
}

/// data.download_many: every {key: symbol}, in chunks of 100 like yf.download (8 requests at a time);
/// (saved keys, failed keys) in the given order.
pub fn download_many(data_root: &Path, pairs: &[(String, String)], start: &str, folder: &str) -> (Vec<String>, Vec<String>) {
    let (mut ok, mut failed) = (vec![], vec![]);
    for chunk in pairs.chunks(100) {
        let got: std::sync::Mutex<Vec<(usize, Option<(Vec<NaiveDate>, Vec<Bar>)>)>> = std::sync::Mutex::new(vec![]);
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|sc| {
            for _ in 0..8 {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some((_, sym)) = chunk.get(i) else { break };
                    let r = daily(sym, start).ok();
                    got.lock().unwrap().push((i, r));
                });
            }
        });
        let mut got = got.into_inner().unwrap();
        got.sort_by_key(|x| x.0);
        let mut union = std::collections::BTreeSet::new();
        for (_, r) in &got {
            if let Some((h, _)) = r {
                union.extend(h.iter().copied());
            }
        }
        for (i, r) in got {
            let key = &chunk[i].0;
            match r {
                Some((h, bars)) if !bars.is_empty() => {
                    let float_volume = chunk.len() > 1 && h.len() != union.len();
                    if save(data_root, key, folder, &bars, float_volume).is_ok() { ok.push(key.clone()) } else { failed.push(key.clone()) }
                }
                _ => failed.push(key.clone()),
            }
        }
    }
    (ok, failed)
}

/// yf.Ticker(symbol).fast_info.last_price: the raw close of the last row of history(period="1y",
/// auto_adjust=False, keepna=True) within the last year (exchange date), else the quote's regularMarketPrice.
pub fn last_price(symbol: &str) -> Option<f64> {
    let v = chart_q(symbol, "range=1y&interval=1d").ok()?;
    let r = &v["chart"]["result"][0];
    let meta_px = || r["meta"]["regularMarketPrice"].as_f64();
    let zone = r["meta"]["exchangeTimezoneName"].as_str().unwrap_or("UTC");
    let gmt = r["meta"]["gmtoffset"].as_i64().unwrap_or(0);
    let ts: Vec<i64> = r["timestamp"].as_array().map(|a| a.iter().filter_map(|x| x.as_i64()).collect()).unwrap_or_default();
    let c = arr_f(&r["indicators"]["quote"][0]["close"]);
    let mut idx: Vec<usize> = (0..ts.len()).collect();
    idx.sort_by_key(|&i| ts[i]);
    let mut rows: Vec<(NaiveDate, usize)> = idx.into_iter().map(|i| {
        let utc = DateTime::from_timestamp(ts[i], 0).unwrap().naive_utc();
        let mut local = utc + chrono::Duration::seconds(tz_offset(zone, utc, gmt));
        if local.minute() == 0 && (local.hour() == 22 || local.hour() == 23) {
            local += chrono::Duration::hours(24 - local.hour() as i64);
        }
        (local.date(), i)
    }).collect();
    if rows.len() > 1 && rows[rows.len() - 1].0 == rows[rows.len() - 2].0 {
        let n = rows.len();
        rows.remove(n - 2);
    }
    let mut seen = std::collections::HashSet::new();
    rows.retain(|(d, _)| seen.insert(*d));
    let now = common::utc_now();
    let today = (now + chrono::Duration::seconds(tz_offset(zone, now, gmt))).date();
    let d0 = (today + chrono::Duration::days(1)).with_year(today.year() - 1)
        .unwrap_or_else(|| today + chrono::Duration::days(1) - chrono::Duration::days(365));
    let last = rows.iter().rev().find(|(d, _)| *d >= d0 && *d <= today);
    match last {
        None => meta_px(),
        Some((_, i)) => {
            let x = c.get(*i).copied().unwrap_or(f64::NAN);
            if x.is_nan() { meta_px() } else { Some(x) }
        }
    }
}
