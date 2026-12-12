"""Bot checks with a fake broker: same signals as the backtest, no double orders,
reconcile stops on mismatches, stops get placed, pause blocks new sleeve trades."""
import copy

import pandas as pd
import pytest

from src import bot, config
from src.account import precompute
from src.broker import FakeBroker
from src.config import load_settings
from src.data import load_panel
from src.decide import core_target, sleeve_signals


@pytest.fixture(scope="module")
def env():
    """Mechanics tests run without the 1%-per-order user rule (it would make most test orders too small to
    exercise fills, stops and sizing); the rule itself is tested separately on the real settings."""
    s = copy.deepcopy(load_settings())
    s["risk"]["max_order_weight"] = 1.0
    from src.decide import books
    keys = [s["core"]["risk_asset"], s["core"]["safe_asset"], "CSPX", *s["sleeves"]["candidates"]]
    for b in books(s).values():                    # ~25 tickers per book is plenty for mechanics (was: all 600+)
        keys += [t for t in b["candidates"] if t in s["universe"]][:25]
    panel = load_panel(list(dict.fromkeys(keys)), how="outer")
    return s, panel


@pytest.fixture(autouse=True)
def sandbox(tmp_path, monkeypatch):
    monkeypatch.setattr(config, "ROOT", tmp_path)          # logs/trades.csv etc. go to a temp folder
    monkeypatch.setattr(bot, "PAUSE", tmp_path / "PAUSE")


def cut(panel, day):
    return {f: df.loc[:day] for f, df in panel.items()}


def test_bot_signals_match_backtest_last_60_days(env):
    s, panel = env
    core_asset, entry, exit_, _, _, _ = precompute(panel, s)
    for day in panel["close"].index[-60:]:
        p = cut(panel, day)                                 # the bot only ever sees data up to tonight
        assert core_target(p, s, day) == core_asset[day], day
        sig, _, _, _ = sleeve_signals(p, s, day)
        bot_entries = {t for t, v in sig.items() if v["entry"] > 0}
        bt_entries = set(entry.columns[entry.loc[day]])
        assert bot_entries == bt_entries, day


FX = {"EUR": 1.10}


def fake(s, **kw):
    """FakeBroker that knows which tickers are in EUR (the EU stock sleeve)."""
    return FakeBroker(fx=dict(FX), ccy={k: v["ibkr"]["currency"] for k, v in s["universe"].items()
                                        if v["ibkr"]["currency"] != "USD"}, **kw)


def _evening(s, panel, broker, state, day, run="evening"):
    return bot.run_evening(s, broker, cut(panel, day), state, pd.Timestamp(day), run=run, fx=FX)


def next_bar(panel, ticker, day):
    """The next day `ticker` trades (the shared calendar also has US-only and UK-only days)."""
    c = panel["close"][ticker].dropna()
    return c.index[c.index > day][0]


def _day_with_orders(panel, s, fills=False):
    # a day where an empty account gets a core buy plus at least one sleeve buy
    # (fills=True: and they all fill at the next open, i.e. no gap through the limit price)
    for day in panel["close"].index[-250:]:
        st = bot.new_state(s)
        br = fake(s, cash=st["cash"])
        rep = _evening(s, panel, br, st, day)
        if not any("sleeve" in o for o in rep["orders"]):
            continue
        if not fills:
            return day
        br.market_open(panel["open"].loc[next_bar(panel, s["core"]["risk_asset"], day)].dropna().to_dict())
        if len(br.execs) == len([o for o in br.placed if o.kind == "LMT"]):    # every buy filled
            return day
    pytest.skip("no day with a sleeve entry in the last year")


def test_second_run_same_night_sends_nothing(env):
    s, panel = env
    day = _day_with_orders(panel, s)
    state, broker = bot.new_state(s), fake(s)
    first = _evening(s, panel, broker, state, day)
    n = len(broker.placed)
    second = _evening(s, panel, broker, state, day)
    assert n > 0 and first["orders"]
    assert len(broker.placed) == n and not second["orders"]


def test_reconcile_stops_on_unknown_position(env):
    s, panel = env
    day = panel["close"].index[-1]
    broker = FakeBroker(pos={"CSPX": 5})
    rep = _evening(s, panel, broker, bot.new_state(s), day)
    assert rep["stopped"] and "match" in rep["stopped"] and not broker.placed


