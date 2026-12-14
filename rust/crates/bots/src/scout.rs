//! src/bots/scout.py: safe operational fixes every tick (`ops`) and nightly research (`research`).
//! The research jobs themselves (`src.sleeves --brief`, `src.history --gate ... --lock`) stay Python research
//! studies: the scout starts them detached and reads their printed output, exactly as the Python scout does.
use crate::bot::Rt;
use crate::common::{self, bots_dir, read_json, read_json_or, write_json};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

const NEW_SLOTS: i64 = 3;
const NEW_WEIGHT_PCT: &str = "5%";
const NEW_WEIGHT: &str = "0.05";
const LOG_MAX: u64 = 5_000_000;

/// scout.BASKETS: the research baskets, (name, suffix, run, label), in registry order.
pub const BASKETS: [(&str, &str, &str, &str); 6] = [
    ("etf", "", "evening", "UCITS ETFs"),
    ("stocks", "_stocks", "evening", "EU stocks"),
    ("nasdaq100", "_nasdaq100", "us_evening", "Nasdaq-100"),
    ("sp500", "_sp500", "us_evening", "S&P 500"),
    ("eu50", "_eu50", "evening", "EU large caps"),
    ("metals", "_metals", "evening", "Precious metals"),
];

fn basket(b: &str) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    BASKETS.iter().find(|x| x.0 == b).copied()
}

/// "%d %b %H:%M" (English month names, as Python's C locale)
pub fn stamp(d: &chrono::DateTime<chrono::FixedOffset>) -> String {
    d.format("%d %b %H:%M").to_string()
}

/// The ideas a training csv holds (the `idea` column, non-empty).
pub fn trained_ideas(csv: &Path) -> BTreeSet<String> {
    common::read_csv_dicts(csv).iter().filter_map(|r| r.get("idea").and_then(Value::as_str).filter(|x| !x.is_empty()).map(String::from)).collect()
}

/// [(basket, ideas never trained on it)], in basket order.
pub fn untested(ideas: &[String], results: &Path) -> Vec<(String, Vec<String>)> {
    let mut out = vec![];
    for (b, sfx, _, _) in BASKETS {
        let done = trained_ideas(&results.join(format!("sleeves{sfx}_train.csv")));
        let miss: Vec<String> = ideas.iter().filter(|i| !done.contains(*i)).cloned().collect();
        if !miss.is_empty() {
            out.push((b.to_string(), miss));
        }
    }
    out
}

/// A Python list literal of strings: ['a', "b"].
fn literal_list(t: &str) -> Vec<String> {
    let mut out = vec![];
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' || c == '"' {
            let mut s = String::new();
            while let Some(d) = chars.next() {
                if d == '\\' {
                    if let Some(e) = chars.next() {
                        s.push(e);
                    }
                } else if d == c {
                    break;
                } else {
                    s.push(d);
                }
            }
            out.push(s);
        }
    }
    out
}

/// (survivors, {idea: {trades, avg_trade, profit_factor, worst_neighbor_pf, pass}}) from `sleeves --brief`.
pub fn parse_training(text: &str) -> (Vec<String>, Map<String, Value>) {
    let (mut surv, mut rows, mut head) = (vec![], Map::new(), false);
    for ln in py_splitlines(text) {
        if let Some(rest) = ln.strip_prefix("Survivors:") {
            surv = literal_list(rest.split('(').next().unwrap_or("").trim());
        }
        let parts: Vec<&str> = ln.split_whitespace().collect();
        if parts.first() == Some(&"idea") {
            head = true;
        } else if head && parts.len() >= 6 && (parts[5] == "True" || parts[5] == "False") {
            rows.insert(parts[0].into(), json!({"trades": parts[1], "avg_trade": parts[2], "profit_factor": parts[3],
                                                 "worst_neighbor_pf": parts[4], "pass": parts[5] == "True"}));
        }
    }
    (surv, rows)
}

/// The locked-test row of one idea from `sleeves --lock --brief` / `history --gate --lock`.
pub fn parse_lock(text: &str, idea: &str) -> Option<Value> {
    for ln in py_splitlines(text) {
        let p: Vec<&str> = ln.split_whitespace().collect();
        if p.first() == Some(&idea) && matches!(p.last(), Some(&"True") | Some(&"False")) {
            return Some(json!({"pass": p.last() == Some(&"True"), "row": p.join(" ")}));
        }
    }
    None
}

