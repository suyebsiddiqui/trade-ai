"""Live trading stays blocked unless every one of the five locks is open; sizing is capped in live mode."""
import copy

from src.config import load_settings
from src.golive import locks, sizing_equity

S = load_settings()


def live(**kw):
    s = copy.deepcopy(S)
    s["broker"]["mode"] = "live"
    s["live"].update(kw)
    return s


OPEN = dict(port="4001", account="U1234567", arm_text="U1234567\n", ready=(True, "7 of 7"))


def test_paper_mode_never_counts_as_live():
    assert locks(S, **OPEN)[0].startswith("1.")


def test_all_five_open_allows_live():
    assert locks(live(), **OPEN) == []


def test_each_closed_lock_blocks_live():
    assert any(x.startswith("2.") for x in locks(live(), **{**OPEN, "port": None}))
    assert any("paper account" in x for x in locks(live(), **{**OPEN, "account": "DU999", "arm_text": "DU999"}))
    assert any(x.startswith("3.") and "missing" in x for x in locks(live(), **{**OPEN, "arm_text": None}))
    assert any(x.startswith("3.") and "not the live account" in x for x in locks(live(), **{**OPEN, "arm_text": "U7654321"}))
    assert any(x.startswith("4.") for x in locks(live(), **{**OPEN, "ready": (False, "0 of 7")}))
    assert locks(live(require_readiness=False), **{**OPEN, "ready": (False, "0 of 7")}) == []
    assert any(x.startswith("5.") for x in locks(live(max_capital_usd=0), **OPEN))


def test_live_sizes_off_the_cap_paper_does_not():
    assert sizing_equity(live(), 1_000_000) == S["live"]["max_capital_usd"] == 1000
    assert sizing_equity(S, 1_000_000) == 1_000_000


def test_connect_refuses_live_when_a_lock_is_closed(monkeypatch):
    import pytest
    from src import bot, golive
    monkeypatch.setattr(golive, "check", lambda s: ["4. readiness: the paper scorecard has not passed"])
    with pytest.raises(SystemExit, match="LIVE BLOCKED"):
        bot.connect(live(), False, bot.new_state(S))
