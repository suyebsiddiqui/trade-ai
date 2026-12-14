//! src/bots/review.py: the evening review. Read-only: it never connects to IBKR and never changes the books, the
//! settings or the rules; it reads what the other bots wrote and reports what it finds.
//! `tb review [--no-send]`: reports/review/<day>.md, logs/bots/review.json (book value per day), phone digest.
use crate::bot::Rt;
use crate::cli;
use crate::common::{self, fnum, py_str, read_json_or, summary, truthy, write_json, DONE};
use crate::registry::BOTS;
use decide::pyfmt::{comma0, fixed, pct};
use serde_json::{json, Map, Value};

/// format(x, "+,.0f")
fn pcomma0(x: f64) -> String {
    let s = comma0(x);
    if s.starts_with('-') { s } else { format!("+{s}") }
}

fn chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn read_jsonl(f: &std::path::Path, day: &str) -> Vec<Value> {
    let Some(t) = common::read_text(f) else { return vec![] };
    t.lines().filter_map(|ln| tradecore::config::parse_py_json(ln).ok()).filter(|r| {
        let at = r.get("at").map(py_str).unwrap_or_default();
        at.starts_with(day) || r.get("day").and_then(|x| x.as_str()) == Some(day)
    }).collect()
}

/// csv.DictReader rows of logs/trades.csv whose exit_date is `day` (the file is written unquoted).
fn read_trades(f: &std::path::Path, day: &str) -> Vec<Map<String, Value>> {
    let Some(t) = common::read_text(f) else { return vec![] };
    let mut lines = t.lines();
    let Some(head) = lines.next() else { return vec![] };
    let cols: Vec<&str> = head.split(',').collect();
    lines.filter(|l| !l.is_empty()).map(|l| {
        let mut m = Map::new();
        for (k, v) in cols.iter().zip(l.split(',')) {
            m.insert(k.to_string(), json!(v));
        }
        m
    }).filter(|m| m.get("exit_date").and_then(|x| x.as_str()) == Some(day)).collect()
}

fn read_alerts(f: &std::path::Path, day: &str) -> Vec<String> {
    common::read_text(f).map(|t| t.lines().filter(|l| l.starts_with(day)).map(|l| l.trim().to_string()).collect()).unwrap_or_default()
}

/// The ORDER regex `^(BUY|SELL) (\d+) (\S+) LMT ([\d.]+)(?: ([A-Z]{3}))?` -> (side, qty, ticker, price, currency)
fn parse_order(line: &str) -> Option<(String, String, String, String, Option<String>)> {
    let (side, rest) = line.split_once(' ')?;
    if side != "BUY" && side != "SELL" {
        return None;
    }
    let (qty, rest) = rest.split_once(' ')?;
    if qty.is_empty() || !qty.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (tk, rest) = rest.split_once(' ')?;
    if tk.is_empty() || tk.chars().any(char::is_whitespace) {
        return None;
    }
    let rest = rest.strip_prefix("LMT ")?;
    let n = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').count();
    if n == 0 {
        return None;
    }
    let (px, after) = rest.split_at(n);
    let cur = after.strip_prefix(' ').filter(|a| a.len() >= 3 && a[..3].chars().all(|c| c.is_ascii_uppercase())).map(|a| a[..3].to_string());
    Some((side.into(), qty.into(), tk.into(), px.into(), cur))
}