def test_full_cycle_fills_stops_and_next_reconcile(env):
    s, panel = env
    day = _day_with_orders(panel, s, fills=True)
    nxt = next_bar(panel, s["core"]["risk_asset"], day)
    state, broker = bot.new_state(s), fake(s)
    _evening(s, panel, broker, state, day)
    broker.market_open(panel["open"].loc[nxt].dropna().to_dict())
    rep = bot.run_morning(s, broker, state, nxt.strftime("%Y-%m-%d"))
    assert state["core"]["shares"] > 0
    core_open = panel["open"].at[nxt, state["core"]["ticker"]]
    assert state["core"]["entry_px"] >= core_open                 # cost basis = fill price + costs
    assert state["core"]["entry_date"] == nxt.strftime("%Y-%m-%d")
    assert len(state["sleeves"]) > 0
    stops = {o.ref: o for o in broker.open_orders() if o.kind == "STP"}
    assert all(o.kind == "STP" for o in broker.open_orders())
    for t in state["sleeves"]:                               # bracket stop live, sized and priced off the fill
        o = stops[t["stop_ref"]]
        assert o.qty == t["shares"] and abs(o.price - round(t["stop_px"], 2)) < 1e-9 and not o.parent
    assert all(x.startswith("STOP moved") for x in rep["stops"])   # moved, never sent twice
    again = bot.run_morning(s, broker, state, nxt.strftime("%Y-%m-%d"))
    assert again["stops"] == []                             # stops already right: nothing changed
    broker.marks.update(panel["close"].loc[nxt].dropna().to_dict())
    ev = _evening(s, panel, broker, state, nxt)
    assert ev["stopped"] is None, ev["stopped"]


def test_pause_blocks_new_sleeves_only(env):
    s, panel = env
    day = _day_with_orders(panel, s)
    bot.PAUSE.write_text("test")
    rep = _evening(s, panel, FakeBroker(), bot.new_state(s), day)
    assert not any("sleeve" in o for o in rep["orders"])
    assert any("core" in o for o in rep["orders"])


# ---------------------------------------------------------------- equity sleeves (US + EU stocks)
def _first_day(panel, s, book, run, need=lambda rep: True):
    """A recent day where the given book gets a buy on an empty account."""
    for day in panel["close"].index[-400:]:
        st = bot.new_state(s)
        rep = _evening(s, panel, fake(s, cash=st["cash"]), st, day, run)
        if any(f"({book}:" in o and o.startswith("BUY") for o in rep["orders"]) and need(rep):
            return day, rep
    pytest.skip(f"no {book} entry in the data")


def test_equity_signals_match_backtest(env):
    s, panel = env
    from src.decide import books
    for book in ("us", "eu"):
        cfg = books(s)[book]
        rule, central = __import__("src.signals", fromlist=["x"]).SLEEVE_IDEAS[cfg["idea"]][:2]
        tks = [t for t in cfg["candidates"] if t in panel["close"].columns]
        full = {tk: rule(panel, tk, **central)["entry"] for tk in tks}
        for day in panel["close"].index[-20:]:
            sig, _, _, _ = sleeve_signals(cut(panel, day), s, day, cfg["idea"], tks)
            assert {t for t, v in sig.items() if v["entry"] > 0} == {t for t in tks if full[t][day] > 0}, (book, day)


def test_eu_buy_is_sized_in_usd_and_booked_in_eur(env):
    s, panel = env
    day, rep = _first_day(panel, s, "eu", "evening")
    state, broker = bot.new_state(s), fake(s)
    _evening(s, panel, broker, state, day)
    o = next(o for o in broker.placed if o.ticker in s["equity"]["eu"]["candidates"])
    px = panel["close"].at[day, o.ticker]
    usd_value = o.qty * px * FX["EUR"]
    assert usd_value <= s["equity"]["eu"]["slot_weight"] * 100_000 + px * FX["EUR"]
    assert usd_value > s["equity"]["eu"]["slot_weight"] * 100_000 * 0.9
    # fill it at the limit and check the book: cash in USD, entry price in EUR, 8% stop, book "eu"
    cash0 = state["cash"]
    broker._fill(broker.orders[next(r for r, x in broker.orders.items() if x.ticker == o.ticker)], o.price)
    bot.sync_fills(broker, state, s, "2099-01-01")
    t = next(t for t in state["sleeves"] if t["ticker"] == o.ticker)
    assert t["book"] == "eu" and t["currency"] == "EUR" and abs(t["entry_px"] - o.price) < 1e-9
    assert abs(t["stop_px"] / t["entry_px"] - 0.92) < 1e-9
    spent = cash0 - state["cash"]
    assert abs(spent - o.qty * o.price * FX["EUR"] * (1 + s["costs"]["cost_per_side"])) < 0.01


