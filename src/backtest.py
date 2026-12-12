"""Backtest engine.

Timing: weights decided at the close of day t are held from the open of t+1 to the open of t+2.
So the return booked on row d is open[d+1] / open[d] - 1 using the weights decided at close d-1.
Costs: cost_per_side x turnover, charged on every rebalance at the open.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from typing import Callable

import numpy as np
import pandas as pd


class LookAheadError(RuntimeError):
    """A signal changed when future data was removed: it was peeking at days that hadn't happened."""


@dataclass
class Result:
    equity: pd.Series                 # account value, starts at 1.0
    daily: pd.Series                  # daily returns after costs
    held: pd.DataFrame                # weights actually held each day
    trades: pd.DataFrame              # one row per completed trade
    metrics: dict = field(default_factory=dict)


def run(panel: dict[str, pd.DataFrame], weights: pd.DataFrame, cost_per_side: float,
        start: str | None = None, end: str | None = None) -> Result:
    opens = panel["open"]
    weights = weights.reindex(opens.index).fillna(0.0)
    held = weights.shift(1).fillna(0.0)                   # decided at close d-1, held from open d
    fwd = opens.shift(-1) / opens - 1.0                   # open d -> open d+1
    if start or end:
        sl = slice(start, end)
        held, fwd, opens = held.loc[sl], fwd.loc[sl], opens.loc[sl]
    held = held.iloc[:-1]                                 # last day has no next open yet
    fwd = fwd.iloc[:-1]
    held.iloc[0] = 0.0                                    # every window starts in cash
    turnover = held.diff().abs().sum(axis=1)
    turnover.iloc[0] = 0.0
    gross = (held * fwd.fillna(0.0)).sum(axis=1)
    daily = gross - turnover * cost_per_side
    equity = (1.0 + daily).cumprod()
    trades = _trades(held, opens, cost_per_side)
    res = Result(equity=equity, daily=daily, held=held, trades=trades)
    res.metrics = metrics(res)
    return res


def _trades(held: pd.DataFrame, opens: pd.DataFrame, cost: float) -> pd.DataFrame:
    """A trade = a continuous run of days an asset is held. Entry at the first day's open,
    exit at the open after the last day (or still open at the end of the window)."""
    rows = []
    dates = held.index
    for asset in held.columns:
        on = held[asset].to_numpy() > 0
        i = 0
        n = len(on)
        while i < n:
            if not on[i]:
                i += 1
                continue
            j = i
            while j + 1 < n and on[j + 1]:
                j += 1
            entry_px = opens[asset].iloc[i]
            exit_idx = j + 1
            if exit_idx < len(opens):
                exit_px, closed = opens[asset].iloc[exit_idx], True
            else:
                exit_px, closed = opens[asset].iloc[j], False
            rows.append({
                "asset": asset, "entry": dates[i], "exit": opens.index[min(exit_idx, len(opens) - 1)],
                "days": j - i + 1, "ret": exit_px / entry_px - 1.0 - 2 * cost, "closed": closed,
            })
            i = j + 1
    return pd.DataFrame(rows, columns=["asset", "entry", "exit", "days", "ret", "closed"])


def metrics(res: Result) -> dict:
    eq = res.equity
    years = max((eq.index[-1] - eq.index[0]).days / 365.25, 1e-9)
    total = eq.iloc[-1] - 1.0
    cagr = eq.iloc[-1] ** (1 / years) - 1.0
    dd = (eq / eq.cummax() - 1.0).min()
    t = res.trades
    wins, losses = t.loc[t.ret > 0, "ret"].sum(), -t.loc[t.ret <= 0, "ret"].sum()
    vol = res.daily.std() * np.sqrt(252)
    return {
        "total_return": total,
        "cagr": cagr,
        "max_drawdown": dd,
        "return_per_drawdown": cagr / abs(dd) if dd < 0 else np.inf,
        "sharpe": (res.daily.mean() * 252) / vol if vol > 0 else np.nan,
        "trades": len(t),
        "win_rate": (t.ret > 0).mean() if len(t) else np.nan,
        "avg_trade": t.ret.mean() if len(t) else np.nan,
        "profit_factor": wins / losses if losses > 0 else np.inf,
        "years": years,
    }


def check_no_lookahead(signal_fn: Callable[[dict], pd.DataFrame], panel: dict[str, pd.DataFrame],
                       n_checks: int = 30, seed: int = 7, min_history: int = 260) -> None:
    """Cut the data off at random days and recompute the signal. If the signal on the cut-off
    day differs from the full-history signal for that day, it used future data."""
    full = signal_fn(panel)
    dates = panel["close"].index
    rng = np.random.default_rng(seed)
    picks = rng.choice(np.arange(min_history, len(dates) - 1), size=min(n_checks, len(dates) - min_history - 1),
                       replace=False)
    for k in sorted(picks):
        cut = dates[k]
        part = {f: df.loc[:cut] for f, df in panel.items()}
        a = signal_fn(part).loc[cut]
        b = full.loc[cut]
        if not np.allclose(a.to_numpy(dtype=float), b.to_numpy(dtype=float), equal_nan=True):
            raise LookAheadError(f"signal on {cut.date()} changes when later data is removed")
