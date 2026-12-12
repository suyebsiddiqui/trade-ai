"""Scanner bot: reads the prices the data bot saved and writes, without touching the broker:

  logs/watchlist.json        every ETF / stock of the session with today's signal (dashboard watchlist)
  logs/plan_<run>.json       "tonight's plan": the exact orders the trader will send and why (a dry run of
                             the trader on a copy of the books, so it can never place anything)

  python -m src.bots.scanner eu      after the EU/UK close (core, ETF sleeve, EU stocks)
  python -m src.bots.scanner us      after the US close (US stocks, S&P 500 watch list)
"""
from __future__ import annotations

import copy
import sys

from src.bot import (PAUSE, connect, fx_rates, live_panel, load_state, needed_keys, run_evening, session_day,
                     write_watchlist)
from src.bots.common import DONE, bot_lock, now_nl, summary, write_json
from src.config import load_settings, path

RUNS = {"eu": "evening", "us": "us_evening"}


def plan(s: dict, state: dict, panel: dict, run: str, fx: dict) -> dict:
    """Dry run of tonight's trader decision on a copy of the books and a simulated broker."""
    work = copy.deepcopy(state)
    day = session_day(panel, s, run)
    broker = connect(s, True, work, fx)
    broker.marks.update(panel["close"].ffill().loc[day].dropna().to_dict())
    rep = run_evening(s, broker, panel, work, day, dry_run=True, run=run, fx=fx)
    return {"run": run, "day": day.strftime("%Y-%m-%d"), "orders": rep["orders"], "notes": rep["notes"],
            "stopped": rep["stopped"], "equity": rep.get("equity"), "gross_after": rep.get("gross_after"),
            "core_target": rep.get("core_target"), "paused": PAUSE.exists()}


def main(session: str) -> int:
    s = load_settings()
    run = RUNS[session]
    state = load_state(s)
    with bot_lock(f"scan_{session}"):
        panel = live_panel(s, needed_keys(s, state, run))
        write_watchlist(s, panel, state, run)
        p = plan(s, state, panel, run, fx_rates(s, cached=True))
    p["made_at"] = now_nl(s).isoformat(timespec="seconds")
    write_json(path("logs", f"plan_{run}.json"), p)
    if p["stopped"]:
        summary(f"plan for {p['day']}: the trader would STOP: {p['stopped']}")
    else:
        summary(f"plan for {p['day']}: {len(p['orders'])} order(s), {len(p['notes'])} note(s); watchlist updated")
    return DONE


if __name__ == "__main__":
    if len(sys.argv) != 2 or sys.argv[1] not in RUNS:
        raise SystemExit("usage: python -m src.bots.scanner eu|us")
    sys.exit(main(sys.argv[1]))
