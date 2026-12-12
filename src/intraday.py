"""Intraday study: hourly-bar rules (src/signals.py INTRADAY_IDEAS) on the US stock list, judged like the sleeves.

  python -m src.intraday             training window (settings [intraday]: 2024-01 -> 2025-12)
  python -m src.intraday --lock      locked test (2026 ->), runs ONCE; --force only after a code bug

Trade management (the same the live intraday bot would use):
  signal at a bar's close -> fill at the next bar's open (never on the day's last bar)
  stop: if a bar's low touches it, exit at the stop (at the open if the bar opened below it)
  exit signal at a bar's close -> sell at the next bar's open
  every position is sold at the open of the day's last bar: never held overnight
Costs: costs.cost_per_side on both sides. Data: data/intraday/<TICKER>.csv (Yahoo 1-hour bars, New York time).
"""
from __future__ import annotations

import argparse
import json
from datetime import datetime

import numpy as np
import pandas as pd

from src import signals
from src.config import load_settings, path
from src.sleeves import passes, show, stats, window


def load_bars(ticker: str) -> pd.DataFrame:
    return pd.read_csv(path("data", "intraday", f"{ticker}.csv"), index_col="Date", parse_dates=True)


def simulate(bars: pd.DataFrame, ticker: str, sig: pd.DataFrame, stop_pct: float | None, cost: float) -> pd.DataFrame:
    o, lo = bars["Open"].to_numpy(), bars["Low"].to_numpy()
    day = bars.index.normalize().to_numpy()
    n = len(bars)
    last = np.r_[day[1:] != day[:-1], True]                 # is this bar the last of its day?
    entry, exit_ = sig["entry"].to_numpy() > 0, sig["exit"].to_numpy() > 0
    stop_sig = sig["stop"].to_numpy()
    rows, i = [], 0
    while i < n - 1:
        if not entry[i] or last[i] or last[i + 1] or day[i + 1] != day[i]:
            i += 1
            continue
        k0 = i + 1
        px_in = o[k0]
        stop = stop_sig[i] if not np.isnan(stop_sig[i]) else px_in * (1 - stop_pct)
        if stop >= px_in:                                     # opened below the stop: the setup already failed
            i += 1
            continue
        k, px_out, why = k0, None, None
        while True:
            if last[k]:
                px_out, why = o[k], "flat-eod"
                break
            if k > k0 and o[k] <= stop:
                px_out, why = o[k], "stop-gap"
                break
            if lo[k] <= stop:
                px_out, why = stop, "stop"
                break
            if exit_[k]:
                k += 1
                px_out, why = o[k], "exit"
                break
            k += 1
        rows.append({"ticker": ticker, "entry": bars.index[k0], "exit": bars.index[k], "days": k - k0 + 1,
                     "ret": px_out / px_in - 1 - 2 * cost, "why": why})
        i = k
    return pd.DataFrame(rows, columns=["ticker", "entry", "exit", "days", "ret", "why"])


def check_no_lookahead(rule, bars: pd.DataFrame, params: dict, n_checks: int = 25, seed: int = 0) -> None:
    """A signal at bar t must not change when bars after t are removed."""
    full = rule(bars, **params)
    rng = np.random.default_rng(seed)
    for t in rng.integers(len(bars) // 3, len(bars) - 1, n_checks):
        cut = rule(bars.iloc[:t + 1], **params).iloc[-1]
        a, b = cut.fillna(-1).to_numpy(), full.iloc[t].fillna(-1).to_numpy()
        if not np.allclose(a, b):
            raise AssertionError(f"{rule.__name__}: signal at {bars.index[t]} uses later bars")


def basket(idea: str, tickers: list[str], bars: dict, overrides: dict, cost: float, guard: bool = False) -> pd.DataFrame:
    rule, central, _, stop_pct = signals.INTRADAY_IDEAS[idea]
    params = {**central, **overrides}
    out = []
    for i, tk in enumerate(tickers):
        if guard and i < 3:
            check_no_lookahead(rule, bars[tk], params)
        out.append(simulate(bars[tk], tk, rule(bars[tk], **params), stop_pct, cost))
    return pd.concat(out, ignore_index=True).sort_values("entry").reset_index(drop=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lock", action="store_true")
    ap.add_argument("--force", action="store_true")
    a = ap.parse_args()
    s = load_settings()
    w, cost = s["intraday"], s["costs"]["cost_per_side"]
    src = s
    for k in w["candidates_from"].split("."):          # e.g. "equity.us" -> the US stock sleeve's list
        src = src[k]
    tks = [t for t in src["candidates"] if path("data", "intraday", f"{t}.csv").exists()]
    bars = {t: load_bars(t) for t in tks}
    bars = {t: b for t, b in bars.items() if len(b) >= 7 * 120}       # need ~6 months for the daily trend filter
    tks = list(bars)

    if not a.lock:
        g = s["sleeves"]["gates_train"]
        rows, per = [], []
        for idea, (_, _, neighbors, _) in signals.INTRADAY_IDEAS.items():
            t = window(basket(idea, tks, bars, {}, cost, guard=True), w["train_start"], w["train_end"])
            st = stats(t)
            nb = min(stats(window(basket(idea, tks, bars, o, cost), w["train_start"], w["train_end"]))["profit_factor"]
                     for o in neighbors)
            ok = passes(st, g) and nb >= g["neighbor_min_profit_factor"]
            rows.append({"idea": idea, **st, "worst_neighbor_pf": nb, "pass": ok})
            for tk, tt in t.groupby("ticker"):
                per.append({"idea": idea, "ticker": tk, **stats(tt)})
        df = pd.DataFrame(rows)
        df.to_csv(path("results", "intraday_train.csv"), index=False)
        pd.DataFrame(per).to_csv(path("results", "intraday_train_by_ticker.csv"), index=False)
        surv = df[df["pass"]]["idea"].tolist()
        path("results", "intraday_survivors.json").write_text(json.dumps(surv))
        print(f"INTRADAY TRAINING {w['train_start']} -> {w['train_end']} ({len(tks)} US stocks, hourly bars, "
              f"cost {cost:.2%}/side)\n\n{show(df.drop(columns=['total', 'max_dd']))}\n\nSurvivors: {surv}")
        return

    lock = path("results", "lock", "intraday.json")
    if lock.exists() and not a.force:
        print(f"Locked test already run on {json.loads(lock.read_text())['run_at']}:\n\n{json.loads(lock.read_text())['table']}")
        return
    surv = json.loads(path("results", "intraday_survivors.json").read_text())
    if not surv:
        print("No intraday idea survived training: nothing to lock-test.")
        return
    g = s["sleeves"]["gates_lock"]
    rows = []
    for idea in surv:
        t = window(basket(idea, tks, bars, {}, cost, guard=True), w["lock_start"], None)
        t.to_csv(path("results", "lock", f"intraday_{idea}_trades.csv"), index=False)
        st = stats(t)
        rows.append({"idea": idea, **st, "pass": passes(st, g)})
    df = pd.DataFrame(rows)
    table = show(df.drop(columns=["total", "max_dd"]))
    print(f"INTRADAY LOCKED TEST {w['lock_start']} -> latest (run once)\n\n{table}")
    lock.write_text(json.dumps({"run_at": datetime.now().isoformat(timespec="seconds"), "table": table,
                                "passed": df[df["pass"]]["idea"].tolist()}, indent=2))


if __name__ == "__main__":
    main()
