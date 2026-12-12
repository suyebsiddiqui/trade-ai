"""Price-chart data for the dashboard: daily bars + moving averages + display-only indicators + the bot's own buys and sells.

Read-only. A ticker is only served if the bot knows it (settings universe, a sleeve / watch list or a research
list) and its price file exists, so no other file can be reached through the ticker name.
"""
from __future__ import annotations

import csv
import json
import re
from pathlib import Path

import numpy as np
import pandas as pd

ROOT = Path(__file__).resolve().parent.parent
LOGS = ROOT / "logs"
FOLDERS = ("live", "raw", "sp500", "nasdaq100")       # newest copy first
TICKER = re.compile(r"^[A-Za-z0-9\-]{1,12}$")
PLAN_LINE = re.compile(r"^(BUY|SELL) (\d+) ([A-Za-z0-9\-]+) LMT ([\d.]+)")


def _read_json(name: str, default=None):
    try:
        return json.loads((LOGS / name).read_text(encoding="utf-8"))
    except (FileNotFoundError, json.JSONDecodeError):
        return default


def _trades() -> list[dict]:
    f = LOGS / "trades.csv"
    if not f.exists():
        return []
    with open(f, encoding="utf-8") as fh:
        return list(csv.DictReader(fh))


def _books(s: dict) -> dict[str, dict]:
    from src.decide import books
    return books(s)


def known(s: dict) -> set[str]:
    out = set(s["universe"])
    for c in _books(s).values():
        out |= set(c["candidates"])
    for r in s.get("research", {}).values():
        out |= set(r.get("candidates", []))
    return out


def groups(s: dict, state: dict | None) -> list[dict]:
    """Ticker picker for the Charts tab: what you hold / traded / have planned first, then every list."""
    state = state or {"core": {"ticker": ""}, "sleeves": [], "pending": []}
    held = ([state["core"]["ticker"]] if state["core"].get("ticker") else []) + [t["ticker"] for t in state["sleeves"]]
    traded = [r["ticker"] for r in _trades()]
    planned = []
    for k in ("evening", "us_evening"):
        for line in (_read_json(f"plan_{k}.json") or {}).get("orders", []):
            m = PLAN_LINE.match(line)
            if m:
                planned.append(m.group(3))
    out = [{"name": "Held now", "tickers": held}, {"name": "Traded", "tickers": traded},
           {"name": "In tonight's plan", "tickers": planned},
           {"name": "Core", "tickers": [s["core"]["risk_asset"], s["core"]["safe_asset"]]}]
    out += [{"name": c["name"], "tickers": c["candidates"]} for c in _books(s).values()]
    return [{**g, "tickers": list(dict.fromkeys(g["tickers"]))} for g in out if g["tickers"]]


def _bars(ticker: str) -> pd.DataFrame | None:
    for folder in FOLDERS:
        f = ROOT / "data" / folder / f"{ticker}.csv"
        if f.exists():
            return pd.read_csv(f, index_col="Date", parse_dates=True)
    return None


def _wilder(x: pd.Series, n: int) -> pd.Series:
    """Wilder smoothing: the first value is the plain mean of the first n values, then avg = (prev * (n-1) + x) / n.
    NaN until n values have been seen. Causal: the value on day t uses x up to t only."""
    v = x.to_numpy(dtype=float)
    out = np.full(len(v), np.nan)
    start = int(np.argmax(~np.isnan(v))) if (~np.isnan(v)).any() else len(v)
    if len(v) - start >= n:
        k = start + n - 1
        out[k] = v[start:k + 1].mean()
        for i in range(k + 1, len(v)):
            out[i] = (out[i - 1] * (n - 1) + v[i]) / n
    return pd.Series(out, index=x.index)


