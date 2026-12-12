"""Test the tester, on fake prices, before trusting it with real ones.

Pass ranges were fixed before the first run:
  planted edge  -> average trade between 0.6% and 1.2% (planted 1%, minus 0.1% round-trip cost)
  pure noise    -> average trade within 0.2% of -0.1% (just the cost)
  cheating      -> the look-ahead guard must raise
"""
import numpy as np
import pandas as pd
import pytest

from src import backtest

COST = 0.0005


def _fake_panel(edge: float, seed: int, n: int = 4000):
    rng = np.random.default_rng(seed)
    dates = pd.bdate_range("2000-01-03", periods=n)
    # flags on ~10% of days, never two in a row so each trade is exactly one day
    flag = rng.random(n) < 0.10
    flag[1:] &= ~flag[:-1]
    flag[-3:] = False
    r = rng.normal(0.0, 0.01, n)          # r[d] = open[d+1]/open[d] - 1
    r[1:] += edge * flag[:-1]             # bump the day after a flag (held from open d)
    opens = 100 * np.concatenate([[1.0], np.cumprod(1 + r)[:-1]])
    o = pd.DataFrame({"X": opens}, index=dates)
    panel = {"open": o, "high": o, "low": o, "close": o, "volume": o * 0 + 1}
    flags = pd.Series(flag, index=dates)
    return panel, flags


def _flag_signal(flags):
    def fn(panel):
        idx = panel["close"].index
        return pd.DataFrame({"X": flags.reindex(idx).astype(float).to_numpy()}, index=idx)
    return fn


def test_planted_edge_is_found():
    panel, flags = _fake_panel(edge=0.01, seed=1)
    res = backtest.run(panel, _flag_signal(flags)(panel), COST)
    avg = res.trades.ret.mean()
    assert res.trades.days.max() == 1
    assert 0.006 <= avg <= 0.012, f"average trade {avg:.4%}"


def test_pure_noise_finds_nothing():
    panel, flags = _fake_panel(edge=0.0, seed=2)
    res = backtest.run(panel, _flag_signal(flags)(panel), COST)
    avg = res.trades.ret.mean()
    assert abs(avg - (-2 * COST)) < 0.002, f"average trade {avg:.4%}"


def test_cheating_signal_is_blocked():
    panel, _ = _fake_panel(edge=0.0, seed=3, n=600)

    def cheat(p):
        c = p["close"]["X"]
        return pd.DataFrame({"X": (c.shift(-1) > c).astype(float)}, index=c.index)

    with pytest.raises(backtest.LookAheadError):
        backtest.check_no_lookahead(cheat, panel)


def test_honest_signal_passes_guard():
    panel, _ = _fake_panel(edge=0.0, seed=4, n=600)

    def honest(p):
        c = p["close"]["X"]
        ma = c.rolling(50, min_periods=50).mean()
        return pd.DataFrame({"X": (c > ma).astype(float)}, index=c.index)

    backtest.check_no_lookahead(honest, panel)


def test_missing_bar_does_not_break_trend_switch():
    from src import signals
    dates = pd.bdate_range("2020-01-01", periods=300)
    c = pd.Series(np.linspace(100, 200, 300), index=dates)
    c.iloc[250] = np.nan                      # one day with no bar (a real Yahoo gap)
    close = pd.DataFrame({"R": c, "S": 50.0})
    panel = {"open": close, "high": close, "low": close, "close": close, "volume": close}
    w = signals.trend_switch(panel, "R", "S", 200)
    assert (w["R"].iloc[251:] == 1.0).all(), "a single missing bar must not switch the core off"


def test_costs_charged_on_switch():
    dates = pd.bdate_range("2020-01-01", periods=5)
    o = pd.DataFrame({"X": [100.0] * 5}, index=dates)
    panel = {"open": o, "high": o, "low": o, "close": o, "volume": o}
    w = pd.DataFrame({"X": [1.0, 1.0, 0.0, 0.0, 0.0]}, index=dates)
    res = backtest.run(panel, w, COST)
    # buy at open of day 2, sell at open of day 4: two sides of cost on flat prices
    assert res.equity.iloc[-1] == pytest.approx((1 - COST) * (1 - COST))