/// str.splitlines (line breaks \n, \r\n, \r and the other Unicode ones Python knows)
pub fn py_splitlines(t: &str) -> Vec<&str> {
    let mut out = vec![];
    let mut start = 0;
    let b: Vec<(usize, char)> = t.char_indices().collect();
    let mut i = 0;
    while i < b.len() {
        let (pos, c) = b[i];
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&t[start..pos]);
            let mut next = pos + c.len_utf8();
            if c == '\r' && i + 1 < b.len() && b[i + 1].1 == '\n' {
                i += 1;
                next += 1;
            }
            start = next;
        }
        i += 1;
    }
    if start < t.len() {
        out.push(&t[start..]);
    }
    out
}

pub fn book_block(book: &str, basket: &str, idea: &str, label: &str, run: &str, candidates: &[String], when: &str) -> String {
    let cands = candidates.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(", ");
    format!("\n[equity.{book}]\nname = \"{label} {} (scout, approved {when})\"\nenabled = true\nidea = \"{idea}\"\n\
             basket = \"{basket}\"\nrun = \"{run}\"\n\
             # Added by the scout after you approved it and its locked test passed. Only idle cash, lowest priority.\n\
             slots = {NEW_SLOTS}\nslot_weight = {NEW_WEIGHT}\ncandidates = [{cands}]\n", idea.replace('_', " "))
}

/// config.add_auto_book: append one [equity.<book>] table. False if the book exists already (in any config file).
pub fn add_auto_book(root: &Path, book: &str, block: &str) -> Result<bool, String> {
    let _l = crate::retire::AutoLock::take(root)?;
    let s = tradecore::config::load_settings(root).map_err(|e| e.to_string())?;
    if s["equity"].get(book).is_some() {
        return Ok(false);
    }
    let f = root.join("config").join("auto_books.toml");
    let old = std::fs::read_to_string(&f).unwrap_or_default();
    let text = format!("{}\n{}\n", old.trim_end_matches('\n'), block.trim_matches('\n'));
    crate::retire::write_auto(root, &text)?;
    if let Err(e) = tradecore::config::load_settings(root) {
        // the merged config must still load (no clashes): put the old file back, like a crash would leave it noticed
        let _ = crate::retire::write_auto(root, &old);
        return Err(e.to_string());
    }
    Ok(true)
}

fn job_file(rt: &Rt) -> std::path::PathBuf {
    bots_dir(&rt.home).join("scout_job.json")
}

/// start_job: a detached Python research run (one at a time), its output in logs/bots/scout_<kind>_<basket>.log.
fn start_job(rt: &Rt, kind: &str, basket: &str, args: &[String], meta: Value, module: &str) -> Result<(), String> {
    let log = bots_dir(&rt.home).join(format!("scout_{kind}_{basket}.log"));
    let mut cmd: Vec<String> = vec![crate::tick::python(), "-W".into(), "ignore".into(), "-u".into(), "-m".into(), module.into(),
                                    "--basket".into(), basket.into()];
    if module == "src.sleeves" {
        cmd.push("--brief".into());
    }
    cmd.extend(args.iter().cloned());
    let pid = common::spawn_detached(&cmd, &rt.data, &log, false)?;
    let mut j = json!({"kind": kind, "basket": basket, "pid": pid, "log": log.to_string_lossy(), "started": common::local_iso()});
    if let Value::Object(m) = meta {
        j.as_object_mut().unwrap().extend(m);
    }
    write_json(&job_file(rt), &j)
}

fn hist_tail(h: &str) -> String {
    h.chars().skip(13).collect()
}

