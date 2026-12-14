//! src/tick.py, the scheduler's decisions (pure: the caller passes the Netherlands time and the status file).
use crate::registry::{by_name, window, BotSpec, BOTS};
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

// ---------------------------------------------------------------- the runner (src/tick.py main)

use crate::common::{self, py_repr};
use serde_json::{json, Map};
use std::path::Path;

const NOT_YET_CODE: i64 = 3;

fn done_code(c: i64) -> bool {
    c == 0 || c == 2
}

/// The Python of the project (bots not ported yet run as `python -m <module>`): $TB_PYTHON, else the venv.
pub fn python() -> String {
    if let Ok(p) = std::env::var("TB_PYTHON") {
        return p;
    }
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    format!("{home}\\.venvs\\trading-new\\Scripts\\python.exe")
}

/// The command line of a bot: the ported ones (trader / guard = src.bot, scanner) run as this program, the rest as
/// Python modules.
pub fn command(b: &BotSpec) -> Vec<String> {
    let sub: Option<&[&str]> = match b.cmd[0] {
        "src.bot" => Some(&[]),
        "src.bots.scanner" => Some(&["scanner"]),
        "src.bots.live" => Some(&["live"]),
        "src.bots.watchdog" => Some(&["watchdog"]),
        "src.bots.review" => Some(&["review"]),
        "src.bots.data_bot" => Some(&["data_bot"]),
        "src.bots.radar" => Some(&["radar"]),
        "src.bots.retire" => Some(&["retire"]),
        "src.bots.scout" => Some(&["scout"]),
        "src.bots.lab" => Some(&["lab"]),
        _ => None,
    };
    if let Some(sub) = sub {
        let mut v = vec![common::me()];
        v.extend(sub.iter().chain(&b.cmd[1..]).map(|x| x.to_string()));
        return v;
    }
    let mut v = vec![python(), "-W".into(), "ignore".into(), "-m".into()];
    v.extend(b.cmd.iter().map(|x| x.to_string()));
    v
}

fn tail_chars(s: &str, n: usize) -> String {
    let c: Vec<char> = s.chars().collect();
    c[c.len().saturating_sub(n)..].iter().collect()
}

/// $TB_TICK_FAKE=<dir> (tests): bot <name> "runs" by returning the next [code, stdout, stderr] of <dir>/<name>.json
/// (the last one repeats; no file: exit 0 "SUMMARY: ok"); nothing is started.
fn fake_run(dir: &Path, name: &str) -> (i64, String, String) {
    let list: Vec<Value> = common::read_json(&dir.join(format!("{name}.json"))).and_then(|v| v.as_array().cloned()).unwrap_or_default();
    let nf = dir.join(format!("{name}.n"));
    let n: usize = common::read_text(&nf).and_then(|t| t.trim().parse().ok()).unwrap_or(0);
    let _ = std::fs::write(&nf, (n + 1).to_string());
    match list.get(n.min(list.len().saturating_sub(1))) {
        Some(x) => (x[0].as_i64().unwrap_or(0), x[1].as_str().unwrap_or("").into(), x[2].as_str().unwrap_or("").into()),
        None => (0, "SUMMARY: ok\n".into(), String::new()),     // a bot with no script: a plain success
    }
}

/// Run `args` with a timeout; (exit code, stdout, stderr), code -1 on timeout (killed).
pub fn run_with_timeout(args: &[String], cwd: &Path, timeout_s: u64) -> (i64, String, String, bool) {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let child = Command::new(&args[0]).args(&args[1..]).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped())
        .stderr(Stdio::piped()).creation_flags(common::CREATE_NO_WINDOW).spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return (1, String::new(), format!("could not start {}: {e}", args[0]), false),
    };
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let to = std::thread::spawn(move || { let mut b = vec![]; let _ = so.read_to_end(&mut b); b });
    let te = std::thread::spawn(move || { let mut b = vec![]; let _ = se.read_to_end(&mut b); b });
    let t0 = std::time::Instant::now();
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st.code().unwrap_or(1) as i64),
            Ok(None) if t0.elapsed().as_secs_f64() > timeout_s as f64 => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(_) => break Some(1),
        }
    };
    let out = String::from_utf8_lossy(&to.join().unwrap_or_default()).to_string();
    let err = String::from_utf8_lossy(&te.join().unwrap_or_default()).to_string();
    match code {
        Some(c) => (c, out, err, false),
        None => (-1, out, err, true),
    }
}

