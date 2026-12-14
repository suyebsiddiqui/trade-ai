//! `tbdash [port]` = dashboard/app.py: http://127.0.0.1:8766 (this PC only). Serves the page, /api/status,
//! /api/live, /api/strategies, /api/chart?t=TICKER, /api/company?t=TICKER and reports/*.png; the only write is approving / rejecting a scout
//! proposal (POST /api/proposal with the dashboard's own X-Bot-Dashboard header). Never serves .env, config or any
//! file by name.
use dashboard::{dumps, error_body, Ctx};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

struct Req {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn read_req(s: &mut TcpStream) -> Option<Req> {
    let mut r = BufReader::new(s.try_clone().ok()?);
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = vec![];
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).ok()? == 0 {
            break;
        }
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    // urlsplit: the path ends at '?' or '#'
    let no_frag = target.split('#').next().unwrap_or("").to_string();
    let (path, query) = match no_frag.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (no_frag, String::new()),
    };
    let mut req = Req { method, path, query, headers, body: vec![] };
    if req.method == "POST" {
        let n: usize = req.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut b = vec![0u8; n];
        r.read_exact(&mut b).ok()?;
        req.body = b;
    }
    Some(req)
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Internal Server Error",
    }
}

fn send(s: &mut TcpStream, code: u16, body: &[u8], ctype: &str) {
    let head = format!("HTTP/1.0 {code} {}\r\nServer: tbdash\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\r\n",
                       reason(code), body.len());
    let _ = s.write_all(head.as_bytes());
    let _ = s.write_all(body);
    let _ = s.flush();
}

/// parse_qs(query).get(name, [""])[0]: percent-decoding, '+' as space, blank values dropped.
fn query_value(q: &str, name: &str) -> String {
    let dec = |s: &str| -> String {
        let b = s.replace('+', " ").into_bytes();
        let mut out = vec![];
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).to_string()
    };
    for pair in q.split(['&', ';']) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if dec(k) == name && !v.is_empty() {
            return dec(v);
        }
    }
    String::new()
}

const JSON: &str = "application/json";

fn handle(ctx: &Ctx, mut s: TcpStream) {
    let Some(req) = read_req(&mut s) else { return };
    let p = req.path.as_str();
    if req.method == "POST" {
        if p != "/api/proposal" || req.header("X-Bot-Dashboard") != Some("1") {
            return send(&mut s, 403, b"{\"error\": \"forbidden\"}", JSON);
        }
        return match proposal(ctx, &req.body) {
            Ok(v) => send(&mut s, 200, dumps(&v, None).as_bytes(), JSON),
            Err(e) => send(&mut s, 400, error_body(&e).as_bytes(), JSON),
        };
    }
    if req.method != "GET" {
        return send(&mut s, 501, b"Unsupported method", "text/plain");
    }
    match p {
        "/" => match std::fs::read(ctx.root.join("dashboard").join("bot.html")) {
            Ok(b) => send(&mut s, 200, &b, "text/html; charset=utf-8"),
            Err(e) => send(&mut s, 500, error_body(&e.to_string()).as_bytes(), JSON),
        },
        // the chart engine (TradingView Lightweight Charts, Apache-2.0, vendored): this one file by its fixed name only
        "/vendor/lightweight-charts-4.2.3.js" => match std::fs::read(ctx.root.join("dashboard").join("vendor").join("lightweight-charts-4.2.3.js")) {
            Ok(b) => send(&mut s, 200, &b, "text/javascript; charset=utf-8"),
            Err(_) => send(&mut s, 404, b"not found", "text/plain"),
        },
        "/api/status" => match dashboard::status::status(ctx) {
            Ok(v) => send(&mut s, 200, dumps(&v, None).as_bytes(), JSON),
            Err(e) => send(&mut s, 500, error_body(&e).as_bytes(), JSON),
        },
        "/api/live" => match dashboard::status::live(ctx) {
            Ok(v) => send(&mut s, 200, dumps(&v, None).as_bytes(), JSON),
            Err(e) => send(&mut s, 500, error_body(&e).as_bytes(), JSON),
        },
        "/api/live/day" => match dashboard::status::live_day(ctx, &query_value(&req.query, "d")) {
            Ok(v) => send(&mut s, 200, dumps(&v, None).as_bytes(), JSON),
            Err(e) => send(&mut s, 400, error_body(&e).as_bytes(), JSON),
        },
        "/api/strategies" => {
            let r = tradecore::config::load_settings(&ctx.root).map_err(|e| e.to_string())
                .and_then(|st| dashboard::status::load_state(ctx).and_then(|state| dashboard::strategies::strategies(ctx, &st, &state)));
            match r {
                Ok(v) => send(&mut s, 200, dumps(&v, None).as_bytes(), JSON),
                Err(e) => send(&mut s, 500, error_body(&e).as_bytes(), JSON),
            }
        }
        "/api/chart" => {
            let t = query_value(&req.query, "t");
            let r = tradecore::config::load_settings(&ctx.root).map_err(|e| (false, e.to_string()))
                .and_then(|st| dashboard::status::load_state(ctx).map_err(|e| (false, e))
                    .and_then(|state| dashboard::charts::chart(ctx, &st, &t, &state)));
            match r {
                Ok(v) => send(&mut s, 200, dumps(&v, None).as_bytes(), JSON),
                Err((true, e)) => send(&mut s, 404, error_body(&e).as_bytes(), JSON),
                Err((false, e)) => send(&mut s, 500, error_body(&e).as_bytes(), JSON),
            }
        }
        "/api/company" => match dashboard::company::company(ctx, &query_value(&req.query, "t")) {
            Ok(v) => send(&mut s, 200, dumps(&v, None).as_bytes(), JSON),
            Err((true, e)) => send(&mut s, 404, error_body(&e).as_bytes(), JSON),
            Err((false, e)) => send(&mut s, 500, error_body(&e).as_bytes(), JSON),
        },
        _ => {
            if let Some(name) = p.strip_prefix("/reports/") {
                let stem = name.strip_suffix(".png").unwrap_or("");
                let ok = !stem.is_empty() && stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
                let f = ctx.root.join("reports").join(name);
                if ok && f.exists() {
                    if let Ok(b) = std::fs::read(&f) {
                        return send(&mut s, 200, &b, "image/png");
                    }
                }
            }
            send(&mut s, 404, b"not found", "text/plain")
        }
    }
}

