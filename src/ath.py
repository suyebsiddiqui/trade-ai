"""All-time-high breakout study (the user's rule, src/signals.py ATH_IDEA) on every stock we have:
Nasdaq-100 + S&P 500 + the 18 EU stocks, with FULL price history (data/ath/, Yahoo max) so "all-time high" is real.

  python -m src.ath              training window (settings [windows]: entries 2022-2024)
  python -m src.ath --lock       locked test (2025 ->), runs ONCE; --force only after a code bug

Trade management:
  signal at the close -> buy at the next open
  take profit: sell at entry x (1 + target); if a day OPENS above it, sell at that open
  trailing stop: (1 - trail) x the highest price since the buy; only moves up; if a day OPENS below it, sell
    at that open. If one day touches both, the stop counts (we can't know which came first: the cautious choice)
  no time limit; costs.cost_per_side on both sides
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

SIM_FROM = "2021-06-01"          # trades start here (history before it only feeds the all-time high)


def load(ticker: str) -> pd.DataFrame:
    return pd.read_csv(path("data", "ath", f"{ticker}.csv"), index_col="Date", parse_dates=True)


def simulate(df: pd.DataFrame, ticker: str, entry: np.ndarray, target: float, trail: float, cost: float,
             start: int = 0) -> pd.DataFrame:
    o, hi, lo, c = (df[k].to_numpy() for k in ("Open", "High", "Low", "Close"))
    dates, n, rows, i = df.index, len(df), [], start
    while i < n - 1:
        if not entry[i]:
            i += 1
            continue
        k0 = i + 1
        px_in = o[k0]
        tgt, peak = px_in * (1 + target), px_in
        stop = peak * (1 - trail)
        k, px_out, why = k0, None, None
        while k < n:
            if k > k0 and o[k] <= stop:
                px_out, why = o[k], "trail-gap"
                break
            if k > k0 and o[k] >= tgt:
                px_out, why = o[k], "target-gap"
                break
            if lo[k] <= stop:
                px_out, why = stop, "trail"
                break
            if hi[k] >= tgt:
                px_out, why = tgt, "target"
                break
            peak = max(peak, hi[k])
            stop = peak * (1 - trail)
            k += 1
        if px_out is None:
            k, px_out, why = n - 1, c[n - 1], "open"
        rows.append({"ticker": ticker, "entry": dates[k0], "exit": dates[k], "days": k - k0 + 1,
                     "ret": px_out / px_in - 1 - 2 * cost, "why": why})
        i = k
    return pd.DataFrame(rows, columns=["ticker", "entry", "exit", "days", "ret", "why"])


def signal(df: pd.DataFrame, ticker: str, margin: float) -> np.ndarray:
    panel = {"close": df[["Close"]].rename(columns={"Close": ticker})}
    return signals.ATH_IDEA[0](panel, ticker, margin=margin)["entry"].to_numpy() > 0


def check_no_lookahead(df: pd.DataFrame, ticker: str, margin: float, n_checks: int = 25, seed: int = 0) -> None:
    full = signal(df, ticker, margin)
    rng = np.random.default_rng(seed)
    for t in rng.integers(len(df) // 2, len(df) - 1, n_checks):
        if signal(df.iloc[:t + 1], ticker, margin)[-1] != full[t]:
            raise AssertionError(f"ath_breakout uses later bars ({ticker} {df.index[t].date()})")


def basket(data: dict, overrides: dict, cost: float, guard: bool = False) -> pd.DataFrame:
    p = {**signals.ATH_IDEA[1], **overrides}
    out = []
    for i, (tk, df) in enumerate(data.items()):
        if guard and i < 5:
            check_no_lookahead(df, tk, p["margin"])
        start = int(df.index.searchsorted(pd.Timestamp(SIM_FROM)))
        out.append(simulate(df, tk, signal(df, tk, p["margin"]), p["target"], p["trail"], cost, start))
    return pd.concat(out, ignore_index=True).sort_values("entry").reset_index(drop=True)


def concentration(t: pd.DataFrame) -> str:
    by = t.groupby("ticker")["ret"].sum().sort_values(ascending=False)
    lines = [f"  {len(by)} stocks traded, {int((by > 0).sum())} with a profit; top 5: "
             + ", ".join(f"{k} {v:+.0%}" for k, v in by.head(5).items())]
    for n in (5, 10):
        rest = t[~t.ticker.isin(by.index[:n])]
        st = stats(rest)
        lines.append(f"  without the top {n}: avg {st['avg_trade']:+.2%}, profit factor {st['profit_factor']:.2f}")
    why = t.why.value_counts(normalize=True)
    lines.append("  exits: " + ", ".join(f"{k} {v:.0%}" for k, v in why.items()))
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lock", action="store_true")
    ap.add_argument("--force", action="store_true")
    a = ap.parse_args()
    s = load_settings()
    w, cost = s["windows"], s["costs"]["cost_per_side"]
    data = {f.stem: load(f.stem) for f in sorted(path("data", "ath").glob("*.csv"))}

    if not a.lock:
        g = s["sleeves"]["gates_train"]
        t = window(basket(data, {}, cost, guard=True), w["train_start"], w["train_end"])
        st = stats(t)
        nb = {json.dumps(o): stats(window(basket(data, o, cost), w["train_start"], w["train_end"]))["profit_factor"]
              for o in signals.ATH_IDEA[2]}
        ok = passes(st, g) and min(nb.values()) >= g["neighbor_min_profit_factor"]
        df = pd.DataFrame([{"idea": "ath_breakout", **st, "worst_neighbor_pf": min(nb.values()), "pass": ok}])
        df.to_csv(path("results", "ath_train.csv"), index=False)
        path("results", "ath_survivors.json").write_text(json.dumps(["ath_breakout"] if ok else []))
        print(f"ALL-TIME-HIGH BREAKOUT, TRAINING {w['train_start']} -> {w['train_end']} ({len(data)} stocks)\n")
        print(show(df.drop(columns=["total", "max_dd"])))
        print("\nneighbour settings (profit factor): " + ", ".join(f"{k} {v:.2f}" for k, v in nb.items()))
        print(concentration(t))
        print("\nPASS -> locked test allowed" if ok else "\nFAIL -> no locked test, not traded")
        return

    lock = path("results", "lock", "ath.json")
    if lock.exists() and not a.force:
        print(f"Locked test already run on {json.loads(lock.read_text())['run_at']}:\n\n{json.loads(lock.read_text())['table']}")
        return
    if not json.loads(path("results", "ath_survivors.json").read_text()):
        print("The rule did not survive training: nothing to lock-test.")
        return
    t = window(basket(data, {}, cost, guard=True), w["lock_start"], None)
    t.to_csv(path("results", "lock", "ath_trades.csv"), index=False)
    st = stats(t)
    df = pd.DataFrame([{"idea": "ath_breakout", **st, "pass": passes(st, s["sleeves"]["gates_lock"])}])
    table = show(df.drop(columns=["total", "max_dd"]))
    print(f"ALL-TIME-HIGH BREAKOUT, LOCKED TEST {w['lock_start']} -> latest (run once)\n\n{table}\n{concentration(t)}")
    lock.write_text(json.dumps({"run_at": datetime.now().isoformat(timespec="seconds"), "table": table,
                                "passed": df[df["pass"]]["idea"].tolist()}, indent=2))


if __name__ == "__main__":
    main()
