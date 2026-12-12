"""The account simulator must agree with the simpler engines it is built from."""
import pandas as pd
import pytest

from src import backtest, signals
from src.account import precompute, simulate
from src.config import load_settings
from src.data import load_panel
from src.sleeves import basket_trades, window


@pytest.fixture(scope="module")
def setup():
    s = load_settings()
    keys = list(dict.fromkeys([s["core"]["risk_asset"], s["core"]["safe_asset"], "CSPX", *s["sleeves"]["candidates"]]))
    panel = load_panel(keys, how="outer")
    return s, panel, precompute(panel, s)


def test_core_only_matches_core_backtest(setup):
    s, panel, pre = setup
    w = s["windows"]
    acc = simulate(panel, s, w["train_start"], w["train_end"], core_weight=1.0, slots=0, pre=pre)
    c = s["core"]
    core_panel = load_panel([c["risk_asset"], c["safe_asset"]])
    ref = backtest.run(core_panel, signals.trend_switch(core_panel, c["risk_asset"], c["safe_asset"], c["ma_days"]),
                       s["costs"]["cost_per_side"], w["train_start"], w["train_end"])
    # account is valued at the close, the engine at the next open: allow a small gap
    assert acc.metrics["total_return"] == pytest.approx(ref.metrics["total_return"], abs=0.03)


def test_unlimited_slots_reproduce_sleeve_trades(setup):
    s, panel, pre = setup
    w = s["windows"]
    acc = simulate(panel, s, w["train_start"], w["train_end"], core_weight=0.0, slots=99, slot_weight=0.01, pre=pre)
    ref = window(basket_trades(panel, "breakout", s["sleeves"]["candidates"], {}, s["costs"]["cost_per_side"], False),
                 w["train_start"], w["train_end"])
    closed = ref[ref.why != "open"]
    # same rule, same fills -> nearly the same trades (edges of the window may differ by a trade or two)
    assert abs(len(acc.trades) - len(closed)) <= 3
    assert acc.trades.ret.mean() == pytest.approx(closed.ret.mean(), abs=0.002)


def test_never_more_than_three_slots(setup):
    s, panel, pre = setup
    acc = simulate(panel, s, s["windows"]["train_start"], None, pre=pre)
    assert acc.slots_used.max() <= 3
