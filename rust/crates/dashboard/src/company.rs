//! /api/company?t=TICKER: the company profile for the stock page (what it does, sector, size, website).
//! Display only. Cached by src/company.py in data/company/<TICKER>.json (30 days); when the cache is missing or old the
//! dashboard runs `python -m src.company TICKER` once (Yahoo needs a crumb that yfinance handles) and serves the result.
//! An old profile is still served when a refresh fails; one fetch per ticker at a time.
use crate::Ctx;
use bots::common;
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_AGE_DAYS: i64 = 30;
const FETCH_SECS: u64 = 25;
static BUSY: Mutex<Option<HashSet<String>>> = Mutex::new(None);

pub fn valid(t: &str) -> bool {
    !t.is_empty() && t.len() <= 20 && t.chars().all(|c| c.is_ascii_alphanumeric() || ".-^=".contains(c))
}

fn path(ctx: &Ctx, t: &str) -> PathBuf {
    ctx.root.join("data").join("company").join(format!("{t}.json"))
}

fn age_days(v: &Value) -> Option<i64> {
    let d = v.get("fetched")?.as_str()?.get(..10)?;
    let d = chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()?;
    Some((common::now_nl().date_naive() - d).num_days())
}

/// Run the Python fetcher for one ticker, at most FETCH_SECS; Err with its last stderr line.
fn fetch(ctx: &Ctx, t: &str) -> Result<(), String> {
    {
        let mut g = BUSY.lock().map_err(|e| e.to_string())?;
        if !g.get_or_insert_with(HashSet::new).insert(t.to_string()) {
            return Err("already being fetched".into());
        }
    }
    let r = (|| {
        let mut cmd = std::process::Command::new(bots::tick::python());
        cmd.args(["-W", "ignore", "-m", "src.company", t]).current_dir(&ctx.root)
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(common::CREATE_NO_WINDOW);
        }
        let mut ch = cmd.spawn().map_err(|e| format!("can't start python: {e}"))?;
        let t0 = Instant::now();
        loop {
            if let Some(st) = ch.try_wait().map_err(|e| e.to_string())? {
                let mut err = String::new();
                if let Some(mut e) = ch.stderr.take() {
                    let _ = std::io::Read::read_to_string(&mut e, &mut err);
                }
                return if st.success() { Ok(()) } else {
                    Err(err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("fetch failed").to_string())
                };
            }
            if t0.elapsed() > Duration::from_secs(FETCH_SECS) {
                let _ = ch.kill();
                return Err("Yahoo did not answer in time".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    })();
    if let Ok(mut g) = BUSY.lock() {
        if let Some(s) = g.as_mut() {
            s.remove(t);
        }
    }
    r
}

/// Ok(profile) or Err((not_found, message)).
pub fn company(ctx: &Ctx, t: &str) -> Result<Value, (bool, String)> {
    if !valid(t) {
        return Err((true, format!("not a ticker: {t:?}")));
    }
    let p = path(ctx, t);
    let old = common::read_json(&p).filter(|v| v.is_object());
    if let Some(v) = &old {
        if age_days(v).is_some_and(|d| d < MAX_AGE_DAYS) {
            return Ok(v.clone());
        }
    }
    let r = fetch(ctx, t);
    if let Some(v) = common::read_json(&p).filter(|v| v.is_object()) {
        if r.is_ok() || old.is_some() {
            return Ok(v);
        }
    }
    match (r, old) {
        (_, Some(v)) => Ok(v),
        (Err(e), None) => Err((true, format!("no company profile for {t}: {e}"))),
        (Ok(()), None) => Err((true, format!("no company profile for {t}"))),
    }
}
