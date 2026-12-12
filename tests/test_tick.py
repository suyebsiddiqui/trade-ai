"""Scheduler timing: which bot is due at which Netherlands time, in which order, waiting for which other bot."""
from datetime import datetime
from zoneinfo import ZoneInfo

from src.bots.registry import BOTS, BY_NAME
from src.config import load_settings
from src.tick import due as _due


def due(now, st, s):
    """The once-a-day bots and the watchdog (the always-on executor is checked in its own test)."""
    jobs, missed = _due(now, st, s)
    return [j for j in jobs if j not in ("live", "radar_us", "scout", "lab")], missed

S = load_settings()
NL = ZoneInfo("Europe/Amsterdam")
DAY = "2026-12-08"                     # a Tuesday


def at(hhmm: str, day: str = DAY) -> datetime:
    return datetime.fromisoformat(f"{day}T{hhmm}:00").replace(tzinfo=NL)


def done(*names, day: str = DAY) -> dict:
    return {n: {"date": day, "done": True} for n in names}


def test_settings_are_netherlands_time():
    assert S["bot"]["timezone"] == "Europe/Amsterdam"


def test_registry_order_respects_needs():
    seen = set()
    for b in BOTS:
        assert set(b.needs) <= seen, f"{b.name} is listed before what it needs"
        seen.add(b.name)


def test_nothing_before_the_watchdog_starts():
    assert due(at("08:30"), {}, S) == ([], [])


def test_morning_guard_and_watchdog():
    assert due(at("09:30"), {}, S) == (["guard_am", "watchdog"], [])


def test_watchdog_repeats_every_tick():
    st = done("watchdog")
    assert "watchdog" in due(at("11:00"), st, S)[0]


def test_afternoon_guard_after_us_open():
    st = done("guard_am")
    assert due(at("15:30"), st, S)[0] == ["watchdog"]
    assert due(at("16:00"), st, S)[0] == ["guard_pm", "watchdog"]


def test_evening_chain_runs_in_one_tick():
    st = done("guard_am", "guard_pm")
    assert due(at("18:30"), st, S)[0] == ["data_eu", "scan_eu", "trader_eu", "watchdog"]


def test_trader_waits_for_its_prices():
    st = {**done("guard_am", "guard_pm"), "data_eu": {"date": DAY, "done": False, "last_code": 3}}
    jobs = due(at("19:00"), st, S)[0]
    assert "data_eu" in jobs and "trader_eu" in jobs      # still due: main() re-checks needs after data_eu runs
    st = {**done("guard_am", "guard_pm", "data_eu", "scan_eu", "trader_eu")}
    assert due(at("19:00"), st, S)[0] == ["watchdog"]


def test_us_chain_after_us_close():
    st = done("guard_am", "guard_pm", "data_eu", "scan_eu", "trader_eu")
    assert due(at("22:00"), st, S)[0] == ["watchdog"]
    assert due(at("22:30"), st, S)[0] == ["data_us", "scan_us", "trader_us", "watchdog"]


def test_missed_alert_only_for_trader_and_guard_once():
    st = done("guard_am", "guard_pm", "data_us", "scan_us", "trader_us")
    jobs, missed = due(at("23:30"), st, S)
    assert missed == ["trader_eu"] and "data_eu" not in missed
    st["missed_alerted"] = {"trader_eu": DAY}
    assert due(at("23:30"), st, S)[1] == []


def test_morning_guard_missed_after_its_window():
    assert "guard_am" in due(at("17:00"), done("guard_pm"), S)[1]


def test_yesterdays_done_does_not_count_today():
    st = done("guard_am", day="2026-12-07")
    assert "guard_am" in due(at("10:00"), st, S)[0]


def test_weekend_quiet():
    assert due(at("19:00", "2026-12-12"), {}, S) == ([], [])


def test_summer_time_same_local_times():
    st = done("guard_am", "guard_pm", day="2026-07-15")
    assert due(at("18:30", "2026-07-15"), st, S)[0][:3] == ["data_eu", "scan_eu", "trader_eu"]


def test_every_bot_command_is_a_real_module():
    import importlib.util
    for b in BOTS:
        assert importlib.util.find_spec(b.cmd[0]) is not None, b.cmd
    assert BY_NAME["trader_eu"].cmd[-1] == "--cached"


def test_fast_ticks_only_while_a_market_is_open():
    from src.tick import acts_now
    assert acts_now(at("10:15"), S) and acts_now(at("10:45"), S)          # EU/UK open: every 15 min
    assert acts_now(at("16:45"), S) and acts_now(at("21:45"), S)          # US open: every 15 min
    assert acts_now(at("18:00"), S) and acts_now(at("18:30"), S)          # between closes? US still open
    assert not acts_now(at("22:15"), S) and acts_now(at("22:30"), S)      # both closed: :00 / :30 only
    assert not acts_now(at("08:45"), S) and acts_now(at("08:30"), S)
    assert not acts_now(at("10:15", "2026-12-12"), S)                     # weekend: :00 / :30 only


def test_live_executor_is_kept_alive_in_market_hours_only():
    for hm in ("09:00", "12:30", "17:45", "21:45"):
        assert "live" in _due(at(hm), {}, S)[0], hm
    for hm in ("08:30", "22:00", "23:00"):
        assert "live" not in _due(at(hm), {}, S)[0], hm
    assert "live" not in _due(at("12:00", "2026-12-12"), {}, S)[0]     # weekend
    assert _due(at("09:30"), {}, S)[0][0] == "live"                     # first, before the guard


def test_breakout_radar_every_tick_in_us_hours_only():
    assert "radar_us" in _due(at("16:00"), {}, S)[0] and "radar_us" in _due(at("21:45"), {}, S)[0]
    assert "radar_us" not in _due(at("12:00"), {}, S)[0] and "radar_us" not in _due(at("22:15"), {}, S)[0]


def test_downtime_is_reported_with_what_was_missed():
    from src.tick import downtime
    # the real case: PC crashed 9 Dec 22:19, back 11 Dec 14:23
    msg = downtime(at("22:00", "2026-12-09").isoformat(), at("14:23", "2026-12-11"), S)
    assert msg and "Trader (US) Wed 09 Dec" in msg and "Trader (EU/UK) Thu 10 Dec" in msg
    assert "Trader (EU/UK) Wed 09 Dec" not in msg                 # it ran at 18:15, before the crash
    assert "Guard (EU/UK open) Fri 11 Dec" not in msg             # its window is still open: it can run late
    assert downtime(at("10:00").isoformat(), at("10:15"), S) is None                    # normal 15-min tick
    assert downtime(at("23:30", "2026-12-11").isoformat(), at("09:00", "2026-12-14"), S) is None   # weekend night


def test_scout_every_tick_and_research_at_night_on_weekdays():
    assert "scout" in _due(at("10:00"), {}, S)[0] and "scout" in _due(at("23:30"), {}, S)[0]
    assert "research" in _due(at("01:00", "2026-12-09"), {}, S)[0]
    assert "research" not in _due(at("10:00"), {}, S)[0]
    assert "research" not in _due(at("01:00", "2026-12-12"), {}, S)[0]        # Saturday