/// tick.run_bot: (exit code, summary line, output tail). logs/bots/running.json marks the bot that runs now.
pub fn run_bot(root: &Path, b: &BotSpec) -> (i64, String, String) {
    let running = common::bots_dir(root).join("running.json");
    let _ = common::write_json(&running, &json!({"bot": b.name, "title": b.title, "since": common::iso(&common::now_nl())}));
    let (code, out) = match std::env::var("TB_TICK_FAKE") {
        Ok(d) => {
            let (c, o, e) = fake_run(Path::new(&d), b.name);
            (c, o + &e)
        }
        Err(_) => {
            let (c, o, e, timed_out) = run_with_timeout(&command(b), root, b.timeout);
            if timed_out { (-1, format!("timed out after {} s", b.timeout)) } else { (c, o + &e) }
        }
    };
    let _ = std::fs::remove_file(&running);
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    let summ = lines.iter().rev().find(|l| l.starts_with("SUMMARY: ")).map(|l| l[9..].to_string())
        .unwrap_or_else(|| lines.last().map(|l| l.chars().take(200).collect()).unwrap_or_default());
    (code, summ, tail_chars(&out, 1500))
}

/// tick.record: the bot's line in logs/bots/state.json + logs/bots/history.jsonl.
pub fn record(root: &Path, st: &mut Value, b: &BotSpec, today: &str, started: &DateTime<FixedOffset>, secs: f64, code: i64, summ: &str) {
    let mut e = match st.get(b.name) {
        Some(x) if x["date"].as_str() == Some(today) => x.clone(),
        _ => json!({"date": today}),
    };
    let runs = e.get("runs").and_then(Value::as_i64).unwrap_or(0) + 1;
    let m = e.as_object_mut().unwrap();
    m.insert("done".into(), json!(done_code(code)));
    m.insert("last_code".into(), json!(code));
    m.insert("last_start".into(), json!(common::iso(started)));
    m.insert("secs".into(), crate::pyjson::f(crate::pyjson::round(secs, 1)));
    m.insert("summary".into(), json!(summ));
    m.insert("runs".into(), json!(runs));
    let line = json!({"bot": b.name, "at": m["last_start"], "secs": m["secs"], "code": code, "summary": summ});
    st.as_object_mut().unwrap().insert(b.name.into(), e);
    common::append(&common::bots_dir(root).join("history.jsonl"), &format!("{}\n", crate::pyjson::dumps(&line, None)));
}

/// tick.execute: run one bot, record it, alert a failure once.
pub fn execute(root: &Path, b: &BotSpec, st: &mut Value) {
    let now = common::now_nl();
    let today = now.format("%Y-%m-%d").to_string();
    let t0 = std::time::Instant::now();
    let (code, summ, out) = run_bot(root, b);
    record(root, st, b, &today, &now, t0.elapsed().as_secs_f64(), code, &summ);
    let e = &mut st[b.name];
    if !done_code(code) && code != NOT_YET_CODE && !common::truthy(e.get("fail_alerted").unwrap_or(&Value::Null)) {
        common::notify(root, &format!("⚠️ {} failed (exit {code}). Will retry on the next tick.\n\n{}", b.title, tail_chars(&out, 800)));
        e.as_object_mut().unwrap().insert("fail_alerted".into(), json!(true));
    }
}

fn pad(s: &str, n: usize) -> String {
    format!("{s:<n$}")
}

