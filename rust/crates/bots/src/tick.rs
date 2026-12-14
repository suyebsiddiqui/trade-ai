//! src/tick.py, the scheduler's decisions (pure: the caller passes the Netherlands time and the status file).
use crate::registry::{window, BOTS};
use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Weekday};
use serde_json::Value;

pub fn t(hhmm: &str) -> Result<NaiveTime, String> {
    NaiveTime::parse_from_str(hhmm, "%H:%M").map_err(|e| format!("bad time {hhmm}: {e}"))
}

fn weekday_ok(d: NaiveDate) -> bool {
    !matches!(d.weekday(), Weekday::Sat | Weekday::Sun)
}

fn done_today(st: &Value, name: &str, today: &str) -> bool {
    let e = &st[name];
    e["date"].as_str() == Some(today) && e["done"].as_bool().unwrap_or(false)
}

/// tick.due: (bots to run now, in order; trader/guard bots whose window ended today without success, not yet alerted).
pub fn due(now: NaiveDateTime, st: &Value, s: &Value) -> Result<(Vec<String>, Vec<String>), String> {
    let today = now.format("%Y-%m-%d").to_string();
    if !weekday_ok(now.date()) {
        return Ok((vec![], vec![]));
    }
    let (mut jobs, mut missed): (Vec<String>, Vec<String>) = (vec![], vec![]);
    let tm = now.time();
    for b in BOTS {
        let (a, u) = window(s, b)?;
        let (start, until) = (t(&a)?, t(&u)?);
        if !b.repeat && done_today(st, b.name, &today) {
            continue;
        }
        if start <= tm && tm < until {
            if b.needs.iter().all(|n| done_today(st, n, &today) || jobs.iter().any(|j| j == n)) {
                jobs.push(b.name.to_string());
            }
        } else if !b.repeat && (b.name.starts_with("trader") || b.name.starts_with("guard")) && tm >= until
            && st["missed_alerted"][b.name].as_str() != Some(&today)
        {
            missed.push(b.name.to_string());
        }
    }
    Ok((jobs, missed))
}

fn tval(s: &Value, k: &str) -> Result<NaiveTime, String> {
    t(s["bot"][k].as_str().ok_or(format!("bot.{k}"))?)
}

/// tick.market_open: EU/UK or US market open (weekday, Netherlands time).
pub fn market_open(now: NaiveDateTime, s: &Value) -> Result<bool, String> {
    let x = now.time();
    Ok(weekday_ok(now.date())
        && ((tval(s, "market_open")? <= x && x < tval(s, "market_close")?) || (tval(s, "us_market_open")? <= x && x < tval(s, "us_market_close")?)))
}

/// tick.acts_now: every start while a market is open; otherwise only on the tick_slow_minutes grid.
pub fn acts_now(now: NaiveDateTime, s: &Value) -> Result<bool, String> {
    if market_open(now, s)? {
        return Ok(true);
    }
    let slow = s["bot"].get("tick_slow_minutes").and_then(Value::as_i64).unwrap_or(30);
    let fast = s["bot"].get("tick_fast_minutes").and_then(Value::as_i64).unwrap_or(15);
    Ok((now.hour() as i64 * 60 + now.minute() as i64).rem_euclid(slow) < fast)
}

/// Europe/Amsterdam offset for a local wall time: CEST (+2) from the last Sunday of March 02:00 to the last Sunday
/// of October 03:00, else CET (+1). (The fold hour in October counts as summer time, like zoneinfo's fold=0.)
pub fn amsterdam(d: NaiveDate, x: NaiveTime) -> FixedOffset {
    let last_sunday = |m: u32| {
        let mut day = NaiveDate::from_ymd_opt(d.year(), m, 31).unwrap();
        while day.weekday() != Weekday::Sun {
            day = day.pred_opt().unwrap();
        }
        day
    };
    let local = d.and_time(x);
    let summer = local >= last_sunday(3).and_hms_opt(2, 0, 0).unwrap() && local < last_sunday(10).and_hms_opt(3, 0, 0).unwrap();
    FixedOffset::east_opt(if summer { 7200 } else { 3600 }).unwrap()
}

/// tick.downtime: if the scheduler hasn't run for a while, which trader/guard windows were missed (None = nothing).
pub fn downtime(last_tick: Option<&str>, now: DateTime<FixedOffset>, s: &Value, max_gap_min: i64) -> Result<Option<String>, String> {
    let Some(lt) = last_tick else { return Ok(None) };
    let Ok(prev) = DateTime::parse_from_rfc3339(lt).or_else(|_| DateTime::parse_from_str(lt, "%Y-%m-%dT%H:%M:%S%.f%:z")) else {
        return Ok(None);
    };
    if (now - prev).num_milliseconds() < max_gap_min * 60 * 1000 {
        return Ok(None);
    }
    let mut missed = vec![];
    let mut day = prev.date_naive();
    while day <= now.date_naive() {
        if weekday_ok(day) {
            for b in BOTS {
                if b.repeat || !(b.name.starts_with("trader") || b.name.starts_with("guard")) {
                    continue;
                }
                let (a, u) = window(s, b)?;
                let (ta, tu) = (t(&a)?, t(&u)?);
                let start = amsterdam(day, ta).from_local_datetime(&day.and_time(ta)).unwrap();
                let end = amsterdam(day, tu).from_local_datetime(&day.and_time(tu)).unwrap();
                if prev <= start && end <= now {
                    missed.push(format!("{} {}", b.title, day.format("%a %d %b")));
                }
            }
        }
        day += Duration::days(1);
    }
    if missed.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!("the scheduler did not run from {} to {} (PC off, asleep or logged out). Missed: {}. Nothing was traded in that time.",
                    prev.format("%a %d %b %H:%M"), now.format("%a %d %b %H:%M"), missed.join(", "))))
}
