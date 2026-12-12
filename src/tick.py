"""The scheduler. Windows Task Scheduler ("Trading-new bot tick") starts this every 15 minutes. While a market is
open (EU/UK 09:00-17:30, US 15:30-22:00 NL) every start runs the due bots; otherwise only the :00 / :30 starts do
(bot.tick_fast_minutes / tick_slow_minutes). It decides from Netherlands time which bots are due
(src/bots/registry.py) and runs them one after another.

  python -m src.tick                 what the Task Scheduler runs
  python -m src.tick --list          every bot, its window and today's status
  python -m src.tick --run data_us   run one bot now (ignores its window, still respects its lock)

Rules
  * a bot runs inside its window on weekdays; once per day (retried every tick until it succeeds) or, for the
    watchdog, on every tick
  * a bot that `needs` another waits until that one finished today (the trader waits for tonight's prices)
  * every bot is its own process with its own timeout, so one crash or hang never stops the others
  * exit codes: 0 done, 2 stopped itself (already alerted), 3 not yet (retry next tick), anything else = failed
  * a failure is sent to the phone once; a once-a-day bot that never finished by the end of its window too
Status: logs/bots/state.json (latest per bot) and logs/bots/history.jsonl (every run) -> dashboard "Bots".
"""
from __future__ import annotations

import argparse
import json
import subprocess
import sys
import time as _time
from datetime import date, datetime, time

from src import notify
from src.bots.common import bots_dir, now_nl, read_json, write_json
from src.bots.registry import BOTS, BY_NAME, BotSpec, window
from src.config import ROOT, load_settings

DONE_CODES = {0, 2}       # 2 = the bot stopped itself and already alerted: don't hammer it on every tick
NOT_YET = 3


def _t(hhmm: str) -> time:
    h, m = map(int, hhmm.split(":"))
    return time(h, m)


def _done_today(st: dict, name: str, today: str) -> bool:
    e = st.get(name, {})
    return e.get("date") == today and e.get("done", False)


def due(now: datetime, st: dict, s: dict) -> tuple[list[str], list[str]]:
    """(bots to run now, in order; once-a-day bots whose window ended without success). Pure: no side effects.
    A need counts as met if it finished today or runs earlier in this same tick."""
    today = now.strftime("%Y-%m-%d")
    if now.weekday() >= 5:
        return [], []
    jobs, missed = [], []
    for b in BOTS:
        start, until = map(_t, window(s, b))
        if not b.repeat and _done_today(st, b.name, today):
            continue
        if start <= now.time() < until:
            if all(_done_today(st, n, today) or n in jobs for n in b.needs):
                jobs.append(b.name)
        elif (not b.repeat and b.name.startswith(("trader", "guard")) and now.time() >= until   # one alert, not 3
              and st.get("missed_alerted", {}).get(b.name) != today):
            missed.append(b.name)
    return jobs, missed


def market_open(now: datetime, s: dict) -> bool:
    """Is the EU/UK or the US market open (weekday, Netherlands time)?"""
    b, t = s["bot"], now.time()
    return now.weekday() < 5 and (_t(b["market_open"]) <= t < _t(b["market_close"])
                                  or _t(b["us_market_open"]) <= t < _t(b["us_market_close"]))


def acts_now(now: datetime, s: dict) -> bool:
    """Task Scheduler starts the scheduler every tick_fast_minutes. While a market is open every start does work;
    otherwise only the starts on the tick_slow_minutes grid (:00 and :30) do, the others exit at once."""
    if market_open(now, s):
        return True
    slow = s["bot"].get("tick_slow_minutes", 30)
    return (now.hour * 60 + now.minute) % slow < s["bot"].get("tick_fast_minutes", 15)


def downtime(last_tick: str | None, now: datetime, s: dict, max_gap_min: int = 75) -> str | None:
    """If the scheduler hasn't run for a while (PC off, asleep or logged out), describe what was missed.
    Only gaps that cover a weekday bot window count; a quiet night or weekend is normal."""
    if not last_tick:
        return None
    try:
        prev = datetime.fromisoformat(last_tick)
    except ValueError:
        return None
    if (now - prev).total_seconds() < max_gap_min * 60:
        return None
    missed = []
    day = prev.date()
    while day <= now.date():
        if day.weekday() < 5:
            for b in BOTS:
                if b.repeat or not b.name.startswith(("trader", "guard")):
                    continue
                after, until = window(s, b)
                start = datetime.combine(day, _t(after), tzinfo=now.tzinfo)
                end = datetime.combine(day, _t(until), tzinfo=now.tzinfo)
                if prev <= start and end <= now:     # its whole window passed while nothing ran
                    missed.append(f"{b.title} {day:%a %d %b}")
        day = date.fromordinal(day.toordinal() + 1)
    if not missed:
        return None
    return (f"the scheduler did not run from {prev:%a %d %b %H:%M} to {now:%a %d %b %H:%M} (PC off, asleep or "
            f"logged out). Missed: {', '.join(missed)}. Nothing was traded in that time.")