/// src/tick.py main(): `tb tick` (what the Task Scheduler runs), `tb tick --list`, `tb tick --run <bot>`.
pub fn tick_main(root: &Path, args: &[String]) -> Result<i32, String> {
    let (mut list, mut run) = (false, None::<String>);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--list" => list = true,
            "--run" => {
                let n = it.next().ok_or("argument --run: expected one argument")?;
                if by_name(n).is_none() {
                    return Err(format!("argument --run: invalid choice: '{n}'"));
                }
                run = Some(n.clone());
            }
            x => return Err(format!("unrecognized arguments: {x}")),
        }
    }
    let s = tradecore::config::load_settings(root).map_err(|e| e.to_string())?;
    let sf = common::bots_dir(root).join("state.json");
    let mut st = common::read_json(&sf).unwrap_or(json!({}));
    if !st.is_object() {
        st = json!({});
    }
    let now = common::now_nl();
    let today = now.format("%Y-%m-%d").to_string();
    if list {
        for b in BOTS {
            let e = st.get(b.name).cloned().unwrap_or(json!({}));
            let (a, u) = window(&s, b)?;
            let when = format!("{} {a}-{u}", if b.repeat { "every tick" } else { "once" });
            let last = if e.as_object().is_some_and(|m| !m.is_empty()) {
                let ls: Vec<char> = e.get("last_start").and_then(Value::as_str).unwrap_or("").chars().collect();
                let sl: String = ls[5.min(ls.len())..16.min(ls.len())].iter().collect();
                format!("{sl} exit {}: {}", py_repr(e.get("last_code").unwrap_or(&Value::Null)),
                        common::py_str(e.get("summary").unwrap_or(&json!(""))))
            } else {
                "never".into()
            };
            let needs = if b.needs.is_empty() { "-".to_string() } else { b.needs.join(",") };
            println!("{} {} needs {} | {last}", pad(b.name, 10), pad(&when, 24), pad(&needs, 8));
        }
        return Ok(0);
    }
    if let Some(n) = run {
        execute(root, by_name(&n).unwrap(), &mut st);
        common::write_json(&sf, &st)?;
        println!("{}", py_repr(&st[n.as_str()]));
        return Ok(0);
    }
    let gap = downtime(st.get("last_tick").and_then(Value::as_str), now, &s, 75)?;
    st.as_object_mut().unwrap().insert("last_tick".into(), json!(common::iso(&now)));
    if let Some(g) = &gap {
        common::append(&root.join("logs").join("alerts.log"), &format!("{} [ALERT] scheduler: {g}\n", common::iso(&now)));
        common::notify(root, &format!("⏸️ {g}"));
        common::write_json(&sf, &st)?;
    }
    let local = now.naive_local();
    if !acts_now(local, &s)? {
        common::write_json(&sf, &st)?;
        return Ok(0);
    }
    let (jobs, missed) = due(local, &st, &s)?;
    for name in &jobs {
        let b = by_name(name).unwrap();
        if !b.needs.iter().all(|n| done_today(&st, n, &today)) {
            continue;
        }
        execute(root, b, &mut st);
        common::write_json(&sf, &st)?;
    }
    for name in &missed {
        let b = by_name(name).unwrap();
        let e = match st.get(name.as_str()) {
            Some(x) if x["date"].as_str() == Some(today.as_str()) => x.clone(),
            _ => json!({}),
        };
        let why = if e.as_object().is_some_and(|m| !m.is_empty()) {
            format!("last result: exit {} ({})", py_repr(e.get("last_code").unwrap_or(&Value::Null)), common::py_str(e.get("summary").unwrap_or(&json!(""))))
        } else {
            "never started (PC off/asleep?)".to_string()
        };
        let mut text = format!("⏰ {} did not complete today ({today}); {why}.", b.title);
        if name.starts_with("trader") {
            text += " No orders were queued for the next open.";
        }
        common::notify(root, &text);
        let m = st.as_object_mut().unwrap();
        if !m.contains_key("missed_alerted") {
            m.insert("missed_alerted".into(), Value::Object(Map::new()));
        }
        m["missed_alerted"].as_object_mut().ok_or("missed_alerted is not a dict")?.insert(name.clone(), json!(today));
    }
    let strs = |v: &[String]| py_repr(&json!(v));
    let mut line = format!("{} ran {}", common::local_iso(), if jobs.is_empty() { "nothing".into() } else { strs(&jobs) });
    if !missed.is_empty() {
        line += &format!(", missed {}", strs(&missed));
    }
    common::append(&root.join("logs").join("tick.log"), &format!("{line}\n"));
    common::write_json(&sf, &st)?;
    Ok(0)
}
