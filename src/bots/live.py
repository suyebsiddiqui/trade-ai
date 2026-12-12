"""Always-on executor: runs continuously while a market is open (09:00-22:00 NL on weekdays) and reacts within
a minute, instead of waiting for the next scheduler tick. It trades only what the TESTED daily rules decided;
it never makes a new trading decision of its own.

Every bot.live_poll_seconds (60 s), if the books have orders waiting or positions whose stop isn't final yet:
  * take the broker lock (the trader and the guard wait their turn, and so does this),
  * connect as the bot itself (IBKR only lets the program that placed an order change it),
  * record fills, put / move each new position's stop-loss to exactly x% under its real fill price,
  * gap retry: a sleeve buy that missed the open because the price gapped past its limit is re-priced ONCE,
    5-60 min after its market opened, to the day's open + collar, if that open is at most bot.max_chase above
    the close it was planned on (the backtest assumed a fill at the open, so this keeps live closer to it),
  * disconnect. Nothing to do = no connection at all.

  python -m src.bots.live            run in the foreground until both markets have closed
  python -m src.bots.live --start    (scheduler) start it in the background unless it is already running
Heartbeat and what it did: logs/bots/live.json (dashboard "Bots" panel).
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
from datetime import datetime, timedelta

from src import notify
from src.bot import (RunLock, broker_keys, connect, currency, load_state, log, run_morning, save_state)
from src.bots.common import DONE, bots_dir, now_nl, read_json, summary, write_json
from src.config import ROOT, load_settings, path

HEART = bots_dir() / "live.json"


def _mins(hhmm: str) -> int:
    h, m = map(int, hhmm.split(":"))
    return h * 60 + m


def open_time(s: dict, book: str) -> str:
    """When the market of this book opens (NL time): US stocks 15:30, everything else 09:00."""
    return s["bot"]["us_market_open"] if book == "us" else s["bot"]["market_open"]


def retry_price(ref_px: float, today_open: float, collar: float, max_chase: float) -> float | None:
    """New limit for a buy that missed the open, or None if the open ran too far from the planned close."""
    if not today_open or today_open > ref_px * (1 + max_chase):
        return None
    return today_open * (1 + collar)


def todays_open(s: dict, ticker: str, now: datetime) -> float | None:
    """The first price of today's session (Yahoo 1-minute bars)."""
    import yfinance as yf
    sym = s["universe"][ticker]["yahoo"] if ticker in s["universe"] else ticker
    try:
        d = yf.download(sym, period="1d", interval="1m", progress=False, auto_adjust=False)
    except Exception:  # noqa: BLE001
        return None
    if d.empty:
        return None
    if hasattr(d.columns, "levels"):
        d.columns = d.columns.get_level_values(0)
    if d.index[0].date() != now.date():
        return None
    return float(d["Open"].iloc[0])


def market_of_book_open(s: dict, book: str, now: datetime) -> bool:
    b, hm = s["bot"], now.strftime("%H:%M")
    if now.weekday() >= 5:
        return False
    return (b["us_market_open"] <= hm < b["us_market_close"]) if book == "us" else (b["market_open"] <= hm < b["market_close"])


def needs_broker(s: dict, state: dict, now: datetime) -> bool:
    """Only connect when something can happen right now: an order waiting in a market that is open, or a position
    whose stop isn't final yet. (US orders sent at 22:15 can't fill before 15:30: no point connecting all morning.)"""
    return any(market_of_book_open(s, p["book"], now) for p in state["pending"]) or \
        any(not t.get("stop_final") for t in state["sleeves"])


def gap_retries(s: dict, broker, state: dict, now: datetime, price_fn=None) -> list[str]:
    price_fn = price_fn or todays_open
    msgs, b = [], s["bot"]
    hm = now.hour * 60 + now.minute
    for p in state["pending"]:
        if p["action"] != "BUY" or p["book"] == "core" or p.get("filled", 0) or p.get("retried"):
            continue
        since_open = hm - _mins(open_time(s, p["book"]))
        if not (b["retry_after_minutes"] <= since_open <= b["retry_until_minutes"]):
            continue
        o = price_fn(s, p["ticker"], now)
        new = retry_price(p.get("ref_px", 0.0), o, b["limit_collar"], b["max_chase"])
        if new is None:
            p["retried"] = "skipped"
            msgs.append(f"no retry for {p['ticker']}: opened at {o} (more than {b['max_chase']:.0%} above the "
                        f"planned {p.get('ref_px'):.2f}) or no open price")
            continue
        lmt = broker.round_price(p["ticker"], new, "BUY")
        if p["qty"] * lmt * p.get("fx", 1.0) > s["risk"]["max_order_weight"] * (state.get("last_equity") or 0) * 1.0001:
            p["retried"] = "skipped"                  # the higher price would break the 1%-per-order rule
            msgs.append(f"no retry for {p['ticker']}: at {lmt} the order would exceed the 1% rule")
            continue
        broker.modify_limit(p["ref"], lmt)
        p["retried"] = lmt
        msgs.append(f"retry {p['ticker']}: missed the open ({o:.2f}); limit moved to {lmt} "
                    f"{'' if currency(s, p['ticker']) == 'USD' else currency(s, p['ticker'])}".rstrip())
    return msgs