/// House rules re-checked on tonight's real orders (empty = all fine).
pub fn order_checks(runs: &[Value], s: &Value) -> Result<Vec<String>, String> {
    let cap_w = fnum(&s["risk"]["max_order_weight"]);
    let max_gross = fnum(&s["bot"]["max_gross"]);
    let mut problems = vec![];
    for r in runs {
        if r.get("dry_run").map(truthy).unwrap_or(false) {
            continue;
        }
        let equity = r.get("equity").cloned().unwrap_or(Value::Null);
        let mut fx: Map<String, Value> = Map::new();
        fx.insert("USD".into(), json!(1.0));
        if let Some(m) = r.get("fx").filter(|x| truthy(x)).and_then(|x| x.as_object()) {
            for (k, v) in m {
                fx.insert(k.clone(), v.clone());
            }
        }
        for line in r.get("orders").and_then(|x| x.as_array()).into_iter().flatten() {
            let Some((side, qty, tk, px, cur)) = parse_order(line.as_str().unwrap_or("")) else { continue };
            if side != "BUY" || !truthy(&equity) {
                continue;
            }
            let pxf: f64 = px.parse().map_err(|_| format!("ValueError: could not convert string to float: '{px}'"))?;
            let rate = fx.get(cur.as_deref().unwrap_or("USD")).map(fnum).unwrap_or(1.0);
            let value = qty.parse::<f64>().unwrap_or(0.0) * pxf * rate;
            let eq = fnum(&equity);
            if value > cap_w * eq * (1.0 + fnum(&s["bot"]["limit_collar"])) + 0.01 {
                problems.push(format!("BUY {qty} {tk} is {} USD = {} of the account (rule: max {})", comma0(value), pct(value / eq, 1, false),
                                      pct(cap_w, 0, false)));
            }
        }
        let name = r.get("run").or_else(|| r.get("cmd")).map(py_str).unwrap_or("None".into());
        if let Some(g) = r.get("gross_after").filter(|g| !g.is_null()) {
            if fnum(g) > max_gross + 1e-9 {
                problems.push(format!("{name} run left {} invested (max {})", pct(fnum(g), 0, false), pct(max_gross, 0, false)));
            }
        }
        if let Some(st) = r.get("stopped").filter(|x| truthy(x)) {
            problems.push(format!("{name} run STOPPED: {}", py_str(st)));
        }
    }
    Ok(problems)
}

