"""Evening review bot: once each weekday night, after the US trader's window, one plain digest of the day.
Read-only: it never connects to IBKR and never changes the books, the settings or the rules. It only reads the
files the other bots wrote and reports what it finds. It is a report for you, never an input to the bot
(house rule 9: no rule changes because of one bad week).

  python -m src.bots.review             build tonight's review, save it, send it to the phone
  python -m src.bots.review --no-send   build and save it, don't send it

Reads   logs/state.json, logs/runs.jsonl, logs/trades.csv, logs/alerts.log, logs/health.json, logs/bots/state.json
Writes  reports/review/<day>.md (one per day) and logs/bots/review.json (book value per day, for day-on-day change)

Sections
  book        book value, change since the last review and since the start, cash, how much is invested
  holdings    core and sleeve positions (with their stops) and orders still waiting at IBKR
  today       orders sent, fills recorded, positions closed (realised P&L), notes from tonight's runs
  bots        every once-a-day bot: done, failed or not run today
  checks      house rules re-checked from what actually happened: paper mode, no BUY above max_order_weight of
              the account, never above max_gross invested, no stopped run, pause state, watchdog problems, alerts
"""
from __future__ import annotations

import argparse
import csv
import json
import re
import sys

from src import notify
from src.bots.common import DONE, bots_dir, now_nl, read_json, summary, write_json
from src.bots.registry import BOTS
from src.config import load_settings, path

ORDER = re.compile(r"^(BUY|SELL) (\d+) (\S+) LMT ([\d.]+)(?: ([A-Z]{3}))?")


def _read_jsonl(file, day: str) -> list[dict]:
    try:
        lines = file.read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        return []
    out = []
    for ln in lines:
        try:
            r = json.loads(ln)
        except json.JSONDecodeError:
            continue
        if str(r.get("at", "")).startswith(day) or r.get("day") == day:
            out.append(r)
    return out


def _read_trades(file, day: str) -> list[dict]:
    try:
        with open(file, newline="", encoding="utf-8") as f:
            return [r for r in csv.DictReader(f) if r.get("exit_date") == day]
    except FileNotFoundError:
        return []


def _read_alerts(file, day: str) -> list[str]:
    try:
        return [ln.strip() for ln in file.read_text(encoding="utf-8").splitlines() if ln.startswith(day)]
    except FileNotFoundError:
        return []


def order_checks(runs: list[dict], s: dict) -> list[str]:
    """House rules re-checked on tonight's real orders. Returns problems (empty = all fine)."""
    cap_w, max_gross = s["risk"]["max_order_weight"], s["bot"]["max_gross"]
    problems = []
    for r in runs:
        if r.get("dry_run"):
            continue
        equity, fx = r.get("equity"), {"USD": 1.0, **(r.get("fx") or {})}
        for line in r.get("orders", []):
            m = ORDER.match(line)
            if not (m and m[1] == "BUY" and equity):
                continue
            value = int(m[2]) * float(m[4]) * fx.get(m[5] or "USD", 1.0)
            # decide.py sizes the buy to the cap at the reference close; the limit adds the 0.5% collar on top
            if value > cap_w * equity * (1 + s["bot"]["limit_collar"]) + 0.01:
                problems.append(f"BUY {m[2]} {m[3]} is {value:,.0f} USD = {value / equity:.1%} of the account "
                                f"(rule: max {cap_w:.0%})")
        g = r.get("gross_after")
        if g is not None and g > max_gross + 1e-9:
            problems.append(f"{r.get('run', r.get('cmd'))} run left {g:.0%} invested (max {max_gross:.0%})")
        if r.get("stopped"):
            problems.append(f"{r.get('run', r.get('cmd'))} run STOPPED: {r['stopped']}")
    return problems