/// collect: if the running job finished, act on its output.
fn collect(rt: &Rt, s: &Value, props: &mut Vec<Value>, now: &chrono::DateTime<chrono::FixedOffset>, log: &mut Vec<String>) -> Result<(), String> {
    let jf = job_file(rt);
    let Some(job) = read_json(&jf).filter(|j| !j.is_null()) else { return Ok(()) };
    if common::pid_alive(job["pid"].as_i64()) {
        return Ok(());
    }
    let _ = std::fs::remove_file(&jf);
    let text = job["log"].as_str().filter(|x| !x.is_empty())
        .map(|l| std::fs::read(l).map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default()).unwrap_or_default();
    let bk = common::s(&job, "basket").to_string();
    let Some((_, _, run, label)) = basket(&bk) else { return Err(format!("KeyError: '{bk}'")) };
    let send = |t: &str| {
        common::notify(&rt.data, t);
    };
    match common::s(&job, "kind") {
        "train" => {
            let (surv, rows) = parse_training(&text);
            if rows.is_empty() {
                log.push(format!("training on {label} ended without results (see {})", common::py_str(&job["log"])));
                return Ok(());
            }
            let traded: Vec<(Option<String>, String)> = tradecore::config::books(s).into_iter()
                .filter(|(_, b)| common::truthy(&b["trade"]))
                .map(|(k, b)| (crate::retire::basket_of(&k, &b), common::s(&b, "idea").to_string())).collect();
            let known: Vec<String> = props.iter().map(|p| common::s(p, "id").to_string()).collect();
            for idea in job["ideas"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                let Some(r) = rows.get(idea) else { continue };
                let g = |k: &str| common::s(r, k).to_string();
                log.push(format!("trained {idea} on {label}: PF {} (worst neighbour {}), {} trades -> {}", g("profit_factor"),
                                 g("worst_neighbor_pf"), g("trades"), if r["pass"] == true { "PASSED" } else { "failed" }));
                let pid = format!("{bk}:{idea}");
                if surv.iter().any(|x| x == idea) && !traded.contains(&(Some(bk.clone()), idea.to_string())) && !known.contains(&pid) {
                    props.push(json!({"id": pid, "basket": bk, "idea": idea, "label": label, "status": "proposed",
                                      "created": common::iso(now), "train": r,
                                      "history": [format!("{} passed training (2022-24)", stamp(now))]}));
                    send(&format!("🔭 Scout proposal: trade '{idea}' on {label}.\nTraining 2022-24: profit factor {} (worst neighbour {}), \
                                   {} trades, avg {}.\nApprove or reject it on the dashboard (Strategies tab). \
                                   Approve runs its one-time locked test first.", g("profit_factor"), g("worst_neighbor_pf"), g("trades"), g("avg_trade")));
                }
            }
        }
        "lock" => {
            let Some(p) = props.iter_mut().find(|x| x["id"] == job["proposal"]) else { return Ok(()) };
            let st = stamp(now);
            let idea = common::s(p, "idea").to_string();
            let plabel = common::s(p, "label").to_string();
            let hist = py_splitlines(&text).into_iter().find(|l| l.starts_with("HISTORY ")).unwrap_or("").to_string();
            let push = |p: &mut Value, t: String| {
                if let Some(a) = p["history"].as_array_mut() {
                    a.push(Value::String(t));
                }
            };
            if hist.starts_with("HISTORY FAIL") {
                p["status"] = json!("failed history test");
                push(p, format!("{st} FAILED the history test (2015-2021), so it is dropped. {}", hist_tail(&hist)));
                send(&format!("🔭 '{idea}' on {plabel} failed the history test (2015-2021), so it is dropped.\n{}", hist_tail(&hist)));
                return Ok(());
            }
            if !hist.is_empty() {
                push(p, format!("{st} passed the history test. {}", hist_tail(&hist)));
            }
            let Some(res) = parse_lock(&text, &idea) else {
                p["status"] = json!("approved");
                push(p, format!("{st} locked test gave no result, will retry"));
                return Ok(());
            };
            p["lock"] = res.clone();
            let row = common::s(&res, "row").to_string();
            if res["pass"] != true {
                p["status"] = json!("failed lock");
                push(p, format!("{st} FAILED its locked test (2025+): dropped for good. {row}"));
                send(&format!("🔭 '{idea}' on {plabel} FAILED its locked test, so it is dropped (not tuned).\n{row}"));
                return Ok(());
            }
            let book = format!("{bk}_{idea}");
            let block = book_block(&book, &bk, &idea, &plabel, run, &backtest::basket_tickers(s, &bk)?, &common::today(now));
            add_auto_book(&rt.data, &book, &block)?;
            p["status"] = json!("live");
            push(p, format!("{st} passed its locked test and was added as paper book '{book}' ({NEW_SLOTS} x {NEW_WEIGHT_PCT}). {row}"));
            send(&format!("✅ '{idea}' on {plabel} passed its locked test and now trades on paper as book '{book}' \
                           ({NEW_SLOTS} slots of {NEW_WEIGHT_PCT}, idle cash only).\n{row}"));
        }
        _ => {}
    }
    Ok(())
}

