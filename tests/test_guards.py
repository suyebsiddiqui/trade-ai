"""Guards that only make the bot do less: broken bars are skipped, a long slide stops new buys."""
import numpy as np
import pandas as pd

from src.decide import bad_bars


def panel(vals: dict[str, list[float]]):
    idx = pd.bdate_range("2026-01-05", periods=len(next(iter(vals.values()))))
    close = pd.DataFrame(vals, index=idx)
    return {"close": close, "open": close, "high": close * 1.01, "low": close * 0.99}, idx[-1]


def test_broken_bars_are_flagged_and_normal_ones_are_not():
    p, day = panel({"OK": [100, 101, 102], "SPIKE": [100, 101, 190], "ZERO": [100, 101, 0.0], "DROP": [100, 100, 99]})
    bad = bad_bars(p, day, 0.5)
    assert set(bad) == {"SPIKE", "ZERO"} and "+88%" in bad["SPIKE"]


def test_a_ticker_with_no_bar_today_is_not_judged():
    p, day = panel({"A": [100, 101, np.nan]})
    assert bad_bars(p, day, 0.5) == {}


def test_bad_bar_blocks_both_buy_and_sell_and_drawdown_brake_blocks_buys(monkeypatch):
    from src import bot
    from src.config import load_settings
    from src.decide import decide
    s = load_settings()
    s["equity"] = {}                                         # only the ETF sleeve, to keep it small
    tk = next(t for t in s["sleeves"]["candidates"] if t not in (s["core"]["risk_asset"], s["core"]["safe_asset"], "CSPX"))
    n = 260
    up = list(np.linspace(50, 100, n))                       # a clean uptrend that makes new highs: a breakout signal
    vals = {k: list(np.linspace(80, 82, n)) for k in s["sleeves"]["candidates"]}
    vals[tk] = up[:-1] + [up[-2] * 2.2]                      # ... but the last bar is broken (+120%)
    for c in (s["core"]["risk_asset"], s["core"]["safe_asset"]):
        vals[c] = list(np.linspace(80, 82, n))
    p, day = panel(vals)
    st = bot.new_state(s)
    plan = decide(p, s, st, 100_000, None, False, day, "evening", {"EUR": 1.1})
    assert not [o for o in plan.orders if o.ticker == tk]
    assert any(f"data check: {tk} skipped" in n for n in plan.notes)
    st["sleeves"] = [{"ticker": tk, "shares": 10, "entry_px": 60, "entry_date": str(p["close"].index[-30].date()),
                      "stop_px": 50, "stop_ref": "x", "book": "sleeve"}]
    plan = decide(p, s, st, 100_000, None, False, day, "evening", {"EUR": 1.1})
    assert not [o for o in plan.orders if o.ticker == tk and o.action == "SELL"]          # held, not sold on a bad bar
    st = bot.new_state(s)
    st["peak_equity"] = 130_000                              # 100k is 23% below the peak
    plan = decide(p, s, st, 100_000, None, False, day, "evening", {"EUR": 1.1})
    assert "below its peak" in (plan.entries_blocked or "")
    assert not [o for o in plan.orders if o.action == "BUY" and o.book != "core"]