def build(s: dict, day: str, state: dict, runs: list[dict], trades: list[dict], bot_st: dict, alerts: list[str],
          health: dict, history: dict, paused: str | None) -> tuple[str, list[str], float]:
    """(the review as Markdown, problems found, tonight's book value). Pure: reads nothing, writes nothing."""
    start = float(s["project"]["starting_cash"])
    evening = [r for r in runs if r.get("cmd") in ("evening", "us-evening") and r.get("equity") is not None]
    equity = evening[-1]["equity"] if evening else state.get("last_equity", state["cash"])
    prev_days = sorted(d for d in history if d < day)
    prev = history[prev_days[-1]] if prev_days else None
    gross = evening[-1].get("gross_after") if evening else None

    out = [f"# Evening review {day}", ""]
    chg = f", {equity - prev:+,.0f} USD ({equity / prev - 1:+.2%}) since {prev_days[-1]}" if prev else ""
    out += ["## Book",
            f"- Book value {equity:,.0f} USD{chg}",
            f"- Since the start: {equity - start:+,.0f} USD ({equity / start - 1:+.2%}) on {start:,.0f}",
            f"- Cash {state['cash']:,.0f} USD" + (f"; invested after tonight's orders {gross:.0%}" if gross is not None else ""),
            ""]

    out.append("## Holdings")
    c = state["core"]
    out.append(f"- Core: {c['shares']} {c['ticker']} bought {c.get('entry_date', '?')} at {c.get('entry_px', 0):.2f}"
               if c.get("ticker") and c.get("shares") else "- Core: cash")
    for t in state["sleeves"]:
        out.append(f"- {t.get('book', 'sleeve')}: {t['shares']} {t['ticker']} bought {t.get('entry_date', '?')} at "
                   f"{t.get('entry_px', 0):.2f}, stop {t.get('stop_px', '?')}")
    if not state["sleeves"]:
        out.append("- Sleeves: none open")
    for p in state["pending"]:
        out.append(f"- Waiting at IBKR: {p['action']} {p['qty'] - p.get('filled', 0)} {p['ticker']} ({p.get('book', '')})")
    out.append("")

    out.append("## Today")
    orders = [f"{o}" for r in runs if not r.get("dry_run") for o in r.get("orders", [])]
    fills = [f for r in runs for f in r.get("fills", [])]
    notes = [n for r in runs for n in r.get("notes", [])]
    out += [f"- Order sent: {o}" for o in orders] or ["- No orders sent"]
    out += [f"- Fill: {f}" for f in fills]
    for t in trades:
        out.append(f"- Closed: {t['shares']} {t['ticker']} ({t['book']}) {t['entry_px']} -> {t['exit_px']}, "
                   f"{float(t['pnl_usd']):+,.0f} USD ({float(t['ret']):+.1%}), {t['why']}")
    realised = sum(float(t["pnl_usd"]) for t in trades)
    if trades:
        out.append(f"- Realised today: {realised:+,.0f} USD")
    out += [f"- Note: {n}" for n in dict.fromkeys(notes)]
    out.append("")

    out.append("## Bots")
    bot_lines = []
    for b in BOTS:
        if b.repeat:
            continue
        e = bot_st.get(b.name, {})
        if e.get("date") != day:
            bot_lines.append(f"- {b.title}: not run today")
        elif e.get("done"):
            bot_lines.append(f"- {b.title}: done ({e.get('summary', '')})")
        else:
            bot_lines.append(f"- {b.title}: NOT done, exit {e.get('last_code')} ({e.get('summary', '')})")
    out += bot_lines + [""]

    problems = order_checks(runs, s)
    if s["broker"]["mode"] != "paper":
        problems.append(f"broker.mode is '{s['broker']['mode']}', not 'paper'")
    traders_missing = [ln for ln in bot_lines if ln.startswith(("- Trader", "- Guard")) and "done (" not in ln]
    problems += [f"{ln[2:]}" for ln in traders_missing]
    bad = [f"{c['name']}: {c['detail']}" for c in health.get("checks", []) if c.get("level") == "bad"]
    problems += [f"watchdog {b}" for b in bad]
    warns = [f"{c['name']}: {c['detail']}" for c in health.get("checks", []) if c.get("level") == "warn"]

    out.append("## Checks")
    out += [f"- PROBLEM: {p}" for p in problems] or ["- House rules held: paper mode, no BUY above "
                                                     f"{s['risk']['max_order_weight']:.0%}, never above "
                                                     f"{s['bot']['max_gross']:.0%} invested, no stopped run, "
                                                     "every trader and guard ran"]
    out += [f"- Watchdog warning: {w}" for w in warns]
    out.append(f"- New sleeve trades PAUSED: {paused}" if paused else "- New sleeve trades allowed")
    out += [f"- Alert: {a[:220]}" for a in alerts] or ["- No alerts today"]
    if health.get("at"):
        out.append(f"- (watchdog last ran {health['at'][11:16]})")
    out += ["", "_Read-only report. It changes nothing; the rules only change through the training/locked-test process._"]
    return "\n".join(out) + "\n", problems, equity


def phone_text(md: str, problems: list[str]) -> str:
    """Short version for Telegram: drop headers' '#', keep it under the 4000-char limit."""
    head = f"🔴 Evening review: {len(problems)} problem(s)" if problems else "🟢 Evening review: all checks ok"
    body = "\n".join(ln.replace("## ", "\n").replace("- ", "• ", 1) for ln in md.splitlines()[2:]
                     if ln and not ln.startswith("_"))
    return (head + "\n" + body)[:3900]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--no-send", action="store_true")
    a = ap.parse_args()
    s = load_settings()
    now = now_nl(s)
    day = now.strftime("%Y-%m-%d")
    from src.bot import PAUSE, load_state
    state = load_state(s)
    hist_f = bots_dir() / "review.json"
    history = read_json(hist_f, {})
    paused = PAUSE.read_text(encoding="utf-8").strip()[:160] if PAUSE.exists() else None
    md, problems, equity = build(s, day, state, _read_jsonl(path("logs", "runs.jsonl"), day),
                         _read_trades(path("logs", "trades.csv"), day), read_json(bots_dir() / "state.json", {}),
                         _read_alerts(path("logs", "alerts.log"), day), read_json(path("logs", "health.json"), {}),
                         history, paused)
    path("reports", "review", f"{day}.md").write_text(md, encoding="utf-8")
    history[day] = equity
    write_json(hist_f, history)
    sent = False if a.no_send else notify.send(phone_text(md, problems))
    summary((f"{len(problems)} problem(s)" if problems else "all checks ok")
            + f"; saved reports/review/{day}.md" + ("; sent to phone" if sent else ""))
    return DONE


if __name__ == "__main__":
    sys.exit(main())
