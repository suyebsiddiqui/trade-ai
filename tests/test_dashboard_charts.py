"""Dashboard price charts: only tickers the bot knows are served; buys and sells are attached."""
import sys

import pytest

from src.config import ROOT, load_settings

sys.path.insert(0, str(ROOT / "dashboard"))
import charts  # noqa: E402

S = load_settings()


@pytest.mark.parametrize("bad", ["../.env", r"..\config", "NOPE", "", "A" * 20, "settings.toml"])
def test_unknown_or_unsafe_names_are_refused(bad):
    with pytest.raises(KeyError):
        charts.chart(S, bad, None)


def test_chart_has_bars_averages_and_the_bots_trades():
    state = {"core": {"ticker": "IGLN", "shares": 13, "entry_px": 74.28, "entry_date": "2026-12-08"},
             "sleeves": [], "pending": []}
    d = charts.chart(S, "IGLN", state)
    assert d["bars"] and len(d["sma"]["200"]) == len(d["bars"])
    assert any(h["open"] and h["shares"] == 13 and h["entry_px"] == 74.28 for h in d["holds"])


# ---------------------------------------------------------------- display-only indicators (dashboard/charts.py)
import numpy as np  # noqa: E402
import pandas as pd  # noqa: E402


def _bars_from(close, rng=2.0):
    c = pd.Series(close, dtype=float, index=pd.bdate_range("2024-01-01", periods=len(close)))
    return pd.DataFrame({"Open": c, "High": c + rng / 2, "Low": c - rng / 2, "Close": c, "Volume": 1000})


def test_rsi_uses_wilder_smoothing_on_a_known_series():
    # 14 moves of +1/-1 -> avg gain = avg loss = 0.5 -> RSI 50; then +2: gain (0.5*13+2)/14, loss 0.5*13/14 -> 56.667
    close = np.cumsum([100] + [1, -1] * 7 + [2])
    rsi = charts.indicators(_bars_from(close))["rsi"]
    assert rsi.iloc[:14].isna().all()
    assert rsi.iloc[14] == pytest.approx(50.0)
    assert rsi.iloc[15] == pytest.approx(100 * 8.5 / 15)
    up = charts.indicators(_bars_from(np.arange(100, 130)))["rsi"]
    assert up.iloc[-1] == pytest.approx(100.0)               # no losses at all


def test_atr_ema_bands_and_macd_on_known_series():
    close = [100.0] * 40
    df = _bars_from(close)
    df.iloc[14, df.columns.get_loc("High")] = 115.0           # one bar with a 16-point range (H 115, L 99)
    ind = charts.indicators(df)
    assert ind["atr_pct"].iloc[:13].isna().all()
    assert ind["atr_pct"].iloc[13] == pytest.approx(2 / 100)  # first ATR = plain mean of 14 true ranges
    assert ind["atr_pct"].iloc[14] == pytest.approx((2 * 13 + 16) / 14 / 100)   # Wilder step
    assert ind["ema9"].iloc[7] != ind["ema9"].iloc[7] and ind["ema9"].iloc[8] == pytest.approx(100)  # NaN, then full
    assert ind["bb_up"].iloc[19] == pytest.approx(100) and ind["bb_lo"].iloc[19] == pytest.approx(100)
    assert np.isnan(ind["macd"].iloc[24]) and ind["macd"].iloc[25] == pytest.approx(0)
    assert np.isnan(ind["macd_sig"].iloc[32]) and ind["macd_hist"].iloc[33] == pytest.approx(0)
    assert ind["hi52"].isna().all()                           # 40 bars: the 52-week window is never full


def test_indicators_have_no_look_ahead():
    rng = np.random.default_rng(7)
    close = 100 * np.exp(np.cumsum(rng.normal(0, 0.02, 320)))
    df = _bars_from(close)
    df["High"] += rng.uniform(0, 1, len(df)); df["Low"] -= rng.uniform(0, 1, len(df))
    full = charts.indicators(df)
    for t in (30, 120, 260, 319):
        part = charts.indicators(df.iloc[:t + 1])               # only data up to day t
        for k, s in full.items():
            a, b = s.iloc[t], part[k].iloc[t]
            assert (np.isnan(a) and np.isnan(b)) or a == pytest.approx(b), (k, t)


def test_chart_payload_carries_the_indicators():
    d = charts.chart(S, "IGLN", None)
    assert set(d["ind"]) >= {"ema9", "ema21", "bb_up", "bb_lo", "hi52", "lo52", "rsi", "macd", "macd_sig", "macd_hist", "atr_pct"}
    assert all(len(v) == len(d["bars"]) for v in d["ind"].values())
    assert all(v is None or 0 <= v <= 100 for v in d["ind"]["rsi"])