/// (the review as Markdown, problems found, tonight's book value). Pure.
#[allow(clippy::too_many_arguments)]
pub fn build(s: &Value, day: &str, state: &Value, runs: &[Value], trades: &[Map<String, Value>], bot_st: &Value, alerts: &[String],
             health: &Value, history: &Map<String, Value>, paused: Option<&str>) -> Result<(String, Vec<String>, Value), String> {
    let start = fnum(&s["project"]["starting_cash"]);
    let evening: Vec<&Value> = runs.iter().filter(|r| {
        let c = r.get("cmd").and_then(|x| x.as_str()).unwrap_or("");
        (c == "evening" || c == "us-evening") && r.get("equity").map_or(false, |e| !e.is_null())
    }).collect();
    let equity_v = match evening.last() {
        Some(r) => r["equity"].clone(),
        None => state.get("last_equity").cloned().unwrap_or_else(|| state["cash"].clone()),
    };
    if !equity_v.is_number() {
        return Err("TypeError: unsupported format string passed to NoneType.__format__".into());
    }
    let equity = fnum(&equity_v);
    let mut prev_days: Vec<&String> = history.keys().filter(|d| d.as_str() < day).collect();
    prev_days.sort();
    let prev = prev_days.last().map(|d| fnum(&history[d.as_str()]));
    let gross = evening.last().and_then(|r| r.get("gross_after")).filter(|g| !g.is_null()).map(fnum);

    let mut out = vec![format!("# Evening review {day}"), String::new()];
    let chg = match prev.filter(|p| *p != 0.0) {
        Some(p) => format!(", {} USD ({}) since {}", pcomma0(equity - p), pct(equity / p - 1.0, 2, true), prev_days.last().unwrap()),
        None => String::new(),
    };
    out.push("## Book".into());
    out.push(format!("- Book value {} USD{chg}", comma0(equity)));
    out.push(format!("- Since the start: {} USD ({}) on {}", pcomma0(equity - start), pct(equity / start - 1.0, 2, true), comma0(start)));
    out.push(format!("- Cash {} USD{}", comma0(fnum(&state["cash"])),
                     gross.map(|g| format!("; invested after tonight's orders {}", pct(g, 0, false))).unwrap_or_default()));
    out.push(String::new());

    out.push("## Holdings".into());
    let c = &state["core"];
    if c.get("ticker").map(truthy).unwrap_or(false) && c.get("shares").map(truthy).unwrap_or(false) {
        out.push(format!("- Core: {} {} bought {} at {}", py_str(&c["shares"]), py_str(&c["ticker"]),
                         c.get("entry_date").map(py_str).unwrap_or("?".into()), fixed(c.get("entry_px").map(fnum).unwrap_or(0.0), 2)));
    } else {
        out.push("- Core: cash".into());
    }
    let sleeves = state["sleeves"].as_array().cloned().unwrap_or_default();
    for t in &sleeves {
        out.push(format!("- {}: {} {} bought {} at {}, stop {}", t.get("book").map(py_str).unwrap_or("sleeve".into()), py_str(&t["shares"]),
                         py_str(&t["ticker"]), t.get("entry_date").map(py_str).unwrap_or("?".into()),
                         fixed(t.get("entry_px").map(fnum).unwrap_or(0.0), 2), t.get("stop_px").map(py_str).unwrap_or("?".into())));
    }
    if sleeves.is_empty() {
        out.push("- Sleeves: none open".into());
    }
    for p in state["pending"].as_array().into_iter().flatten() {
        let filled = p.get("filled").cloned().unwrap_or(json!(0));
        let left = if p["qty"].is_i64() && filled.is_i64() { json!(p["qty"].as_i64().unwrap() - filled.as_i64().unwrap()) }
                   else { json!(fnum(&p["qty"]) - fnum(&filled)) };
        out.push(format!("- Waiting at IBKR: {} {} {} ({})", py_str(&p["action"]), py_str(&left), py_str(&p["ticker"]),
                         p.get("book").map(py_str).unwrap_or_default()));
    }
    out.push(String::new());

    out.push("## Today".into());
    let list = |r: &Value, k: &str| r.get(k).and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let orders: Vec<String> = runs.iter().filter(|r| !r.get("dry_run").map(truthy).unwrap_or(false))
        .flat_map(|r| list(r, "orders")).map(|o| py_str(&o)).collect();
    let fills: Vec<String> = runs.iter().flat_map(|r| list(r, "fills")).map(|o| py_str(&o)).collect();
    let notes: Vec<String> = runs.iter().flat_map(|r| list(r, "notes")).map(|o| py_str(&o)).collect();
    if orders.is_empty() {
        out.push("- No orders sent".into());
    }
    out.extend(orders.iter().map(|o| format!("- Order sent: {o}")));
    out.extend(fills.iter().map(|f| format!("- Fill: {f}")));
    let num = |t: &Map<String, Value>, k: &str| -> f64 {
        t.get(k).and_then(|x| x.as_str()).and_then(|x| x.trim().parse::<f64>().ok()).unwrap_or(f64::NAN)
    };
    let g = |t: &Map<String, Value>, k: &str| t.get(k).map(py_str).unwrap_or_default();
    for t in trades {
        out.push(format!("- Closed: {} {} ({}) {} -> {}, {} USD ({}), {}", g(t, "shares"), g(t, "ticker"), g(t, "book"), g(t, "entry_px"),
                         g(t, "exit_px"), pcomma0(num(t, "pnl_usd")), pct(num(t, "ret"), 1, true), g(t, "why")));
    }
    let realised: f64 = trades.iter().map(|t| num(t, "pnl_usd")).sum();
    if !trades.is_empty() {
        out.push(format!("- Realised today: {} USD", pcomma0(realised)));
    }
    let mut seen: Vec<&String> = vec![];
    for n in &notes {
        if !seen.contains(&n) {
            seen.push(n);
            out.push(format!("- Note: {n}"));
        }
    }
    out.push(String::new());

    out.push("## Bots".into());
    let mut bot_lines = vec![];
    for b in BOTS.iter().filter(|b| !b.repeat) {
        let e = bot_st.get(b.name).cloned().unwrap_or(json!({}));
        let summ = e.get("summary").map(py_str).unwrap_or_default();
        if e.get("date").and_then(|x| x.as_str()) != Some(day) {
            bot_lines.push(format!("- {}: not run today", b.title));
        } else if e.get("done").map(truthy).unwrap_or(false) {
            bot_lines.push(format!("- {}: done ({summ})", b.title));
        } else {
            bot_lines.push(format!("- {}: NOT done, exit {} ({summ})", b.title, e.get("last_code").map(py_str).unwrap_or("None".into())));
        }
    }
    out.extend(bot_lines.iter().cloned());
    out.push(String::new());

    let mut problems = order_checks(runs, s)?;
    let mode = py_str(&s["broker"]["mode"]);
    if mode != "paper" {
        problems.push(format!("broker.mode is '{mode}', not 'paper'"));
    }
    problems.extend(bot_lines.iter().filter(|l| (l.starts_with("- Trader") || l.starts_with("- Guard")) && !l.contains("done ("))
                    .map(|l| l[2..].to_string()));
    let checks = health.get("checks").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let lvl = |c: &Value, l: &str| c.get("level").and_then(|x| x.as_str()) == Some(l);
    let line = |c: &Value| format!("{}: {}", py_str(&c["name"]), py_str(&c["detail"]));
    problems.extend(checks.iter().filter(|c| lvl(c, "bad")).map(|c| format!("watchdog {}", line(c))));
    let warns: Vec<String> = checks.iter().filter(|c| lvl(c, "warn")).map(line).collect();

    out.push("## Checks".into());
    if problems.is_empty() {
        out.push(format!("- House rules held: paper mode, no BUY above {}, never above {} invested, no stopped run, every trader and guard ran",
                         pct(fnum(&s["risk"]["max_order_weight"]), 0, false), pct(fnum(&s["bot"]["max_gross"]), 0, false)));
    }
    out.extend(problems.iter().map(|p| format!("- PROBLEM: {p}")));
    out.extend(warns.iter().map(|w| format!("- Watchdog warning: {w}")));
    out.push(match paused {
        Some(p) => format!("- New sleeve trades PAUSED: {p}"),
        None => "- New sleeve trades allowed".into(),
    });
    if alerts.is_empty() {
        out.push("- No alerts today".into());
    }
    out.extend(alerts.iter().map(|a| format!("- Alert: {}", chars(a, 220))));
    if let Some(at) = health.get("at").filter(|x| truthy(x)) {
        out.push(format!("- (watchdog last ran {})", py_str(at).chars().skip(11).take(5).collect::<String>()));
    }
    out.push(String::new());
    out.push("_Read-only report. It changes nothing; the rules only change through the training/locked-test process._".into());
    Ok((out.join("\n") + "\n", problems, equity_v))
}

