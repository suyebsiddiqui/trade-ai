"""Evening review bot: read-only digest, house rules re-checked from what actually happened."""
from datetime import datetime
from zoneinfo import ZoneInfo

from src.bots.review import build, order_checks, phone_text
from src.config import load_settings
from src.tick import due

S = load_settings()
S1 = {**S, "risk": {**S["risk"], "max_order_weight": 0.01}}      # the cap set tight, to test the check itself
DAY = "2026-12-08"
STATE = {"cash": 99000.0, "core": {"ticker": "IGLN", "shares": 13, "entry_px": 74.28, "entry_date": "2026-12-08"},
         "sleeves": [{"ticker": "MAR", "shares": 3, "entry_px": 280.0, "entry_date": "2026-12-07", "stop_px": 266.0,
                      "book": "us"}],
         "pending": [], "last_equity": 100000.0}
ALL_DONE = {b: {"date": DAY, "done": True, "last_code": 0, "summary": "ok"}
            for b in ("guard_am", "guard_pm", "data_eu", "scan_eu", "trader_eu", "data_us", "scan_us", "trader_us")}


def run(orders, equity=100000.0, gross=0.5, stopped=None, fx=None):
    return {"at": f"{DAY}T18:15:00+01:00", "cmd": "evening", "run": "evening", "dry_run": False, "orders": orders,
            "notes": [], "fills": [], "stopped": stopped, "equity": equity, "gross_after": gross, "fx": fx or {}}


def test_clean_day_has_no_problems():
    md, problems, eq = build(S, DAY, STATE, [run(["BUY 3 MAR LMT 281.4 + STOP 266 (us: breakout)"])], [], ALL_DONE,
                             [], {}, {"2026-12-07": 99000.0}, None)
    assert problems == [] and eq == 100000.0
    assert "+1,000 USD (+1.01%) since 2026-12-07" in md
    assert "House rules held" in md and "3 MAR" in md and "stop 266.0" in md


def test_buy_above_one_percent_is_flagged():
    assert order_checks([run(["BUY 4 MAR LMT 281.4 (us: breakout)"])], S1)         # 1,126 USD > 1% of 100k
    assert not order_checks([run(["BUY 3 MAR LMT 281.4 (us: breakout)"])], S1)     # 844 USD
    assert not order_checks([run(["SELL 400 MAR LMT 281.4 (us: exit)"])], S1)      # sells are never capped
    assert not order_checks([run(["BUY 240 CNDX LMT 290.0 (core: switch)"])], S)   # 69.6k: tested core sizing ok
    assert order_checks([run(["BUY 280 CNDX LMT 290.0 (core: switch)"])], S)       # 81.2k > 75% backstop


def test_eur_orders_are_converted_to_usd():
    line = "BUY 10 SEMI LMT 95.0 EUR (eu: dip)"                                    # 950 EUR = 1,045 USD at 1.10
    assert order_checks([run([line], fx={"EUR": 1.10})], S1)
    assert not order_checks([run([line], fx={"EUR": 1.00})], S1)


def test_dry_runs_are_ignored():
    r = run(["BUY 400 MAR LMT 281.4"])
    r["dry_run"] = True
    assert order_checks([r], S) == []


def test_over_invested_and_stopped_runs_are_flagged():
    assert any("invested" in p for p in order_checks([run([], gross=1.2)], S))
    assert any("STOPPED" in p for p in order_checks([run([], stopped="risk check failed")], S))


def test_missing_trader_and_watchdog_problem_are_flagged():
    st = {k: v for k, v in ALL_DONE.items() if k != "trader_us"}
    health = {"at": f"{DAY}T23:15:00+01:00", "checks": [{"name": "Positions", "level": "bad", "detail": "differ"}]}
    md, problems, _ = build(S, DAY, STATE, [run([])], [], st, ["x"], health, {}, None)
    assert any("Trader (US): not run today" in p for p in problems)
    assert any("watchdog Positions" in p for p in problems)
    assert phone_text(md, problems).startswith("🔴 Evening review: 2 problem(s)")


def test_closed_trades_and_realised_pnl():
    trades = [{"ticker": "IGLN", "book": "core", "entry_px": "74.28", "exit_px": "71.88", "shares": "947",
               "ret": "-0.0323", "pnl_usd": "-2304.15", "why": "core trim"}]
    md, _, _ = build(S, DAY, STATE, [run([])], trades, ALL_DONE, [], {}, {}, None)
    assert "Realised today: -2,304 USD" in md and "core trim" in md


def test_review_runs_once_at_the_2330_tick_on_weekdays():
    nl = ZoneInfo("Europe/Amsterdam")
    assert "review" in due(datetime(2026, 12, 8, 23, 30, tzinfo=nl), {}, S)[0]
    assert "review" not in due(datetime(2026, 12, 8, 22, 30, tzinfo=nl), {}, S)[0]
    assert "review" not in due(datetime(2026, 12, 8, 23, 30, tzinfo=nl), {"review": {"date": DAY, "done": True}}, S)[0]
    assert "review" not in due(datetime(2026, 12, 12, 23, 30, tzinfo=nl), {}, S)[0]       # Saturday
