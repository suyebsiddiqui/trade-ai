"""Read-only IBKR paper connection check. Places NO orders.

Needs IB Gateway (or TWS) running and logged in to the PAPER account, with the API enabled.
  python -m src.ibkr_check
"""
from __future__ import annotations

import os
import sys

from dotenv import load_dotenv
from ib_async import IB, Contract, util

from src.config import ROOT, load_settings


def env_status() -> dict:
    """Load .env without ever printing its values: report only filled / missing."""
    load_dotenv(ROOT / ".env")
    keys = ["IBKR_HOST", "IBKR_PORT", "IBKR_CLIENT_ID"]
    for k in keys:
        print(f"  {k:16s} {'filled' if os.getenv(k) else 'MISSING'}")
    return {k: os.getenv(k) for k in keys}


def main() -> int:
    s = load_settings()
    if s["broker"]["mode"] != "paper":
        print("settings broker.mode is not 'paper': refusing to connect.")
        return 1
    if not (ROOT / ".env").exists():
        print("No .env file. Copy .env.example to .env and fill it in by hand.")
        return 1
    print(".env:")
    env = env_status()
    if not all(env.values()):
        return 1

    ib = IB()
    try:
        ib.connect(env["IBKR_HOST"], int(env["IBKR_PORT"]), clientId=int(env["IBKR_CLIENT_ID"]),
                   readonly=True, timeout=15)
    except Exception as e:  # noqa: BLE001
        print(f"\nCould not connect: {type(e).__name__}: {e}")
        print("Is IB Gateway running, logged in to PAPER, with API enabled on the port in .env?")
        return 1

    try:
        accounts = ib.managedAccounts()
        print(f"\nConnected. Accounts: {accounts}")
        if not accounts or not all(a.startswith("DU") for a in accounts):
            print("Not a paper account (paper ids start with 'DU'). Disconnecting.")
            return 1

        summary = {v.tag: (v.value, v.currency) for v in ib.accountSummary()
                   if v.tag in ("NetLiquidation", "TotalCashValue", "AvailableFunds", "BuyingPower")}
        print("\nAccount summary:")
        for tag, (val, cur) in summary.items():
            print(f"  {tag:16s} {val} {cur}")

        pos = ib.positions()
        print(f"\nPositions: {len(pos)}")
        for p in pos:
            print(f"  {p.contract.symbol:8s} {p.position:>10} @ {p.avgCost:.2f}")
        print(f"Open orders: {len(ib.openTrades())}")

        # Prices come from Yahoo, not IBKR, so no IBKR market data subscription is needed.
        print("\nInstruments from settings (does IBKR recognise them?):")
        missing = []
        for key, spec in s["universe"].items():
            q = ib.qualifyContracts(Contract(**spec["ibkr"]))
            if not q or q[0] is None or not q[0].conId:
                missing.append(key)
                print(f"  {key:6s} NOT FOUND ({spec['ibkr']})")
                continue
            print(f"  {key:6s} conId {q[0].conId:<10} {q[0].primaryExchange or q[0].exchange:8s} {q[0].currency}")
        print(f"\n{len(s['universe']) - len(missing)} of {len(s['universe'])} recognised."
              + (f" Fix settings for {missing} before the bot can run." if missing else " All good."))
        print("Check finished. No orders were placed.")
        return 1 if missing else 0
    finally:
        ib.disconnect()


if __name__ == "__main__":
    util.logToConsole("ERROR")
    sys.exit(main())