/// The only write: approve / reject a scout proposal (logs/bots/proposals.json).
fn proposal(ctx: &Ctx, body: &[u8]) -> Result<Value, String> {
    let text = if body.is_empty() { "{}".to_string() } else { String::from_utf8_lossy(body).to_string() };
    let b: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let obj = b.as_object().ok_or(format!("'{}' object has no attribute 'get'", match &b {
        Value::Array(_) => "list", Value::String(_) => "str", Value::Number(n) if n.is_f64() => "float", Value::Number(_) => "int",
        Value::Bool(_) => "bool", _ => "NoneType" }))?;
    let pid = obj.get("id").map(bots::common::py_str).unwrap_or_default();
    let action = obj.get("action").and_then(Value::as_str).unwrap_or("");
    if action != "approve" && action != "reject" || !matches!(obj.get("action"), Some(Value::String(_))) {
        return Err("action must be approve or reject".into());
    }
    let f = ctx.logs("bots/proposals.json");
    let mut props: Vec<Value> = if f.exists() {
        dashboard::load_json(&f)?.as_array().cloned().ok_or("proposals.json is not a list")?
    } else {
        vec![]
    };
    let p = props.iter_mut().find(|x| x["id"].as_str() == Some(pid.as_str()));
    let Some(p) = p.filter(|p| p["status"] == "proposed") else { return Err("no open proposal with that id".into()) };
    p["status"] = json!(if action == "approve" { "approved" } else { "rejected" });
    let stamp = bots::common::now_nl().format("%d %b %H:%M").to_string();
    let line = stamp + if action == "approve" { " you approved it: its locked test runs on the next tick" } else { " you rejected it" };
    p["history"].as_array_mut().ok_or("KeyError: 'history'")?.push(json!(line));
    let out = p.clone();
    bots::common::write_atomic(&f, &dumps(&Value::Array(props), Some(1)), ".tmp")?;
    Ok(out)
}

pub fn main() {
    let port: u16 = std::env::args().nth(1).and_then(|p| p.parse().ok()).unwrap_or(8766);
    let ctx = Ctx { root: bots::common::root() };
    let srv = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("could not listen on 127.0.0.1:{port}: {e}");
            std::process::exit(1);
        }
    };
    println!("Bot dashboard: http://127.0.0.1:{port}   (Ctrl+C to stop)");
    for c in srv.incoming().flatten() {
        let ctx = ctx.clone();
        std::thread::spawn(move || handle(&ctx, c));
    }
}
