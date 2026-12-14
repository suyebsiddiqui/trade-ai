//! Shared helpers (src/bots/common.py, src/notify.py, bits of src/config.py): project root, Netherlands clock,
//! JSON files written exactly like Python's, lock files, the SUMMARY line, detached jobs, Telegram, HTTP via curl.
//! The HTTP client is Windows' own curl.exe (Schannel TLS), so the Rust build needs no TLS or C toolchain.
use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Timelike, Weekday};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const DONE: i32 = 0;
pub const STOPPED: i32 = 2;
pub const NOT_YET: i32 = 3;
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The project folder: $TB_ROOT, else the current folder if it holds config/settings.toml, else the first parent
/// of the executable that does (rust/target/release/tb.exe -> the project).
pub fn root() -> PathBuf {
    if let Ok(r) = std::env::var("TB_ROOT") {
        return PathBuf::from(r);
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("config").join("settings.toml").exists() {
            return cwd;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut p = exe.as_path();
        while let Some(parent) = p.parent() {
            if parent.join("config").join("settings.toml").exists() {
                return parent.to_path_buf();
            }
            p = parent;
        }
    }
    PathBuf::from(".")
}

/// config.path: project-relative path; creates the parent folder.
pub fn path(root: &Path, parts: &[&str]) -> PathBuf {
    let mut p = root.to_path_buf();
    for x in parts {
        p.push(x);
    }
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    p
}

pub fn bots_dir(root: &Path) -> PathBuf {
    let d = root.join("logs").join("bots");
    let _ = std::fs::create_dir_all(&d);
    d
}

// ---------------------------------------------------------------- clock (Europe/Amsterdam)

fn last_sunday(y: i32, m: u32) -> NaiveDate {
    let mut d = NaiveDate::from_ymd_opt(y, m, 31).unwrap();
    while d.weekday() != Weekday::Sun {
        d = d.pred_opt().unwrap();
    }
    d
}

/// The Netherlands offset at a UTC instant: summer time from the last Sunday of March 01:00 UTC to the last Sunday
/// of October 01:00 UTC.
pub fn nl_offset_at_utc(utc: NaiveDateTime) -> FixedOffset {
    let y = utc.year();
    let on = last_sunday(y, 3).and_hms_opt(1, 0, 0).unwrap();
    let off = last_sunday(y, 10).and_hms_opt(1, 0, 0).unwrap();
    FixedOffset::east_opt(if utc >= on && utc < off { 7200 } else { 3600 }).unwrap()
}

pub fn utc_now() -> NaiveDateTime {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    DateTime::from_timestamp(d.as_secs() as i64, d.subsec_nanos()).unwrap().naive_utc()
}

/// now_nl. $TB_NOW (an ISO time with offset) fixes the clock, for tests.
pub fn now_nl() -> DateTime<FixedOffset> {
    if let Ok(t) = std::env::var("TB_NOW") {
        if let Ok(d) = DateTime::parse_from_rfc3339(&t) {
            return d;
        }
    }
    let u = utc_now();
    nl_offset_at_utc(u).from_utc_datetime(&u)
}

pub fn from_timestamp_nl(secs: f64) -> DateTime<FixedOffset> {
    let u = DateTime::from_timestamp(secs.floor() as i64, ((secs.fract()) * 1e9) as u32).unwrap().naive_utc();
    nl_offset_at_utc(u).from_utc_datetime(&u)
}

/// datetime.isoformat(timespec="seconds") of an aware time: 2026-12-14T18:15:00+01:00
pub fn iso(d: &DateTime<FixedOffset>) -> String {
    d.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

/// datetime.now().isoformat(timespec="seconds"): naive local (this PC runs on Netherlands time).
pub fn local_iso() -> String {
    now_nl().naive_local().format("%Y-%m-%dT%H:%M:%S").to_string()
}

pub fn today(d: &DateTime<FixedOffset>) -> String {
    d.format("%Y-%m-%d").to_string()
}

pub fn weekday(d: &DateTime<FixedOffset>) -> u32 {
    d.weekday().num_days_from_monday()
}

pub fn hm(d: &DateTime<FixedOffset>) -> String {
    format!("{:02}:{:02}", d.hour(), d.minute())
}

pub fn mins(hhmm: &str) -> i64 {
    let (h, m) = hhmm.split_once(':').unwrap_or(("0", "0"));
    h.trim().parse::<i64>().unwrap_or(0) * 60 + m.trim().parse::<i64>().unwrap_or(0)
}

/// Seconds since a file was last changed (None if it doesn't exist).
pub fn age_secs(p: &Path) -> Option<f64> {
    let m = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(std::time::SystemTime::now().duration_since(m).map(|d| d.as_secs_f64()).unwrap_or(0.0))
}

pub fn now_ts() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

pub fn days(n: i64) -> Duration {
    Duration::days(n)
}

// ---------------------------------------------------------------- files

pub fn read_text(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

/// read_json: None when missing or not valid JSON.
pub fn read_json(p: &Path) -> Option<Value> {
    tradecore::config::parse_py_json(&std::fs::read_to_string(p).ok()?).ok()
}

pub fn read_json_or(p: &Path, default: Value) -> Value {
    read_json(p).unwrap_or(default)
}

/// Python's Path.with_suffix(suffix): state.json -> state.tmp
pub fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    p.with_file_name(format!("{stem}{suffix}"))
}

/// Write via a temporary file and rename, so readers never see half a file.
pub fn write_atomic(p: &Path, text: &str, tmp_suffix: &str) -> Result<(), String> {
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = with_suffix(p, tmp_suffix);
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    for i in 0..20 {
        match std::fs::rename(&tmp, p) {
            Ok(()) => return Ok(()),
            Err(e) if i == 19 => return Err(format!("{}: {e}", p.display())),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),   // a reader holds it open
        }
    }
    Ok(())
}

/// common.write_json: json.dumps(data, indent=1, default=str) via <name>.tmp
pub fn write_json(p: &Path, v: &Value) -> Result<(), String> {
    write_atomic(p, &crate::pyjson::dumps(v, Some(1)), ".tmp")
}

pub fn append(p: &Path, text: &str) {
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// common.summary: the one line the scheduler shows for this run.
pub fn summary(text: &str) {
    println!("SUMMARY: {text}");
    let _ = std::io::stdout().flush();
}

/// One copy of a bot at a time: <logs/bots>/<name>.lock. A lock older than max_age_s is from a crash.
pub struct BotLock(PathBuf);

impl BotLock {
    pub fn take(root: &Path, name: &str, max_age_s: f64) -> Result<BotLock, String> {
        let f = bots_dir(root).join(format!("{name}.lock"));
        Self::take_file(&f, name, max_age_s, 0.0)
    }

    /// Wait up to `wait` s for the lock (bot.py RunLock); a lock older than max_age_s is removed.
    pub fn take_file(f: &Path, name: &str, max_age_s: f64, wait: f64) -> Result<BotLock, String> {
        let t0 = now_ts();
        loop {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(f) {
                Ok(mut h) => {
                    let _ = h.write_all(std::process::id().to_string().as_bytes());
                    return Ok(BotLock(f.to_path_buf()));
                }
                Err(_) => {
                    let Some(age) = age_secs(f) else { continue };
                    if age >= max_age_s {
                        let _ = std::fs::remove_file(f);
                        continue;
                    }
                    if now_ts() - t0 > wait {
                        return Err(if wait > 0.0 {
                            "Another bot run is in progress (logs/bot.lock). Stopping.".to_string()
                        } else {
                            format!("{name} is already running ({}).", f.file_name().unwrap().to_string_lossy())
                        });
                    }
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
            }
        }
    }
}

impl Drop for BotLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// ---------------------------------------------------------------- processes

/// Is this process still running? (tasklist; never fails)
pub fn pid_alive(pid: Option<i64>) -> bool {
    let Some(pid) = pid.filter(|p| *p > 0) else { return false };
    use std::os::windows::process::CommandExt;
    Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
        .unwrap_or(false)
}

/// spawn_detached: a long job that outlives this process (breaks away from Task Scheduler's job object when it may).
pub fn spawn_detached(args: &[String], cwd: &Path, out: &Path, append_out: bool) -> Result<u32, String> {
    use std::os::windows::process::CommandExt;
    const DETACHED: u32 = 0x0000_0008;
    const NEW_GROUP: u32 = 0x0000_0200;
    const BREAKAWAY: u32 = 0x0100_0000;
    // Like Python's close_fds=True: the job must not inherit this process's own stdout / stderr, which are the
    // scheduler's capture pipes when a bot started it; the scheduler would otherwise wait for the job to end.
    no_inherit_std_handles();
    let open = || {
        std::fs::OpenOptions::new().create(true).write(true).append(append_out).truncate(!append_out).open(out)
    };
    for flags in [DETACHED | CREATE_NO_WINDOW | NEW_GROUP | BREAKAWAY, DETACHED | CREATE_NO_WINDOW | NEW_GROUP] {
        let f = open().map_err(|e| e.to_string())?;
        let f2 = f.try_clone().map_err(|e| e.to_string())?;
        match Command::new(&args[0]).args(&args[1..]).current_dir(cwd).stdin(Stdio::null()).stdout(f).stderr(f2)
            .creation_flags(flags).spawn()
        {
            Ok(c) => return Ok(c.id()),
            Err(e) if flags & BREAKAWAY == 0 => return Err(e.to_string()),
            Err(_) => continue,
        }
    }
    Err("could not start".into())
}

/// Clear the inherit flag of this process's stdin / stdout / stderr handles (they are re-opened for a child
/// explicitly when it needs them, so normal child processes are not affected).
fn no_inherit_std_handles() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(n: u32) -> isize;
        fn SetHandleInformation(h: isize, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for n in [-10i32 as u32, -11i32 as u32, -12i32 as u32] {
        unsafe {
            let h = GetStdHandle(n);
            if h != 0 && h != -1 {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// This program, for detached jobs and child bots.
pub fn me() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| "tb".into())
}

// ---------------------------------------------------------------- .env (values are never printed or logged)

/// One value from .env (python-dotenv rules: KEY=VALUE, optional `export`, quotes, # comments).
pub fn env_value(root: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(root.join(".env")).ok()?;
    let mut found = None;
    for line in text.lines() {
        let l = line.trim();
        let l = l.strip_prefix("export ").unwrap_or(l).trim_start();
        if l.starts_with('#') {
            continue;
        }
        let Some((k, v)) = l.split_once('=') else { continue };
        if k.trim() != key {
            continue;
        }
        let v = v.trim();
        let v = if (v.starts_with('"') && v.ends_with('"') && v.len() >= 2) || (v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2) {
            v[1..v.len() - 1].to_string()
        } else {
            v.split(" #").next().unwrap_or("").trim().to_string()
        };
        found = Some(v);
    }
    found.filter(|v| !v.is_empty())
}

// ---------------------------------------------------------------- HTTP (curl.exe)

pub fn curl_exe() -> String {
    let sys = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into())).join("System32").join("curl.exe");
    if sys.exists() { sys.to_string_lossy().to_string() } else { "curl".into() }
}

fn curl_quote(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Run curl with a config read from stdin (so no URL with a secret ever shows on a command line). Body bytes.
pub fn curl(config: &[(&str, String)], timeout_s: u32) -> Result<Vec<u8>, String> {
    use std::os::windows::process::CommandExt;
    let mut cfg = format!("silent\nshow-error\nlocation\nmax-time = {timeout_s}\n");
    cfg.push_str("user-agent = \"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36\"\n");
    for (k, v) in config {
        cfg.push_str(&format!("{k} = {}\n", curl_quote(v)));
    }
    let mut child = Command::new(curl_exe())
        .args(["-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    child.stdin.take().unwrap().write_all(cfg.as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("curl exit {}: {}", out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(out.stdout)
}

pub fn http_get(url: &str, timeout_s: u32) -> Result<Vec<u8>, String> {
    curl(&[("url", url.to_string())], timeout_s)
}

// ---------------------------------------------------------------- Telegram (src/notify.py)

fn tg_creds(root: &Path) -> (Option<String>, Option<String>) {
    (env_value(root, "TELEGRAM_BOT_TOKEN"), env_value(root, "TELEGRAM_CHAT_ID"))
}

pub fn notify_enabled(root: &Path) -> bool {
    let (a, b) = tg_creds(root);
    a.is_some() && b.is_some()
}

/// notify.send: never fails, never prints the token. $TB_NO_SEND=1 turns it off; $TB_NOTIFY_LOG=<file> writes the
/// messages there instead (tests).
pub fn notify(root: &Path, text: &str) -> bool {
    if let Ok(f) = std::env::var("TB_NOTIFY_LOG") {          // tests: each message as one JSON line, nothing sent
        append(Path::new(&f), &format!("{}\n", crate::pyjson::dumps(&Value::String(text.into()), None)));
        return false;
    }
    if std::env::var("TB_NO_SEND").is_ok() {
        return false;
    }
    let (Some(token), Some(chat)) = tg_creds(root) else { return false };
    let text: String = text.chars().take(4000).collect();
    let body = curl(
        &[("url", format!("https://api.telegram.org/bot{token}/sendMessage")), ("data-urlencode", format!("chat_id={chat}")),
          ("data-urlencode", format!("text={text}"))],
        15,
    );
    match body {
        Ok(b) => serde_json::from_slice::<Value>(&b).ok().and_then(|v| v["ok"].as_bool()).unwrap_or(false),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------- small JSON helpers

pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

pub fn fnum(v: &Value) -> f64 {
    tradecore::config::py_float(v).unwrap_or(f64::NAN)
}

pub fn inum(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_f64().map(|x| x as i64)).unwrap_or(0)
}

/// Python truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Python str() of a JSON scalar.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True".into() } else { "False".into() },
        Value::Number(n) => if n.is_f64() { crate::pyjson::repr(n.as_f64().unwrap()) } else { n.to_string() },
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python repr() of a JSON value (dict / list / str as Python prints them).
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => py_str_repr(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!("{{{}}}", m.iter().map(|(k, x)| format!("{}: {}", py_str_repr(k), py_repr(x))).collect::<Vec<_>>().join(", ")),
        Value::Number(n) if n.is_f64() => {
            let x = n.as_f64().unwrap();
            if x.is_nan() { "nan".into() } else { crate::pyjson::repr(x) }
        }
        other => py_str(other),
    }
}

/// repr(str): single quotes unless the text holds a ' and no ".
pub fn py_str_repr(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut o = String::new();
    o.push(q);
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if c == q => {
                o.push('\\');
                o.push(c);
            }
            c => o.push(c),
        }
    }
    o.push(q);
    o
}

// ---------------------------------------------------------------- csv.DictReader (excel dialect)

/// csv.reader rows (excel dialect: "," delimiter, '"' quoting with doubled quotes, line breaks inside quotes kept).
pub fn csv_records(text: &str) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut field) = (vec![], vec![], String::new());
    let (mut quoted, mut at_start, mut any) = (false, true, false);
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        if quoted {
            if c == '"' {
                if it.peek() == Some(&'"') {
                    it.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if at_start => {
                quoted = true;
                at_start = false;
                any = true;
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                at_start = true;
                any = true;
            }
            '\r' | '\n' => {
                if c == '\r' && it.peek() == Some(&'\n') {
                    it.next();
                }
                if any || !field.is_empty() {
                    row.push(std::mem::take(&mut field));
                }
                rows.push(std::mem::take(&mut row));
                at_start = true;
                any = false;
            }
            _ => {
                field.push(c);
                at_start = false;
                any = true;
            }
        }
    }
    if any || !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

/// csv.DictReader: the first row names the columns; empty rows are skipped; a short row's missing columns are
/// None; a long row's extra values go under the key "null" (Python: None) as a list.
pub fn csv_dicts(text: &str) -> Vec<serde_json::Map<String, Value>> {
    let mut recs = csv_records(text).into_iter();
    let head = loop {
        match recs.next() {
            Some(r) if r.is_empty() => continue,
            Some(r) => break r,
            None => return vec![],
        }
    };
    recs.filter(|r| !r.is_empty()).map(|r| {
        let mut m = serde_json::Map::new();
        for (i, k) in head.iter().enumerate() {
            m.insert(k.clone(), r.get(i).map(|v| Value::String(v.clone())).unwrap_or(Value::Null));
        }
        if r.len() > head.len() {
            m.insert("null".into(), Value::Array(r[head.len()..].iter().map(|v| Value::String(v.clone())).collect()));
        }
        m
    }).collect()
}

/// csv.DictReader over a file (no file: no rows).
pub fn read_csv_dicts(p: &Path) -> Vec<serde_json::Map<String, Value>> {
    read_text(p).map(|t| csv_dicts(&t)).unwrap_or_default()
}
