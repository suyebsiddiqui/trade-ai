"""Retire bot: a strategy failing any test stops trading, never touching your settings.toml; research is queued."""
from src.bots.retire import verdict
from src.config import load_settings

S = load_settings()
GOOD = {"train": 1.6, "history": {"pass": True, "pf": 1.5}, "lock": 1.8}


def test_passing_all_three_keeps_the_strategy():
    assert verdict(S, GOOD) == (True, "passes all three tests")


def test_any_failed_test_retires():
    assert verdict(S, {**GOOD, "train": 1.2})[0] is False
    assert verdict(S, {**GOOD, "history": {"pass": False, "why": "good years 40% < 60%"}})[0] is False
    k, why = verdict(S, {**GOOD, "lock": 1.06})
    assert k is False and "locked test PF 1.06" in why


def test_missing_results_are_never_guessed():
    assert verdict(S, {**GOOD, "lock": None})[0] is None


def test_retired_book_becomes_watch_only_via_auto_books(tmp_path, monkeypatch):
    from src import config
    (tmp_path / "settings.toml").write_text('[equity.x]\nname = "X"\nidea = "breakout"\nrun = "evening"\nslots = 1\n'
                                            'slot_weight = 0.05\ncandidates = ["A"]\n')
    (tmp_path / "auto_books.toml").write_text("# auto\n")
    for k, f in (("SETTINGS_PATH", "settings.toml"), ("UNIVERSE_PATH", "none.toml"), ("AUTO_BOOKS_PATH", "auto_books.toml")):
        monkeypatch.setattr(config, k, tmp_path / f)
    assert config.load_settings()["equity"]["x"].get("trade", True) is True
    assert config.retire_book("x", "locked test PF 1.06 < 1.2", "2026-12-12")
    assert not config.retire_book("x", "again", "2026-12-12")                  # once
    e = config.load_settings()["equity"]["x"]
    assert e["trade"] is False and "1.06" in e["retired"]
    assert "retired" not in (tmp_path / "settings.toml").read_text()            # your file untouched


def test_lab_works_the_research_queue_first(tmp_path, monkeypatch):
    from src.bots import lab
    from src.bots.common import write_json
    q = tmp_path / "q.json"
    monkeypatch.setattr(lab, "QUEUE", lambda: q)
    assert lab.next_basket(0) == ("nasdaq100", None)                           # no queue: normal rotation
    write_json(q, [{"basket": "stocks", "book": "eu", "why": "x", "at": "t", "done": False}])
    assert lab.next_basket(0)[0] == "stocks" and lab.next_basket(5)[0] == "stocks"
    lab.close_queue("stocks", "lab_abc")
    assert lab.next_basket(0) == ("nasdaq100", None)


def test_a_retired_book_still_exits_what_it_holds_but_buys_nothing():
    import copy
    import numpy as np
    import pandas as pd
    from src import bot
    from src.decide import decide
    s = copy.deepcopy(S)
    s["equity"] = {}
    s["retired"] = []
    tk = next(t for t in s["sleeves"]["candidates"] if t not in (s["core"]["risk_asset"], s["core"]["safe_asset"], "CSPX"))
    idx = pd.bdate_range("2025-01-06", periods=260)
    vals = {k: np.linspace(80, 82, 260) for k in s["sleeves"]["candidates"]}
    vals[tk] = np.r_[np.linspace(50, 100, 250), np.linspace(99, 80, 10)]         # fell below its 20-day average: exit
    close = pd.DataFrame(vals, index=idx)
    panel = {"close": close, "open": close, "high": close * 1.01, "low": close * 0.99}
    st = bot.new_state(s)
    st["sleeves"] = [{"ticker": tk, "shares": 10, "entry_px": 60, "entry_date": "2025-06-02", "stop_px": 40,
                      "stop_ref": "x", "book": "sleeve"}]
    from src import decide as dmod
    real = dmod.books
    dmod.books = lambda s_: {k: {**v, "trade": False} if k == "sleeve" else v for k, v in real(s_).items()}
    try:
        plan = decide(panel, s, st, 100_000, None, False, idx[-1], "evening", {"EUR": 1.1})
    finally:
        dmod.books = real
    sells = [o for o in plan.orders if o.ticker == tk and o.action == "SELL"]
    buys = [o for o in plan.orders if o.action == "BUY" and o.book == "sleeve"]
    assert sells and not buys
