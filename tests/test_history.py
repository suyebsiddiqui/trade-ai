"""History test (2015-2021): judged per year, so one lucky year can't carry a rule; only that window counts."""
import pandas as pd

from src.config import load_settings
from src.history import judge

S = load_settings()


def trades(per_year: dict[int, list[float]]) -> pd.DataFrame:
    rows = []
    for y, rets in per_year.items():
        for i, r in enumerate(rets):
            d = pd.Timestamp(f"{y}-03-01") + pd.Timedelta(days=7 * i)
            rows.append({"ticker": "X", "entry": d, "exit": d + pd.Timedelta(days=5), "days": 5, "ret": r, "why": "exit"})
    return pd.DataFrame(rows)


def test_steady_rule_passes():
    t = trades({y: [0.03, -0.01, 0.02, -0.01, 0.02, 0.01] for y in range(2015, 2022)})
    r = judge(S, t)
    assert r["pass"] and r["trades"] == 42 and r["good_years"] == 1.0 and len(r["years"]) == 7


def test_one_lucky_year_fails_the_good_years_check():
    bad = [-0.02, -0.01, 0.01, -0.02, -0.01, 0.005]
    t = trades({**{y: bad for y in range(2015, 2021)}, 2021: [0.3, 0.25, 0.2, 0.3, 0.2, 0.25]})
    r = judge(S, t)
    assert r["pf"] > S["history"]["min_profit_factor"]          # the total looks fine ...
    assert not r["pass"] and "good years" in r["why"]          # ... but 6 of 7 years lost money


def test_only_the_history_window_counts_and_few_trades_fail():
    t = trades({2023: [0.05] * 40, 2016: [0.02, 0.03]})         # 2023 is training data: ignored here
    r = judge(S, t)
    assert r["trades"] == 2 and not r["pass"] and "only 2 trades" in r["why"]


def test_every_year_is_tagged_with_its_test():
    from src.history import all_years, period_of
    assert [period_of(S, y) for y in (2015, 2021, 2022, 2024, 2025, 2026)] == \
        ["history", "history", "training", "training", "locked", "locked"]
    ys = all_years(S, trades({2014: [0.01] * 3, 2016: [0.02] * 3, 2023: [0.01] * 3, 2025: [-0.01] * 3}))
    assert [(y["year"], y["period"]) for y in ys] == [(2016, "history"), (2023, "training"), (2025, "locked")]  # 2014 = warm-up
