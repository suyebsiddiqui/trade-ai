"""Data bot: downloads tonight's prices into data/live/ so the scanner and the trader don't have to.

  python -m src.bots.data_bot eu     after the EU/UK close: core ETFs, ETF sleeve, EU stocks, FX
  python -m src.bots.data_bot us     after the US close: US stock sleeve + the S&P 500 watch list

One batch request per 100 tickers (about 25 s for 550). Writes logs/data_status.json for the dashboard
and the watchdog. Exit 3 (try again next tick) while Yahoo doesn't have today's bar yet.
"""
from __future__ import annotations

import sys
import time

from src.bot import fx_rates, load_state, needed_keys, session_day
from src.bots.common import DONE, NOT_YET, bot_lock, now_nl, read_json, summary, write_json
from src.config import load_settings, path
from src.data import download_many, load_panel

RUNS = {"eu": "evening", "us": "us_evening"}
STATUS = path("logs", "data_status.json")


def main(session: str) -> int:
    s = load_settings()
    run = RUNS[session]
    state = load_state(s)
    keys = needed_keys(s, state, run)
    pairs = {k: (s["universe"][k]["yahoo"] if k in s["universe"] else k) for k in keys}
    with bot_lock(f"data_{session}"):
        t0 = time.time()
        ok, failed = download_many(pairs, s["data"]["download_start"], folder="live")
        fx = fx_rates(s) if session == "eu" else {}
        secs = round(time.time() - t0, 1)
        panel = load_panel([k for k in keys if k in ok or (path("data", "live", f"{k}.csv")).exists()],
                           how="outer", folder="live")
        day = session_day(panel, s, run)
    now = now_nl(s)
    st = read_json(STATUS, {})
    st[session] = {"at": now.isoformat(timespec="seconds"), "day": day.strftime("%Y-%m-%d"), "tickers": len(keys),
                   "saved": len(ok), "failed": failed, "seconds": secs, "fx": fx}
    write_json(STATUS, st)
    fail_txt = f", {len(failed)} failed ({', '.join(failed[:5])}{'…' if len(failed) > 5 else ''})" if failed else ""
    if day.date() != now.date():
        summary(f"{len(ok)}/{len(keys)} saved in {secs}s, but the latest bar is {day.date()}: no {now.date()} bar yet{fail_txt}")
        return NOT_YET
    summary(f"{len(ok)}/{len(keys)} tickers saved in {secs}s, bars of {day.date()}{fail_txt}")
    return DONE


if __name__ == "__main__":
    if len(sys.argv) != 2 or sys.argv[1] not in RUNS:
        raise SystemExit("usage: python -m src.bots.data_bot eu|us")
    sys.exit(main(sys.argv[1]))
