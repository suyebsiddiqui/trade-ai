"""Live trading (real money): OFF unless YOU open every lock. Paper stays the default.

The five locks (all must be open, checked every time a bot connects to IBKR):
  1. config/settings.toml  [broker] mode = "live"
  2. .env                  IBKR_LIVE_PORT and IBKR_LIVE_ACCOUNT (your live account id, never DU...), filled by you
  3. LIVE_ARMED            a file in the project folder whose first line is exactly that live account id, made by you
  4. readiness             the paper "Ready for real money?" scorecard passes ([live] require_readiness = true)
  5. money                 the bot sizes everything off min(its book, [live] max_capital_usd) -> 1,000 USD by default
Any lock closed -> the bot stops before connecting, and says which lock.

  python -m src.golive status     which locks are open (reads only; never prints .env values)
  python -m src.golive start      after every lock is open: archive the paper books and start live books with
                                  cash = max_capital_usd. Places no order. Refuses while paper orders are waiting.
"""
from __future__ import annotations

import json
import os
import shutil
import sys
from datetime import datetime

from dotenv import load_dotenv

from src.config import ROOT, load_settings, path

ARM = ROOT / "LIVE_ARMED"


def env_live() -> tuple[str | None, str | None]:
    load_dotenv(ROOT / ".env", override=True)
    return os.getenv("IBKR_LIVE_PORT") or None, os.getenv("IBKR_LIVE_ACCOUNT") or None


def readiness(s: dict) -> tuple[bool, str]:
    """The dashboard's paper scorecard (dashboard/app.py readiness)."""
    try:
        sys.path.insert(0, str(ROOT / "dashboard"))
        import app  # noqa: PLC0415  (the dashboard module; importing it starts no server)
        from zoneinfo import ZoneInfo
        runs = [json.loads(ln) for ln in app.tail(ROOT / "logs" / "runs.jsonl", 3000)]
        r = app.readiness(s, runs, datetime.now(ZoneInfo(s["bot"]["timezone"])))
        return r["ready"], f"{r['passed']} of {r['total']} tests passed, day {r['days']} of the paper record"
    except Exception as e:  # noqa: BLE001  (can't tell -> treat as not ready)
        return False, f"scorecard could not be read: {type(e).__name__}"


def locks(s: dict, port: str | None, account: str | None, arm_text: str | None, ready: tuple[bool, str]) -> list[str]:
    """Pure: the locks that are still closed (empty list = live allowed)."""
    lv, closed = s.get("live", {}), []
    if s["broker"]["mode"] != "live":
        closed.append('1. config/settings.toml: [broker] mode is not "live"')
    if not port or not account:
        closed.append("2. .env: IBKR_LIVE_PORT and IBKR_LIVE_ACCOUNT are not both filled in")
    elif account.upper().startswith("DU"):
        closed.append("2. .env: IBKR_LIVE_ACCOUNT is a paper account (DU...), not a live one")
    first = (arm_text or "").strip().splitlines()[0].strip() if (arm_text or "").strip() else ""
    if not first:
        closed.append("3. LIVE_ARMED: the file is missing (make it yourself, first line = your live account id)")
    elif account and first != account:
        closed.append("3. LIVE_ARMED: its first line is not the live account id in .env")
    if lv.get("require_readiness", True) and not ready[0]:
        closed.append(f"4. readiness: the paper scorecard has not passed ({ready[1]})")
    if not lv.get("max_capital_usd") or lv["max_capital_usd"] <= 0:
        closed.append("5. [live] max_capital_usd is missing")
    return closed


def check(s: dict) -> list[str]:
    port, account = env_live()
    return locks(s, port, account, ARM.read_text(encoding="utf-8") if ARM.exists() else None, readiness(s))


def sizing_equity(s: dict, equity: float) -> float:
    """In live mode the bot never sizes off more than [live] max_capital_usd, whatever the account holds."""
    return min(equity, float(s["live"]["max_capital_usd"])) if s["broker"]["mode"] == "live" else equity


def main() -> int:
    cmd = sys.argv[1] if len(sys.argv) > 1 else "status"
    s = load_settings()
    closed = check(s)
    if cmd == "status":
        print(f"mode: {s['broker']['mode']} · live cap: {s.get('live', {}).get('max_capital_usd')} USD")
        print("all five locks open: live allowed" if not closed else "LIVE BLOCKED, closed locks:\n  " + "\n  ".join(closed))
        return 0
    if cmd == "start":
        if closed:
            print("Not starting live, closed locks:\n  " + "\n  ".join(closed))
            return 1
        from src.bot import load_state, new_state, save_state
        state = load_state(s)
        if state["pending"]:
            print("Paper orders are still waiting at the broker: let them fill or cancel them first.")
            return 1
        arch = path("logs", "paper_archive", f"state-{datetime.now():%Y%m%d-%H%M%S}.json")
        shutil.copy(ROOT / "logs" / "state.json", arch)
        fresh = new_state(s)
        fresh["cash"] = float(s["live"]["max_capital_usd"])
        fresh["mode"] = "live"
        save_state(fresh)
        print(f"Paper books archived to {arch.relative_to(ROOT)}. Live books start with {fresh['cash']:,.0f} USD cash. "
              "No order was placed; the next evening run decides.")
        return 0
    print(__doc__)
    return 1


if __name__ == "__main__":
    sys.exit(main())