def cycle(s: dict, now: datetime, offline_broker=None) -> list[str]:
    """One look at the broker. Returns what happened (empty = nothing)."""
    state = load_state(s)
    if not needs_broker(s, state, now):
        return []
    with RunLock(wait=120):
        state = load_state(s)                              # fresh copy now that we hold the lock
        broker = offline_broker or connect(s, False, state, keys=broker_keys(s, state))
        try:
            today = now.strftime("%Y-%m-%d")
            rep = run_morning(s, broker, state, today)
            for t in state["sleeves"]:                     # stop now sits at x% under the real fill: final
                if t["stop_ref"] in {o.ref for o in broker.open_orders()}:
                    t["stop_final"] = True
            msgs = rep["fills"] + rep["stops"] + gap_retries(s, broker, state, now)
        finally:
            if offline_broker is None:
                broker.close()
        save_state(state)
    if msgs:
        for m in msgs:
            log(f"live: {m}", "ALERT" if m.startswith(("ALERT", "STOP filled")) else "info")
        with open(path("logs", "runs.jsonl"), "a", encoding="utf-8") as f:
            f.write(json.dumps({"at": now.isoformat(timespec="seconds"), "cmd": "live", "dry_run": False,
                                "fills": rep["fills"], "stops": rep["stops"], "notes": msgs[len(rep["fills"]) + len(rep["stops"]):]}) + "\n")
        notify.send("⚡ Live executor\n• " + "\n• ".join(msgs))
    return msgs


def markets_open(s: dict, now: datetime) -> bool:
    b, hm = s["bot"], now.strftime("%H:%M")
    return now.weekday() < 5 and (b["market_open"] <= hm < b["market_close"] or b["us_market_open"] <= hm < b["us_market_close"])


def alive(s: dict) -> bool:
    h = read_json(HEART, {})
    try:
        last = datetime.fromisoformat(h["last_cycle"])
    except (KeyError, ValueError):
        return False
    return (now_nl(s) - last).total_seconds() < 3 * s["bot"]["live_poll_seconds"] + 60 and h.get("running")


def run_forever(s: dict) -> int:
    started = now_nl(s)
    events, cycles, last_msg = 0, 0, ""
    while True:
        now = now_nl(s)
        if not markets_open(s, now):
            write_json(HEART, {"running": False, "pid": os.getpid(), "started": started.isoformat(timespec="seconds"),
                               "last_cycle": now.isoformat(timespec="seconds"), "cycles": cycles, "events": events,
                               "last": last_msg, "stopped": "markets closed"})
            return DONE
        try:
            msgs = cycle(s, now)
            if msgs:
                events += len(msgs)
                last_msg = f"{now:%H:%M} " + msgs[-1]
        except SystemExit as e:                            # the lock stayed busy: try again next cycle
            last_msg = f"{now:%H:%M} waited: {e}"
        except Exception as e:  # noqa: BLE001           # e.g. IB Gateway restarting: keep going
            last_msg = f"{now:%H:%M} error: {type(e).__name__}: {str(e)[:150]}"
            log(f"live: {last_msg}", "ALERT")
        cycles += 1
        write_json(HEART, {"running": True, "pid": os.getpid(), "started": started.isoformat(timespec="seconds"),
                           "last_cycle": now_nl(s).isoformat(timespec="seconds"), "cycles": cycles,
                           "events": events, "last": last_msg})
        time.sleep(s["bot"]["live_poll_seconds"])


def start(s: dict) -> int:
    """For the scheduler: make sure the executor is running (start it in the background if not)."""
    h = read_json(HEART, {})
    if alive(s):
        summary(f"running since {h['started'][11:16]}, {h['cycles']} checks, {h['events']} event(s)"
                + (f"; last: {h['last']}" if h.get("last") else ""))
        return DONE
    if not markets_open(s, now_nl(s)):
        summary("markets closed: not started")
        return DONE
    pyw = sys.executable.replace("python.exe", "pythonw.exe")
    flags = getattr(subprocess, "DETACHED_PROCESS", 0) | getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0) \
        | getattr(subprocess, "CREATE_NO_WINDOW", 0)
    subprocess.Popen([pyw, "-W", "ignore", "-m", "src.bots.live"], cwd=ROOT, creationflags=flags, close_fds=True,
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    write_json(HEART, {"running": True, "pid": None, "started": now_nl(s).isoformat(timespec="seconds"),
                       "last_cycle": now_nl(s).isoformat(timespec="seconds"), "cycles": 0, "events": 0, "last": ""})
    summary("started in the background" + (" (it had stopped)" if h.get("running") else ""))
    return DONE


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--start", action="store_true")
    a = ap.parse_args()
    s = load_settings()
    return start(s) if a.start else run_forever(s)


if __name__ == "__main__":
    sys.exit(main())
