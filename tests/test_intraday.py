"""Intraday study: rules never peek at later bars, and the simulator never holds a position overnight."""
import pandas as pd
import pytest

from src import intraday, signals
from src.config import path

TK = "AAPL"


@pytest.fixture(scope="module")
def bars():
    if not path("data", "intraday", f"{TK}.csv").exists():
        pytest.skip("no hourly data")
    return intraday.load_bars(TK)


@pytest.mark.parametrize("idea", list(signals.INTRADAY_IDEAS))
def test_intraday_rules_have_no_lookahead(bars, idea):
    rule, central, _, _ = signals.INTRADAY_IDEAS[idea]
    intraday.check_no_lookahead(rule, bars, central, n_checks=40, seed=1)


@pytest.mark.parametrize("idea", list(signals.INTRADAY_IDEAS))
def test_flat_every_night_and_costs_on(bars, idea):
    rule, central, _, stop_pct = signals.INTRADAY_IDEAS[idea]
    t = intraday.simulate(bars, TK, rule(bars, **central), stop_pct, 0.0005)
    assert len(t) >= 3                       # gap reversals are rare: a handful per stock
    assert (t["entry"].dt.normalize() == t["exit"].dt.normalize()).all()           # same-day exit, always
    assert (t["entry"].dt.strftime("%H:%M") <= "14:30").all()                       # entries leave time to exit
    assert t.ret.max() < 1 and set(t.why) <= {"flat-eod", "stop", "stop-gap", "exit"}


def test_planted_edge_is_found():
    """Test the tester: a stock that always rises from each bar's open to the last bar's open must show profit."""
    idx = pd.date_range("2024-01-02 09:30", periods=7, freq="h").append(
        [pd.date_range(f"2024-01-{d:02d} 09:30", periods=7, freq="h") for d in range(3, 30)])
    o = pd.Series(range(len(idx)), index=idx, dtype=float) * 0.5 + 100
    b = pd.DataFrame({"Open": o, "High": o + 0.6, "Low": o - 0.1, "Close": o + 0.5, "Volume": 1}, index=idx)
    sig = pd.DataFrame({"entry": 1.0, "exit": 0.0, "stop": float("nan")}, index=idx)
    t = intraday.simulate(b, "X", sig, 0.02, 0.0005)
    assert len(t) > 0 and t.ret.mean() > 0