def indicators(df: pd.DataFrame) -> dict[str, pd.Series]:
    """Display-only chart indicators (never used by the bot: its rules live in src/signals.py).
    Every series is causal (day t uses bars up to t) and NaN until its window is full."""
    c, hi, lo = df["Close"], df["High"], df["Low"]
    ema = lambda n: c.ewm(span=n, adjust=False, min_periods=n).mean()    # noqa: E731
    mid, sd = c.rolling(20, min_periods=20).mean(), c.rolling(20, min_periods=20).std(ddof=0)
    d = c.diff()
    avg_up, avg_dn = _wilder(d.clip(lower=0), 14), _wilder((-d).clip(lower=0), 14)
    rsi = 100 - 100 / (1 + avg_up / avg_dn)
    rsi = rsi.where(avg_dn != 0, 100.0).where(avg_up.notna())            # no losses at all: RSI 100
    macd = (c.ewm(span=12, adjust=False).mean() - c.ewm(span=26, adjust=False).mean())
    macd = macd.where(np.arange(len(c)) >= 25)                            # needs 26 closes
    sig = macd.ewm(span=9, adjust=False, min_periods=9).mean()
    tr = pd.concat([hi - lo, (hi - c.shift()).abs(), (lo - c.shift()).abs()], axis=1).max(axis=1)
    atr = _wilder(tr, 14)
    return {"ema9": ema(9), "ema21": ema(21), "bb_mid": mid, "bb_up": mid + 2 * sd, "bb_lo": mid - 2 * sd,
            "hi52": hi.rolling(252, min_periods=252).max(), "lo52": lo.rolling(252, min_periods=252).min(),
            "rsi": rsi, "macd": macd, "macd_sig": sig, "macd_hist": macd - sig, "atr_pct": atr / c}


def chart(s: dict, ticker: str, state: dict | None, years: float = 2.0) -> dict:
    if not TICKER.match(ticker or "") or ticker not in known(s):
        raise KeyError(f"unknown ticker {ticker!r}")
    df = _bars(ticker)
    if df is None or df.empty:
        raise KeyError(f"no prices saved for {ticker}")
    c = df["Close"]
    sma = {n: c.rolling(n, min_periods=n).mean() for n in (20, 50, 200)}
    cut = df.index >= df.index[-1] - pd.Timedelta(days=int(365 * years))
    r = lambda v: None if pd.isna(v) else round(float(v), 4)          # noqa: E731
    bars = [[d.strftime("%Y-%m-%d"), r(row.Open), r(row.High), r(row.Low), r(row.Close), int(row.Volume or 0)]
            for d, row in df[cut].iterrows()]

    # the bot's own positions in this ticker: closed sales (logs/trades.csv) + what it still holds
    holds = []
    for i, t in enumerate(x for x in _trades() if x["ticker"] == ticker):
        holds.append({"id": f"c{i}", "book": t.get("book", "sleeve"), "shares": int(float(t.get("shares") or 0)),
                      "entry_date": t["entry_date"], "entry_px": float(t["entry_px"]),
                      "exit_date": t["exit_date"], "exit_px": float(t["exit_px"]), "why": t.get("why", ""),
                      "ret": float(t["ret"]) if t.get("ret") not in (None, "", "nan") else None,
                      "pnl_usd": float(t["pnl_usd"]) if t.get("pnl_usd") not in (None, "", "nan") else None,
                      "open": False})
    if state:
        c0 = state.get("core", {})
        if c0.get("ticker") == ticker and c0.get("shares"):
            holds.append({"id": "core", "book": "core", "shares": c0["shares"], "entry_date": c0.get("entry_date"),
                          "entry_px": c0.get("entry_px"), "exit_date": None, "exit_px": None, "stop": None,
                          "why": "still held", "open": True})
        for t in state.get("sleeves", []):
            if t["ticker"] == ticker:
                holds.append({"id": t.get("entry_ref", "open"), "book": t.get("book", "sleeve"), "shares": t["shares"],
                              "entry_date": t["entry_date"], "entry_px": t["entry_px"], "exit_date": None,
                              "exit_px": None, "stop": t.get("stop_px"), "why": "still held", "open": True})
    last = float(c.iloc[-1])
    for h in holds:
        if h["open"] and h.get("entry_px"):
            h["ret"] = last / h["entry_px"] - 1

    planned = []
    for k in ("evening", "us_evening"):
        p = _read_json(f"plan_{k}.json") or {}
        for line in p.get("orders", []):
            m = PLAN_LINE.match(line)
            if m and m.group(3) == ticker:
                planned.append({"side": m.group(1), "qty": int(m.group(2)), "limit": float(m.group(4)),
                                "run": k, "day": p.get("day"), "text": line})

    in_books = [b["name"] for b in _books(s).values() if ticker in b["candidates"]]
    if ticker in (s["core"]["risk_asset"], s["core"]["safe_asset"]):
        in_books.insert(0, "Core")
    cur = s["universe"].get(ticker, {}).get("ibkr", {}).get("currency", "USD")
    return {"ticker": ticker, "currency": cur, "lists": in_books, "bars": bars, "last": last,
            "sma": {str(n): [r(v) for v in sma[n][cut]] for n in sma},
            "ind": {k: [r(v) for v in x[cut]] for k, x in indicators(df).items()},
            "holds": holds, "planned": planned}
