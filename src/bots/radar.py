"""Breakout radar (US stocks): every 15 minutes in US market hours, the TESTED breakout rule (src/signals.py
`breakout`: close at a new 50-day high while above the 200-day average) applied to the live price, as if the
market closed now. It never trades: a buy only happens if the close confirms it at the 22:15 US run.

  python -m src.bots.radar           write logs/radar_us.json (dashboard: Signals & plan -> Live breakout radar)

Stocks checked: every US list in settings (the Nasdaq-100 sleeve, which trades, and the S&P 500 watch list).
History: the data bot's saved daily bars (data/live); the live price: Yahoo's bar for today (about 15 min late
at most for US stocks).
"""
from __future__ import annotations

import sys
import time

import pandas as pd

from src import signals
from src.bot import load_state
from src.bots.common import DONE, NOT_YET, bot_lock, now_nl, summary, write_json
from src.config import load_settings, path
from src.data import cache_file
from src.decide import books

NEAR = 0.02          # "close to a breakout": within 2% of the 50-day high and above the 200-day average


def us_lists(s: dict) -> dict[str, list[str]]:
    """ticker -> names of the US lists it is on (only books decided at the US evening run)."""
    out: dict[str, list[str]] = {}
    for b, c in books(s).items():
        if c["run"] == "us_evening":
            for tk in c["candidates"]:
                out.setdefault(tk, []).append(b)
    return out


def live_prices(s: dict, tickers: list[str], today: pd.Timestamp) -> dict[str, float]:
    """Today's latest price per ticker (Yahoo daily bar of today, batch requests of 100)."""
    import yfinance as yf
    out = {}
    for i in range(0, len(tickers), 100):
        part = tickers[i:i + 100]
        syms = {tk: (s["universe"][tk]["yahoo"] if tk in s["universe"] else tk) for tk in part}
        try:
            raw = yf.download(list(syms.values()), period="1d", interval="1d", auto_adjust=True, progress=False,
                              group_by="ticker", threads=True)
        except Exception:  # noqa: BLE001
            continue
        for tk, sym in syms.items():
            try:
                df = raw[sym] if isinstance(raw.columns, pd.MultiIndex) else raw
                df = df.dropna(subset=["Close"])
                if len(df) and pd.Timestamp(df.index[-1]).tz_localize(None).normalize() == today:
                    out[tk] = float(df["Close"].iloc[-1])
            except Exception:  # noqa: BLE001
                pass
    return out


def check(close: pd.Series, price: float, today: pd.Timestamp, params: dict) -> dict:
    """The breakout rule on yesterday's history + today's live price. Pure: no network."""
    c = close[close.index < today].dropna()
    c = pd.concat([c, pd.Series([price], index=[today])])
    sig = signals.breakout({"close": c.to_frame("X")}, "X", **params).iloc[-1]
    hi = c.iloc[-params["high_days"]:].max()
    ma200 = c.iloc[-200:].mean() if len(c) >= 200 else float("nan")
    prev = c.iloc[-2] if len(c) > 1 else float("nan")
    return {"price": round(price, 4), "chg_today": price / prev - 1, "from_high": price / hi - 1,
            "high_50d": round(float(hi), 4), "above_200d": bool(price > ma200), "breakout": bool(sig["entry"] > 0)}


def main() -> int:
    s = load_settings()
    now = now_nl(s)
    b = s["bot"]
    if now.weekday() >= 5 or not (b["us_market_open"] <= now.strftime("%H:%M") < b["us_market_close"]):
        summary("US market closed: nothing to check")
        return DONE
    lists = us_lists(s)
    params = signals.SLEEVE_IDEAS["breakout"][1]
    state = load_state(s)
    held = {t["ticker"] for t in state["sleeves"]}
    max_order = s["risk"].get("max_order_weight", 1.0) * (state.get("last_equity") or s["project"]["starting_cash"])
    with bot_lock("radar_us", max_age_s=900):
        t0 = time.time()
        have = [tk for tk in lists if cache_file(tk, "live").exists()]
        today = pd.Timestamp(now.date())
        px = live_prices(s, have, today)
        if not px:
            summary("no live prices for today yet")
            return NOT_YET
        rows = []
        for tk in have:
            if tk not in px:
                continue
            close = pd.read_csv(cache_file(tk, "live"), index_col="Date", parse_dates=True)["Close"]
            r = check(close, px[tk], today, params)
            if r["breakout"] or (r["above_200d"] and r["from_high"] >= -NEAR):
                trades = "us" in lists[tk]
                rows.append({"ticker": tk, **r, "trades": trades, "held": tk in held,
                             "too_big": r["price"] > max_order,      # one share is more than the 1%-per-order rule
                             "lists": ["Nasdaq-100 sleeve" if x == "us" else "S&P 500 (watch)" for x in lists[tk]]})
    rows.sort(key=lambda r: (not r["breakout"], not r["trades"], -r["from_high"]))
    n_brk = sum(r["breakout"] for r in rows)
    write_json(path("logs", "radar_us.json"), {
        "at": now.isoformat(timespec="seconds"), "checked": len(px), "breakouts": n_brk,
        "near": len(rows) - n_brk, "near_pct": NEAR, "seconds": round(time.time() - t0, 1), "rows": rows})
    traded = [r["ticker"] for r in rows if r["breakout"] and r["trades"] and not r["too_big"]]
    summary(f"{len(px)} US stocks checked: {n_brk} breaking out now"
            + (f" (tradable: {', '.join(traded[:8])})" if traded else "") + f", {len(rows) - n_brk} within {NEAR:.0%}")
    return DONE


if __name__ == "__main__":
    sys.exit(main())