def run_bot(b: BotSpec) -> tuple[int, str, str]:
    """Run one bot as its own process. Returns (exit code, summary line, output tail)."""
    py = sys.executable.replace("pythonw.exe", "python.exe")
    running = bots_dir() / "running.json"            # the dashboard's Live tab lights up the bot that runs now
    write_json(running, {"bot": b.name, "title": b.title, "since": datetime.now().astimezone().isoformat(timespec="seconds")})
    try:
        p = subprocess.run([py, "-W", "ignore", "-m", *b.cmd], cwd=ROOT, capture_output=True, text=True,
                           timeout=b.timeout, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        code, out = p.returncode, p.stdout + p.stderr
    except subprocess.TimeoutExpired:
        code, out = -1, f"timed out after {b.timeout} s"
    finally:
        running.unlink(missing_ok=True)
    lines = [ln for ln in out.splitlines() if ln.strip()]
    summ = next((ln[9:] for ln in reversed(lines) if ln.startswith("SUMMARY: ")), lines[-1][:200] if lines else "")
    return code, summ, out[-1500:]


def record(st: dict, b: BotSpec, today: str, started: datetime, secs: float, code: int, summ: str) -> dict:
    e = st.get(b.name, {}) if st.get(b.name, {}).get("date") == today else {"date": today}
    e.update(done=code in DONE_CODES, last_code=code, last_start=started.isoformat(timespec="seconds"),
             secs=round(secs, 1), summary=summ, runs=e.get("runs", 0) + 1)
    st[b.name] = e
    with open(bots_dir() / "history.jsonl", "a", encoding="utf-8") as f:
        f.write(json.dumps({"bot": b.name, "at": e["last_start"], "secs": e["secs"], "code": code, "summary": summ}) + "\n")
    return e


def execute(b: BotSpec, st: dict, s: dict) -> None:
    now = now_nl(s)
    today = now.strftime("%Y-%m-%d")
    t0 = _time.time()
    code, summ, out = run_bot(b)
    e = record(st, b, today, now, _time.time() - t0, code, summ)
    if code not in DONE_CODES and code != NOT_YET and not e.get("fail_alerted"):
        notify.send(f"⚠️ {b.title} failed (exit {code}). Will retry on the next tick.\n\n{out[-800:]}")
        e["fail_alerted"] = True


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--list", action="store_true")
    ap.add_argument("--run", choices=list(BY_NAME))
    a = ap.parse_args()
    s = load_settings()
    sf = bots_dir() / "state.json"
    st = read_json(sf, {})
    now = now_nl(s)
    today = now.strftime("%Y-%m-%d")

    if a.list:
        for b in BOTS:
            e = st.get(b.name, {})
            when = f"{'every tick' if b.repeat else 'once'} {'-'.join(window(s, b))}"
            last = f"{e.get('last_start', '')[5:16]} exit {e.get('last_code')}: {e.get('summary', '')}" if e else "never"
            print(f"{b.name:10s} {when:24s} needs {','.join(b.needs) or '-':8s} | {last}")
        return 0
    if a.run:
        execute(BY_NAME[a.run], st, s)
        write_json(sf, st)
        print(st[a.run])
        return 0

    gap = downtime(st.get("last_tick"), now, s)
    st["last_tick"] = now.isoformat(timespec="seconds")
    if gap:                           # the PC was off / asleep / logged out: say so, nothing else can
        with open(ROOT / "logs" / "alerts.log", "a", encoding="utf-8") as f:
            f.write(f"{now.isoformat(timespec='seconds')} [ALERT] scheduler: {gap}\n")
        notify.send("⏸️ " + gap)
        write_json(sf, st)
    if not acts_now(now, s):          # markets closed and an in-between (:15 / :45) start: nothing to do
        write_json(sf, st)
        return 0
    jobs, missed = due(now, st, s)
    for name in jobs:
        b = BY_NAME[name]
        if not all(_done_today(st, n, today) for n in b.needs):   # e.g. no prices yet: try again next tick
            continue
        execute(b, st, s)
        write_json(sf, st)
    for name in missed:
        b = BY_NAME[name]
        e = st.get(name, {}) if st.get(name, {}).get("date") == today else {}
        why = f"last result: exit {e.get('last_code')} ({e.get('summary', '')})" if e else "never started (PC off/asleep?)"
        text = f"⏰ {b.title} did not complete today ({today}); {why}."
        if name.startswith("trader"):
            text += " No orders were queued for the next open."
        notify.send(text)
        st.setdefault("missed_alerted", {})[name] = today
    with open(ROOT / "logs" / "tick.log", "a", encoding="utf-8") as f:
        f.write(f"{datetime.now().isoformat(timespec='seconds')} ran {jobs or 'nothing'}"
                + (f", missed {missed}" if missed else "") + "\n")
    write_json(sf, st)
    return 0


if __name__ == "__main__":
    sys.exit(main())
