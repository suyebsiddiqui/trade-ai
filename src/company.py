"""Company profiles for the dashboard's stock page: what the company does, sector, size, website.

Display only: nothing here feeds a rule, a backtest or an order. Fetched from Yahoo (yfinance handles the crumb)
and cached in data/company/<TICKER>.json for 30 days, so each ticker costs one request a month at most.

  python -m src.company CNDX AAPL        fetch (or refresh when older than 30 days) these tickers
  python -m src.company --all            every ticker in config/universe.toml
  python -m src.company --force CNDX     refetch even when the cache is fresh
"""
from __future__ import annotations

import argparse
import json
import os
import re
import sys
from datetime import date, datetime

from src.config import ROOT, load_settings

FOLDER = ROOT / "data" / "company"
MAX_AGE_DAYS = 30
_KEY = re.compile(r"^[A-Za-z0-9.\-^=]{1,20}$")
FIELDS = {                                       # our name: Yahoo info key
    "name": "longName", "short_name": "shortName", "summary": "longBusinessSummary", "sector": "sector",
    "industry": "industry", "country": "country", "city": "city", "website": "website",
    "employees": "fullTimeEmployees", "market_cap": "marketCap", "currency": "currency", "exchange": "fullExchangeName",
    "quote_type": "quoteType", "category": "category", "fund_family": "fundFamily", "total_assets": "totalAssets",
    "expense_ratio": "netExpenseRatio", "pe": "trailingPE", "forward_pe": "forwardPE", "dividend_yield": "dividendYield",
    "beta": "beta", "high_52w": "fiftyTwoWeekHigh", "low_52w": "fiftyTwoWeekLow",
}


def path_of(key: str):
    return FOLDER / f"{key}.json"


def yahoo_of(key: str, s: dict | None = None) -> str:
    u = (s or load_settings()).get("universe", {}).get(key)
    return u["yahoo"] if u and u.get("yahoo") else key


def cached(key: str) -> dict | None:
    try:
        return json.loads(path_of(key).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None


def fresh(d: dict | None) -> bool:
    try:
        return d is not None and (date.today() - date.fromisoformat(d["fetched"][:10])).days < MAX_AGE_DAYS
    except (KeyError, ValueError, TypeError):
        return False


def fetch(key: str, yahoo: str) -> dict:
    import yfinance as yf
    info = yf.Ticker(yahoo).get_info() or {}
    out = {"ticker": key, "yahoo": yahoo, "fetched": datetime.now().isoformat(timespec="seconds")}
    for ours, theirs in FIELDS.items():
        v = info.get(theirs)
        if v not in (None, "", "Infinity"):
            out[ours] = v
    if not (out.get("name") or out.get("short_name")):
        raise RuntimeError(f"Yahoo has no profile for {key} ({yahoo})")
    return out


def save(d: dict) -> None:
    FOLDER.mkdir(parents=True, exist_ok=True)
    tmp = path_of(d["ticker"]).with_suffix(".tmp")
    tmp.write_text(json.dumps(d, ensure_ascii=False, indent=1), encoding="utf-8")
    os.replace(tmp, path_of(d["ticker"]))


def get(key: str, force: bool = False, s: dict | None = None) -> dict:
    """The profile of one ticker: from the cache when fresh, else fetched and saved."""
    if not _KEY.match(key):
        raise ValueError(f"not a ticker: {key!r}")
    d = cached(key)
    if fresh(d) and not force:
        return d
    d = fetch(key, yahoo_of(key, s))
    save(d)
    return d


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("tickers", nargs="*")
    ap.add_argument("--all", action="store_true", help="every ticker in config/universe.toml")
    ap.add_argument("--force", action="store_true", help="refetch even when the cache is fresh")
    a = ap.parse_args(argv)
    s = load_settings()
    keys = sorted(s.get("universe", {})) if a.all else a.tickers
    if not keys:
        ap.error("give tickers or --all")
    ok, failed = 0, []
    for k in keys:
        try:
            get(k, a.force, s)
            ok += 1
        except Exception as e:                   # one missing profile must not stop the rest
            failed.append(k)
            print(f"{k}: {e}", file=sys.stderr)
    print(f"SUMMARY: {ok}/{len(keys)} company profile(s) ready" + (f", failed: {failed[:20]}" if failed else ""))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