def test_us_run_decides_only_us_and_respects_waiting_orders(env):
    s, panel = env
    day, _ = _first_day(panel, s, "us", "us_evening")
    state, broker = bot.new_state(s), fake(s)
    ev = _evening(s, panel, broker, state, day, "evening")      # 18:15: core (+ETF/EU) orders queued, not filled
    us = _evening(s, panel, broker, state, day, "us_evening")   # 22:15: same evening, US book
    assert not any("(core:" in o or "(sleeve:" in o or "(eu:" in o for o in us["orders"])
    queued = sum(p["qty"] * p["ref_px"] * p["fx"] for p in state["pending"])
    assert queued <= s["bot"]["max_gross"] * 100_000 * 1.0001      # waiting orders + US buys stay under the cap
    if ev["orders"]:
        assert any("core" in o for o in ev["orders"])


def test_us_run_ignores_stale_etf_prices(env):
    """An ETF position without a bar today (UK holiday) must not stop the US run."""
    s, panel = env
    day, _ = _first_day(panel, s, "us", "us_evening")
    state = bot.new_state(s)
    state["core"] = {"ticker": "CNDX", "shares": 10}
    state["cash"] -= 10 * 1000
    broker = fake(s, cash=state["cash"], pos={"CNDX": 10})
    p = cut(panel, day)
    p = {f: df.assign(CNDX=df["CNDX"].where(df.index < day)) for f, df in p.items()}   # no CNDX bar today
    rep = bot.run_evening(s, broker, p, state, pd.Timestamp(day), run="us_evening", fx=FX)
    assert rep["stopped"] is None, rep["stopped"]


def test_watch_only_book_never_orders(env):
    """[equity.sp500] has trade = false: it may show signals on the dashboard, never orders."""
    s, panel = env
    from src.decide import books, decide
    assert not books(s)["sp500"]["trade"]
    watch = [tk for tk in s["equity"]["sp500"]["candidates"] if tk in panel["close"]]
    for day in panel["close"].index[-30:]:
        plan = decide(cut(panel, day), s, bot.new_state(s), 100_000, None, False, day, "us_evening", FX)
        bk = books(s)
        assert all(bk[o.book]["trade"] for o in plan.orders if o.book in bk), day      # no watch-only book orders
        # every US buy belongs to a traded book whose basket holds that ticker (S&P 500 names only via sp_rs)
        assert all(o.ticker in bk[o.book]["candidates"] for o in plan.orders if o.action == "BUY"), day
    assert watch   # the check above saw S&P names in the data


def test_no_buy_above_one_percent_of_account(env):
    """The per-buy cap still works when set tight (it was 1% from 9 to 11 Dec; now a 75% backstop)."""
    _, panel = env
    s = load_settings()
    s["risk"]["max_order_weight"] = 0.01
    from src.decide import decide
    seen = 0
    for run in ("evening", "us_evening"):
        for day in panel["close"].index[-120:]:
            plan = decide(cut(panel, day), s, bot.new_state(s), 100_000, None, False, day, run, FX)
            for o in plan.orders:
                if o.action == "BUY":
                    seen += 1
                    assert o.qty * o.ref_px * o.fx <= 1_000 + 1e-6, (day, o)
    assert seen > 0


def test_risk_check_refuses_a_big_buy(env):
    s = load_settings()
    from src.decide import Order, Plan, risk_check
    plan = Plan(date=pd.Timestamp("2026-01-05"), core_target="CNDX",
                orders=[Order("CNDX", "BUY", 80, "core", 1000.0, "test")])     # 80,000 USD on a 100,000 account
    assert any("per-order rule" in p for p in risk_check(plan, s, 100_000, bot.new_state(s)))


def test_every_sale_is_logged_with_realised_pnl(env):
    """Core sells (switch or trim) and sleeve exits all land in logs/trades.csv with P&L in USD."""
    s, _ = env
    import csv
    from src.broker import OpenOrder
    state = bot.new_state(s)
    state["core"] = {"ticker": "IGLN", "shares": 10, "cost": 1000.0, "entry_px": 100.0, "entry_date": "2026-01-02"}
    state["pending"] = [{"ref": "20260105-core-IGLN-TRIM", "ticker": "IGLN", "action": "SELL", "qty": 4,
                         "book": "core", "date": "2026-01-05", "filled": 0, "ref_px": 110.0, "fx": 1.0}]
    broker = fake(s, pos={"IGLN": 10})
    broker._fill(OpenOrder("20260105-core-IGLN-TRIM", "IGLN", "SELL", 4, "LMT", 110.0), 110.0)
    bot.sync_fills(broker, state, s, "2026-01-05")
    rows = list(csv.DictReader(open(config.path("logs", "trades.csv"), encoding="utf-8")))
    assert len(rows) == 1 and rows[0]["why"] == "core trim" and rows[0]["shares"] == "4"
    comm = 4 * 110 * s["costs"]["cost_per_side"]
    assert abs(float(rows[0]["pnl_usd"]) - (4 * 10 - comm)) < 0.01
    assert state["core"]["shares"] == 6 and abs(state["core"]["cost"] - 600) < 1e-9


