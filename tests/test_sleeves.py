"""Trade-management checks for the sleeve simulator, on hand-made prices."""
import pandas as pd
import pytest

from src.sleeves import simulate

COST = 0.0


def _panel(opens, lows, closes):
    idx = pd.bdate_range("2024-01-01", periods=len(opens))
    f = lambda v: pd.DataFrame({"X": v}, index=idx)  # noqa: E731
    return {"open": f(opens), "high": f(closes), "low": f(lows), "close": f(closes), "volume": f(opens)}


def _sig(n, entries=(), exits=()):
    idx = pd.bdate_range("2024-01-01", periods=n)
    s = pd.DataFrame({"entry": 0.0, "exit": 0.0}, index=idx)
    s.iloc[list(entries), 0] = 1.0
    s.iloc[list(exits), 1] = 1.0
    return s


def test_exit_signal_sells_next_open():
    p = _panel([100, 100, 102, 104, 106], [99, 99, 101, 103, 105], [100, 101, 103, 105, 107])
    t = simulate(p, "X", _sig(5, entries=[0], exits=[2]), stop=0.10, max_days=99, cost=COST)
    assert t.iloc[0].ret == pytest.approx(104 / 100 - 1) and t.iloc[0].why == "exit"


def test_stop_hit_exits_at_stop_price():
    p = _panel([100, 100, 99, 95, 96], [99, 99, 89, 94, 95], [100, 99, 95, 95, 96])
    t = simulate(p, "X", _sig(5, entries=[0]), stop=0.10, max_days=99, cost=COST)
    assert t.iloc[0].ret == pytest.approx(-0.10) and t.iloc[0].why == "stop"


def test_gap_below_stop_exits_at_open():
    p = _panel([100, 100, 80, 81, 82], [99, 99, 79, 80, 81], [100, 99, 80, 81, 82])
    t = simulate(p, "X", _sig(5, entries=[0]), stop=0.10, max_days=99, cost=COST)
    assert t.iloc[0].ret == pytest.approx(-0.20) and t.iloc[0].why == "stop-gap"


def test_max_days_forces_exit():
    p = _panel([100] * 8, [99] * 8, [100] * 8)
    t = simulate(p, "X", _sig(8, entries=[0]), stop=0.10, max_days=3, cost=COST)
    assert t.iloc[0].days == 4 and t.iloc[0].why == "max-days"  # held 3 full days, sold at 4th open


def test_costs_both_sides():
    p = _panel([100, 100, 100, 100], [99] * 4, [100] * 4)
    t = simulate(p, "X", _sig(4, entries=[0], exits=[1]), stop=0.10, max_days=99, cost=0.0005)
    assert t.iloc[0].ret == pytest.approx(-0.001)
