"""All-time-high breakout (the user's rule): no look-ahead; +15% target and 5% trailing stop behave as written."""
import numpy as np
import pandas as pd

from src import ath


def frame(o, h, l, c):
    idx = pd.bdate_range("2024-01-01", periods=len(o))
    return pd.DataFrame({"Open": o, "High": h, "Low": l, "Close": c}, index=idx)


def test_signal_only_on_the_crossing_day_and_no_lookahead():
    c = [100, 101, 102, 100, 103.1, 104, 105]   # day 1: 101 vs 100 = +1% -> cross; day 2: +0.99% no; day 4: 103.1 vs 102 = +1.08%
    df = frame(c, c, c, c)
    sig = ath.signal(df, "X", 0.01)
    assert list(np.flatnonzero(sig)) == [1, 4]            # day 5/6 are already above: no new signal
    ath.check_no_lookahead(frame(*[list(np.linspace(1, 50, 300))] * 4), "X", 0.01, n_checks=20)


def test_take_profit_at_15_percent():
    o = [100, 100, 104, 110]; h = [100, 105, 116, 111]; l = [100, 99, 103, 108]; c = [100, 104, 115, 110]
    t = ath.simulate(frame(o, h, l, c), "X", np.array([True, False, False, False]), 0.15, 0.05, 0.0)
    assert t.iloc[0].why == "target" and abs(t.iloc[0].ret - 0.15) < 1e-12


def test_trailing_stop_follows_the_high():
    o = [100, 100, 108, 110, 106]; h = [100, 105, 112, 111, 107]; l = [100, 99, 107, 105.5, 100]
    c = [100, 104, 110, 107, 101]
    t = ath.simulate(frame(o, h, l, c), "X", np.array([True, False, False, False, False]), 0.15, 0.05, 0.0)
    r = t.iloc[0]                                          # peak 112 -> stop 106.4, hit on day 3 (low 105.5)
    assert r.why == "trail" and abs(r.ret - (112 * 0.95 / 100 - 1)) < 1e-12
