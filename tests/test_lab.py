"""Algo lab: valid building-block rules, no look-ahead, stricter luck bar as ideas pile up, safe settings edits."""
import random
import tomllib

import numpy as np
import pandas as pd

from src import signals
from src.bots import lab


def panel(n_days=420, n_tk=12, seed=1):
    rng = np.random.default_rng(seed)
    idx = pd.bdate_range("2022-01-03", periods=n_days)
    close = pd.DataFrame(100 * np.exp(np.cumsum(rng.normal(0.0004, 0.012, (n_days, n_tk)), axis=0)),
                         index=idx, columns=[f"T{i}" for i in range(n_tk)])
    return {"open": close.shift(1).fillna(close), "high": close * 1.01, "low": close * 0.99, "close": close,
            "volume": close * 0 + 1e6}


def test_every_trigger_and_exit_runs_and_never_looks_ahead():
    p = panel()
    for trig, (grid, exits) in lab.TRIGGERS.items():
        for ex in exits:
            prm = {"trend_ma": 100, "trig": trig, "exit": ex, **{k: v[0] for k, v in grid.items()},
                   **{k: v[0] for k, v in lab.EXITS[ex].items()}}
            full = signals.combo(p, "T3", **prm)
            for day in p["close"].index[300::37]:
                part = signals.combo({k: v.loc[:day] for k, v in p.items()}, "T3", **prm).loc[day]
                assert (part == full.loc[day]).all(), (trig, ex, day)


def test_random_specs_are_sensible_and_neighbours_stay_on_the_grid():
    rng = random.Random(0)
    for _ in range(200):
        sp = lab.random_spec(rng)
        p = sp["params"]
        assert p["exit"] in lab.TRIGGERS[p["trig"]][1]                 # a dip rule never exits 'below_ma' etc.
        nb = lab.neighbors(p)
        assert 1 <= len(nb) <= 4 and all(len(x) == 1 for x in nb)
        assert lab.describe(sp)
    assert lab.spec_id(sp, "sp500") != lab.spec_id(sp, "eu50")


def test_luck_bar_gets_stricter_the_more_ideas_are_tried():
    assert lab.luck_bar(1) == 2.0
    assert lab.luck_bar(10) < lab.luck_bar(100) < lab.luck_bar(1000)
    assert abs(lab.tstat([0.01] * 10)) == 0.0 and lab.tstat([0.02, 0.01, 0.03, 0.015]) > 3


def test_new_lab_book_goes_to_auto_books_and_can_be_retired(tmp_path, monkeypatch):
    """Machine writes go only to config/auto_books.toml, through config.py: valid, merged, idempotent."""
    from src import config
    (tmp_path / "settings.toml").write_text('[project]\nname = "x"\n[equity.us]\nname = "a"\nidea = "breakout"\n'
                                            'run = "us_evening"\nslots = 1\nslot_weight = 0.05\ncandidates = ["AAPL"]\n')
    (tmp_path / "universe.toml").write_text('[universe.AAPL]\nyahoo = "AAPL"\n')
    (tmp_path / "auto_books.toml").write_text("# auto\n")
    for k, f in (("SETTINGS_PATH", "settings.toml"), ("UNIVERSE_PATH", "universe.toml"), ("AUTO_BOOKS_PATH", "auto_books.toml")):
        monkeypatch.setattr(config, k, tmp_path / f)
    sp = lab.random_spec(random.Random(3))
    block = lab.book_block("lab_abc12345", "nasdaq100", "lab_abc12345", sp, ["AAPL", "MSFT"], "2026-12-11",
                           {"slots": 3, "slot_weight": 0.05})
    assert config.add_auto_book("lab_abc12345", block)
    assert not config.add_auto_book("lab_abc12345", block)              # never twice
    s = config.load_settings()
    e = s["equity"]["lab_abc12345"]
    assert e["idea"] == "lab_abc12345" and e["run"] == "us_evening" and e["slots"] == 3 and s["equity"]["us"]
    assert "lab_abc12345" not in (tmp_path / "settings.toml").read_text()    # your settings file is never touched
    assert config.set_auto_book_watch_only("lab_abc12345", "test")
    assert config.set_auto_book_watch_only("lab_abc12345", "test")       # idempotent
    assert config.load_settings()["equity"]["lab_abc12345"]["trade"] is False
    assert not config.set_auto_book_watch_only("us", "test")             # hand-made books are never touched


def test_a_key_in_two_config_files_is_an_error(tmp_path, monkeypatch):
    import pytest
    from src import config
    (tmp_path / "settings.toml").write_text('[universe.AAPL]\nyahoo = "AAPL"\n')
    (tmp_path / "universe.toml").write_text('[universe.AAPL]\nyahoo = "MSFT"\n')
    monkeypatch.setattr(config, "SETTINGS_PATH", tmp_path / "settings.toml")
    monkeypatch.setattr(config, "UNIVERSE_PATH", tmp_path / "universe.toml")
    monkeypatch.setattr(config, "AUTO_BOOKS_PATH", tmp_path / "none.toml")
    with pytest.raises(ValueError, match="two config files"):
        config.load_settings()
