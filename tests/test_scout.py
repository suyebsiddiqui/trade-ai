"""Scout bot: finds untested (idea, basket) pairs, reads training / locked-test output, writes a valid new book."""
import tomllib

from src.bots.scout import book_block, parse_lock, parse_training, untested

TRAIN = """TRAINING FUNNEL [nasdaq100] 2022-01-01 -> 2024-12-31  (each idea as a basket over 100 tickers)

     idea  trades avg_trade profit_factor worst_neighbor_pf  pass failed_on
  dip_buy    1663      0.3%          1.22              1.03 False        pf
 breakout    1107      1.1%          1.40              1.31  True
     rsi2    1890      0.3%          1.24              1.13 False        pf
rs_leader     431      2.1%          1.62              1.61  True

Survivors: ['breakout', 'rs_leader']   (per-ticker breakdown: results/sleeves_nasdaq100_train_by_ticker.csv)
"""
LOCK = """LOCKED TEST 2025-01-01 -> latest (run once)

     idea  trades win_rate avg_trade profit_factor    total max_dd avg_days  pass
rs_leader     257    33.5%      5.6%          2.28 94007.4% -99.5%    19.65  True
"""


def test_reads_training_output():
    surv, rows = parse_training(TRAIN)
    assert surv == ["breakout", "rs_leader"]
    assert rows["rs_leader"] == {"trades": "431", "avg_trade": "2.1%", "profit_factor": "1.62",
                                 "worst_neighbor_pf": "1.61", "pass": True}
    assert rows["rsi2"]["pass"] is False


def test_reads_locked_test_output():
    assert parse_lock(LOCK, "rs_leader")["pass"] is True
    assert parse_lock(LOCK.replace("19.65  True", "19.65 False"), "rs_leader")["pass"] is False
    assert parse_lock(LOCK, "rsi2") is None


def test_finds_untested_pairs(tmp_path):
    (tmp_path / "sleeves_nasdaq100_train.csv").write_text("idea,trades\nbreakout,1\nrsi2,2\n")
    baskets = {"nasdaq100": ("_nasdaq100", "us_evening", "Nasdaq-100"), "sp500": ("_sp500", "us_evening", "S&P 500")}
    assert untested(["breakout", "rsi2", "rs_leader"], baskets, tmp_path) == \
        [("nasdaq100", ["rs_leader"]), ("sp500", ["breakout", "rsi2", "rs_leader"])]


def test_new_book_is_valid_settings_and_small():
    block = book_block("sp500_rs_leader", "sp500", "rs_leader", "S&P 500", "us_evening", ["AAPL", "MSFT"], "2026-12-11")
    e = tomllib.loads(block)["equity"]["sp500_rs_leader"]
    assert e["idea"] == "rs_leader" and e["run"] == "us_evening" and e["candidates"] == ["AAPL", "MSFT"]
    assert e["slots"] * e["slot_weight"] <= 0.15 + 1e-9 and e["basket"] == "sp500"