/// safe_fixes: stale locks (> 1 h, never the scout's own) and oversized logs (keep the newest 20,000 lines).
fn safe_fixes(rt: &Rt, log: &mut Vec<String>) {
    let now = common::now_ts();
    let bd = bots_dir(&rt.home);
    let mut locks = vec![rt.home.join("logs").join("bot.lock")];
    let mut more: Vec<_> = std::fs::read_dir(&bd).into_iter().flatten().flatten().map(|e| e.path())
        .filter(|p| p.extension().map(|x| x == "lock").unwrap_or(false)).collect();
    more.sort();
    locks.extend(more);
    for f in locks {
        let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if let Ok(m) = std::fs::metadata(&f) {
            let mt = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(now);
            if now - mt > 3600.0 && name != "scout.lock" {
                let _ = std::fs::remove_file(&f);
                log.push(format!("removed stale lock {name}"));
            }
        }
    }
    for f in [rt.home.join("logs").join("bot.log"), rt.home.join("logs").join("tick.log"), bd.join("history.jsonl")] {
        if std::fs::metadata(&f).map(|m| m.len() > LOG_MAX).unwrap_or(false) {
            let t = std::fs::read(&f).map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
            let lines = py_splitlines(&t);
            let keep = &lines[lines.len().saturating_sub(20000)..];
            let _ = std::fs::write(&f, keep.join("\n") + "\n");
            log.push(format!("trimmed {} to its newest 20,000 lines", f.file_name().unwrap().to_string_lossy()));
        }
    }
}

/// `tb scout [ops|research]` = python -m src.bots.scout
pub fn main(rt: &Rt, args: &[String]) -> Result<i32, String> {
    let mode = args.first().map(String::as_str).unwrap_or("ops");
    let s = tradecore::config::load_settings(&rt.data).map_err(|e| e.to_string())?;
    let now = common::now_nl();
    let pf = bots_dir(&rt.home).join("proposals.json");
    let mut props: Vec<Value> = read_json_or(&pf, json!([])).as_array().cloned().unwrap_or_default();
    let mut actions: Vec<String> = vec![];

    safe_fixes(rt, &mut actions);
    collect(rt, &s, &mut props, &now, &mut actions)?;
    let mut busy = read_json(&job_file(rt)).map(|j| common::truthy(&j)).unwrap_or(false);
    if !busy {
        if let Some(p) = props.iter_mut().find(|x| x["status"] == "approved") {
            p["status"] = json!("locked test running");
            if let Some(a) = p["history"].as_array_mut() {
                a.push(json!(format!("{} history test 2015-2021, then the locked test, started", stamp(&now))));
            }
            let (pb, idea, id) = (common::s(p, "basket").to_string(), common::s(p, "idea").to_string(), common::s(p, "id").to_string());
            start_job(rt, "lock", &pb, &["--gate".into(), idea, "--lock".into()], json!({"proposal": id}), "src.history")?;
            actions.push(format!("started the locked test of {id}"));
            busy = true;
        }
    }
    if mode == "research" && !busy {
        let ideas: Vec<String> = signals::sleeve_ideas().into_iter().map(|(k, _)| k).collect();
        let todo = untested(&ideas, &rt.data.join("results"));
        if let Some((b, ideas)) = todo.into_iter().next() {
            let label = basket(&b).unwrap().3;
            start_job(rt, "train", &b, &[], json!({"ideas": ideas}), "src.sleeves")?;
            actions.push(format!("started training of {} on {label}", common::py_repr(&json!(ideas))));
        } else {
            actions.push("every rule idea has been trained on every basket: nothing new to research".into());
        }
    }

    write_json(&pf, &Value::Array(props.clone()))?;
    let prev = read_json_or(&bots_dir(&rt.home).join("scout_ops.json"), json!({}));
    let acts = if actions.is_empty() { prev.get("actions").cloned().unwrap_or(json!([])) } else { json!(actions) };
    write_json(&bots_dir(&rt.home).join("scout_ops.json"),
               &json!({"at": common::iso(&now), "actions": acts, "job": read_json(&job_file(rt)).unwrap_or(Value::Null)}))?;
    let waiting = props.iter().filter(|p| p["status"] == "proposed").count();
    let head = if actions.is_empty() { "nothing to fix".to_string() } else { actions.join("; ") };
    common::summary(&format!("{head}{}", if waiting > 0 { format!("; {waiting} proposal(s) waiting for you") } else { String::new() }));
    Ok(common::DONE)
}