def test_scanner_plan_equals_trader_dry_run(env):
    """Tonight's plan on the dashboard is exactly what the trader decides (same code, simulated broker)."""
    s, panel = env
    from src.bots.scanner import plan
    day, _ = _first_day(panel, s, "us", "us_evening")
    p = cut(panel, day)
    state = bot.new_state(s)
    preview = plan(s, state, p, "us_evening", FX)
    real = _evening(s, panel, fake(s, cash=state["cash"]), copy.deepcopy(state), day, "us_evening")
    assert preview["orders"] == real["orders"] and preview["orders"]
    assert state == bot.new_state(s)                       # the scanner never changes the books


def test_offline_broker_keeps_waiting_orders_and_stops(env):
    s, _ = env
    state = bot.new_state(s)
    state["pending"] = [{"ref": "R1", "ticker": "CNDX", "action": "BUY", "qty": 3, "book": "core", "date": "d",
                         "filled": 1, "ref_px": 1000.0, "fx": 1.0}]
    state["sleeves"] = [{"ticker": "IUIT", "book": "sleeve", "shares": 5, "entry_px": 10.0, "entry_date": "d",
                         "stop_px": 9.0, "stop_ref": "STP-IUIT"}]
    b = bot.connect(s, True, state, FX)
    refs = {o.ref: o for o in b.open_orders()}
    assert refs["R1"].qty == 2 and refs["STP-IUIT"].kind == "STP" and b.positions() == {"IUIT": 5}


def test_sleeve_buys_go_out_as_brackets_core_buys_do_not(env):
    s, panel = env
    day = _day_with_orders(panel, s, fills=True)
    broker = fake(s)
    rep = _evening(s, panel, broker, bot.new_state(s), day)
    buys = [o for o in broker.placed if o.kind == "LMT" and o.action == "BUY"]
    stops = {o.parent: o for o in broker.placed if o.kind == "STP"}
    for b in buys:
        if "-core-" in b.ref:
            assert b.ref not in stops                              # the core never gets a stop
        else:
            st = stops[b.ref]
            assert st.qty == b.qty and st.price < b.price          # its stop came with it
    assert any("+ STOP" in line for line in rep["orders"])


def test_bracket_stop_waits_for_its_buy_and_dies_with_it(env):
    s, _ = env
    b = fake(s)
    b.place_bracket("IUIT", 10, 50.0, 45.0, "BUY1", "STP1")
    b.market_open({"IUIT": 40.0})                  # gaps below the stop, but the buy is... filled at 40 (limit 50)
    assert [e.ref for e in b.execs] == ["BUY1"] or [e.ref for e in b.execs] == ["BUY1", "STP1"]
    b2 = fake(s)
    b2.place_bracket("IUIT", 10, 50.0, 45.0, "BUY2", "STP2")
    b2.market_open({"IUIT": 60.0})                 # opens above the limit: no fill, the stop must not fire
    assert b2.execs == [] and "STP2" in b2.orders
    b2.end_of_day()                                # the DAY buy expires: its stop is cancelled with it
    assert b2.orders == {}


# ---------------------------------------------------------------- always-on executor (src/bots/live.py)
def test_live_retry_price_rules():
    from src.bots.live import retry_price
    assert retry_price(100.0, 101.5, 0.005, 0.02) == pytest.approx(101.5 * 1.005)   # opened 1.5% higher: retry
    assert retry_price(100.0, 102.5, 0.005, 0.02) is None                           # ran 2.5% away: let it go
    assert retry_price(100.0, None, 0.005, 0.02) is None