/// Short version for Telegram (under the 4000-char limit).
pub fn phone_text(md: &str, problems: &[String]) -> String {
    let head = if problems.is_empty() { "🟢 Evening review: all checks ok".to_string() }
               else { format!("🔴 Evening review: {} problem(s)", problems.len()) };
    let body: Vec<String> = md.lines().skip(2).filter(|l| !l.is_empty() && !l.starts_with('_'))
        .map(|l| l.replace("## ", "\n").replacen("- ", "• ", 1)).collect();
    chars(&format!("{head}\n{}", body.join("\n")), 3900)
}

pub fn main(rt: &Rt, args: &[String]) -> Result<i32, String> {
    let mut no_send = false;
    for a in args {
        match a.as_str() {
            "--no-send" => no_send = true,
            x => return Err(format!("usage: review [--no-send]\nreview: error: unrecognized arguments: {x}")),
        }
    }
    let s = tradecore::config::load_settings(&rt.data).map_err(|e| e.to_string())?;
    let now = common::now_nl();
    let day = common::today(&now);
    let state = cli::load_state(rt, &s)?;
    let bots = common::bots_dir(&rt.home);
    let hist_f = bots.join("review.json");
    let mut history = read_json_or(&hist_f, json!({})).as_object().cloned().unwrap_or_default();
    let pause = rt.pause_file();
    let paused = if pause.exists() { Some(chars(std::fs::read_to_string(&pause).unwrap_or_default().trim(), 160)) } else { None };
    let (md, problems, equity) = build(&s, &day, &state, &read_jsonl(&rt.logs("runs.jsonl"), &day), &read_trades(&rt.logs("trades.csv"), &day),
                                       &read_json_or(&bots.join("state.json"), json!({})), &read_alerts(&rt.logs("alerts.log"), &day),
                                       &read_json_or(&rt.logs("health.json"), json!({})), &history, paused.as_deref())?;
    let dir = rt.home.join("reports").join("review");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(format!("{day}.md")), &md).map_err(|e| e.to_string())?;
    history.insert(day.clone(), equity);
    write_json(&hist_f, &Value::Object(history))?;
    let sent = if no_send { false } else { common::notify(&rt.data, &phone_text(&md, &problems)) };
    summary(&format!("{}; saved reports/review/{day}.md{}", if problems.is_empty() { "all checks ok".to_string() } else { format!("{} problem(s)", problems.len()) },
                     if sent { "; sent to phone" } else { "" }));
    Ok(DONE)
}
