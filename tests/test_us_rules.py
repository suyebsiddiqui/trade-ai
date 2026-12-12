"""The US rules added 2026-12-11 (rsi2, rs_leader): no look-ahead, and rs_leader ranks within its own basket."""
import numpy as np
import pandas as pd

from src import signals


def panel(n_days=400, n_tk=20, seed=0):
    rng = np.random.default_rng(seed)
    idx = pd.bdate_range("2022-01-03", periods=n_days)
    drift = np.linspace(-0.001, 0.003, n_tk)              # later tickers trend up harder
    close = pd.DataFrame(100 * np.exp(np.cumsum(rng.normal(drift, 0.008, (n_days, n_tk)), axis=0)),
                         index=idx, columns=[f"T{i}" for i in range(n_tk)])
    return {"open": close.shift(1).fillna(close), "high": close * 1.01, "low": close * 0.99, "close": close,
            "volume": close * 0 + 1e6}


def cut(p, day):
    return {k: v.loc[:day] for k, v in p.items()}


def test_rules_never_look_ahead():
    p = panel()
    for idea in ("rsi2", "rs_leader"):
        rule, central = signals.SLEEVE_IDEAS[idea][:2]
        for tk in ("T3", "T17"):
            full = rule(p, tk, **central)
            for day in p["close"].index[250::23]:
                part = rule(cut(p, day), tk, **central).loc[day]
                assert (part == full.loc[day]).all(), (idea, tk, day)


def test_rs_leader_picks_the_strongest_and_ranks_within_its_basket():
    p = panel()
    rule, central = signals.SLEEVE_IDEAS["rs_leader"][:2]
    entries = {t: rule(p, t, **central)["entry"].sum() for t in p["close"].columns}
    assert entries["T19"] > entries["T0"]                 # the strongest trend is a leader far more often
    # ranking within a basket of the 5 weakest: one of them becomes a 'leader' although it is weak overall
    weak = {k: v[["T0", "T1", "T2", "T3", "T4"]] for k, v in p.items()}
    assert sum(rule(weak, t, **central)["entry"].sum() for t in weak["close"].columns) > 0


def test_decide_passes_each_rule_only_its_own_basket():
    from src.decide import sleeve_signals
    p = panel()
    day = p["close"].index[-1]
    s = {"sleeves": {"candidates": []}}
    basket = ["T0", "T1", "T2", "T3", "T4"]
    sig, *_ = sleeve_signals(p, s, day, "rs_leader", basket)
    rule, central = signals.SLEEVE_IDEAS["rs_leader"][:2]
    own = {k: v[basket] for k, v in p.items()}
    for t in basket:
        assert (sig[t] == rule(own, t, **central).loc[day]).all()


def test_one_ticker_is_never_bought_by_two_books_on_one_night():
    from src import bot
    from src.config import load_settings
    from src.data import load_panel
    from src.decide import books, decide
    s = load_settings()
    tks = sorted({t for b in books(s).values() if b["run"] == "us_evening" for t in b["candidates"]})
    p = load_panel(tks, how="outer", folder="live")
    if p["close"].empty:
        import pytest
        pytest.skip("no cached US prices")
    for day in p["close"].index[-15:]:
        plan = decide({k: v.loc[:day] for k, v in p.items()}, s, bot.new_state(s), 100_000, None, False, day,
                      "us_evening", {"EUR": 1.1})
        buys = [o.ticker for o in plan.orders if o.action == "BUY"]
        assert len(buys) == len(set(buys)), (day, buys)


def test_us_session_day_ignores_one_ticker_priced_elsewhere():
    """ASML (Amsterdam line) has today's bar before the US closes: that must not make today the US session."""
    from src.bot import session_day
    from src.config import load_settings
    from src.decide import books
    s = load_settings()
    us = sorted({t for b in books(s).values() if b["run"] == "us_evening" for t in b["candidates"]})[:40]
    idx = pd.bdate_range("2026-12-01", periods=9)
    close = pd.DataFrame(100.0, index=idx, columns=us)
    close.iloc[-1, 1:] = np.nan                       # only the first ticker has a bar on the last day
    assert session_day({"close": close}, s, "us_evening") == idx[-2]
    close.iloc[-1, :] = 101.0                         # the whole basket has it: that day is the session
    assert session_day({"close": close}, s, "us_evening") == idx[-1]