def test_live_cycle_moves_stop_and_retries_gapped_buy(env, monkeypatch):
    s, panel = env
    from datetime import datetime
    from zoneinfo import ZoneInfo
    from src.bots import live
    state = bot.new_state(s)
    state["last_equity"] = 100_000
    state["pending"] = [{"ref": "D-us-APP-BUY", "ticker": "APP", "action": "BUY", "qty": 2, "book": "us", "date": "d",
                         "filled": 0, "ref_px": 435.0, "fx": 1.0, "stop_ref": "STP-APP-D"}]
    broker = fake(s)
    broker.place_bracket("APP", 2, 437.0, 391.5, "D-us-APP-BUY", "STP-APP-D")
    saved = {}
    monkeypatch.setattr(live, "load_state", lambda s_: copy.deepcopy(saved.get("st", state)))
    monkeypatch.setattr(live, "save_state", lambda st: saved.__setitem__("st", st))
    monkeypatch.setattr(live, "RunLock", lambda wait=0: __import__("contextlib").nullcontext())
    monkeypatch.setattr(live, "todays_open", lambda s_, tk, now: 440.0)
    monkeypatch.setattr(live, "notify", type("N", (), {"send": staticmethod(lambda *a: None)}))
    nl = ZoneInfo("Europe/Amsterdam")
    # 15:40 NL: APP opened at 440 (above the 437 limit, 1.1% over the planned close) -> re-priced once
    msgs = live.cycle(s, datetime(2026, 12, 10, 15, 40, tzinfo=nl), offline_broker=broker)
    assert any(m.startswith("retry APP") for m in msgs)
    assert broker.orders["D-us-APP-BUY"].price == pytest.approx(round(440 * 1.005, 2))        # 442.20
    # it fills, the next cycle records it and moves the stop under the real fill price
    broker._fill(broker.orders["D-us-APP-BUY"], 441.0)
    msgs = live.cycle(s, datetime(2026, 12, 10, 15, 41, tzinfo=nl), offline_broker=broker)
    t = saved["st"]["sleeves"][0]
    assert t["ticker"] == "APP" and t["stop_final"]
    assert broker.orders["STP-APP-D"].price == pytest.approx(round(441.0 * 0.9, 2))
    assert any("STOP moved" in m for m in msgs)
    # nothing left to do: the next cycle doesn't even need the broker
    assert live.cycle(s, datetime(2026, 12, 10, 15, 42, tzinfo=nl), offline_broker=broker) == []


def test_radar_uses_the_tested_breakout_rule():
    """Live check == the daily rule on yesterday's history + today's price as the close."""
    from src.bots.radar import check
    from src.signals import SLEEVE_IDEAS, breakout
    idx = pd.bdate_range("2025-01-01", periods=260)
    close = pd.Series([100 + i * 0.1 for i in range(259)] + [0.0], index=idx)     # steady uptrend; last day live
    params = SLEEVE_IDEAS["breakout"][1]
    r = check(close, 130.0, idx[-1], params)                                      # a new 50-day high
    assert r["breakout"] and r["above_200d"] and r["from_high"] == 0
    full = close.copy(); full.iloc[-1] = 130.0
    assert r["breakout"] == bool(breakout({"close": full.to_frame("X")}, "X", **params).iloc[-1]["entry"] > 0)
    assert not check(close, 120.0, idx[-1], params)["breakout"]                   # below the recent high


def test_core_far_below_target_is_topped_up_once(env):
    """After the 1% trim (9 Dec) the core held ~1%: with the tested sizing it is bought back up to core.weight."""
    _, panel = env
    s = load_settings()
    from src.decide import decide
    day = panel["close"].index[-1]
    plan0 = decide(cut(panel, day), s, bot.new_state(s), 100_000, None, False, day, "evening", FX)
    want = plan0.core_target
    assert want
    px = float(panel["close"][want].ffill().loc[day]) * FX.get(bot.currency(s, want), 1.0)
    st = bot.new_state(s)
    st["core"] = {"ticker": want, "shares": 2, "cost": 2 * px, "entry_px": px, "entry_date": "2026-01-02"}
    st["cash"] = 100_000 - 2 * px
    plan = decide(cut(panel, day), s, st, 100_000, None, False, day, "evening", FX)
    buys = [o for o in plan.orders if o.book == "core" and o.action == "BUY"]
    assert len(buys) == 1 and "top-up" in buys[0].reason
    px = buys[0].ref_px * buys[0].fx
    w = s["core"]["weight"]
    assert (w - 0.1) * 100_000 < (buys[0].qty + 2) * px <= w * 100_000 + px
    st["core"]["shares"] = buys[0].qty + 2                   # filled: next night nothing more
    st["cash"] -= buys[0].qty * px
    st["core"]["cost"] = st["core"]["shares"] * px
    again = decide(cut(panel, day), s, st, 100_000, None, False, day, "evening", FX)
    assert not [o for o in again.orders if o.book == "core"]
