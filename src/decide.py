"""Tonight's decisions for the live bot: pure function, no broker, no files.

Uses the same rules (src/signals.py) and the same order of steps as src/account.py:
  core switch -> sleeve exits -> sleeve entries (free slots, momentum rank) -> risk limits.
Sizes are whole shares off the day's close; fills happen at the next open.

Books (what the bot owns is split into books):
  core      trend switch, 70%
  sleeve    ETF breakout slots (the original sleeve)
  us, eu    equity sleeves from settings [equity.*]
Each run decides only some books: the "evening" run (18:15 NL) decides core + every book with
run = "evening"; the "us_evening" run (22:15 NL) decides the books with run = "us_evening".
Books not decided tonight still count towards the exposure cap, as do orders still waiting to fill.
All money is in USD; a EUR stock's price is converted with `fx` (USD per 1 unit of its currency).
"""
from __future__ import annotations

import math
from dataclasses import dataclass, field

import numpy as np
import pandas as pd

from src import signals


@dataclass
class Order:
    ticker: str
    action: str          # BUY / SELL
    qty: int
    book: str            # core / sleeve / us / eu
    ref_px: float        # the close it was sized on, in the ticker's own currency
    reason: str
    fx: float = 1.0      # USD per 1 unit of the ticker's currency, at sizing time


@dataclass
class Plan:
    date: pd.Timestamp
    core_target: str
    orders: list[Order] = field(default_factory=list)
    notes: list[str] = field(default_factory=list)
    entries_blocked: str = ""
    pause_now: bool = False
    gross_after: float = 0.0


def books(s: dict) -> dict[str, dict]:
    """Every sleeve: book name -> its settings. Order = priority for idle cash.
    trade = False: watch only (dashboard watchlist), the bot never orders it."""
    sl = s["sleeves"]
    out = {"sleeve": {"name": "ETF breakout", "idea": "breakout", "candidates": sl["candidates"],
                      "slots": round(sl["total_weight"] / sl["slot_weight"]), "slot_weight": sl["slot_weight"],
                      "run": "evening", "trade": True}}
    for k, e in s.get("equity", {}).items():
        if e.get("enabled", True):
            out[k] = {"name": e["name"], "idea": e["idea"], "candidates": e["candidates"], "slots": e["slots"],
                      "slot_weight": e["slot_weight"], "run": e["run"], "trade": e.get("trade", True),
                      "basket": e.get("basket")}
    return out


def currency(s: dict, ticker: str) -> str:
    return s["universe"][ticker]["ibkr"]["currency"] if ticker in s["universe"] else "USD"   # watch-only US tickers


def core_target(panel: dict, s: dict, day: pd.Timestamp) -> str:
    c = s["core"]
    w = signals.trend_switch(panel, c["risk_asset"], c["safe_asset"], c["ma_days"]).loc[day]
    return c["risk_asset"] if w[c["risk_asset"]] > 0 else c["safe_asset"] if w[c["safe_asset"]] > 0 else ""


def sleeve_signals(panel: dict, s: dict, day: pd.Timestamp, idea: str = "breakout", tks: list[str] | None = None):
    rule, central, _, stop, max_days = signals.IDEAS[idea]
    tks = s["sleeves"]["candidates"] if tks is None else tks
    tks = [t for t in tks if t in panel["close"].columns]      # a ticker with no prices (failed download) is skipped, not fatal
    # each rule only sees its own basket: rs_leader ranks a stock against the basket, exactly as in the funnel
    sub = {k: v[[t for t in tks if t in v.columns]] for k, v in panel.items()}
    sig = {t: rule(sub, t, **central).loc[day] for t in tks}
    close = panel["close"][tks]
    mom = (close / close.shift(50) - 1.0).loc[day]
    return sig, mom, stop, max_days


def bars_held(panel: dict, ticker: str, entry_date: str, day: pd.Timestamp) -> int:
    c = panel["close"][ticker].dropna()
    return int(((c.index >= pd.Timestamp(entry_date)) & (c.index <= day)).sum())


def bad_bars(panel: dict, day: pd.Timestamp, max_move: float) -> dict[str, str]:
    """Tickers whose bar on `day` looks broken (free data sometimes has them): no decision on them tonight.
    Broken = no positive close, high below low, or a one-day move bigger than max_move (a late split, a bad tick)."""
    close, out = panel["close"], {}
    hi, lo = panel.get("high"), panel.get("low")
    for tk in close.columns:
        c = close[tk].dropna()
        if day not in c.index:
            continue
        now = c.loc[day]
        prev = c.loc[:day].iloc[-2] if len(c.loc[:day]) >= 2 else None
        if not now > 0:
            out[tk] = "no positive close"
        elif hi is not None and lo is not None and tk in hi and pd.notna(hi[tk].get(day)) and pd.notna(lo[tk].get(day)) \
                and hi[tk][day] < lo[tk][day]:
            out[tk] = "high below low"
        elif prev and abs(now / prev - 1) > max_move:
            out[tk] = f"one-day move {now / prev - 1:+.0%}"
    return out


def decide(panel: dict, s: dict, state: dict, equity: float, prev_equity: float | None,
           paused: bool, day: pd.Timestamp | None = None, run: str = "evening",
           fx: dict[str, float] | None = None) -> Plan:
    close = panel["close"]
    day = day or close.index[-1]
    px = close.ffill().loc[day]
    fx = {"USD": 1.0, **(fx or {})}
    rate = lambda tk: fx[currency(s, tk)]          # noqa: E731
    bk = books(s)
    holds = {t.get("book", "sleeve") for t in state.get("sleeves", [])}
    # books decided tonight: the traded ones, plus any watch-only / retired book that still holds positions (its exits
    # keep running by its own rule; it just opens nothing new)
    tonight = [b for b, c in bk.items() if c["run"] == run and (c["trade"] or b in holds)]
    do_core = run == "evening"
    plan = Plan(date=day, core_target=core_target(panel, s, day) if do_core else state["core"]["ticker"])
    core = state.get("core", {"ticker": "", "shares": 0})
    trades = state.get("sleeves", [])
    held_value: dict[str, float] = {}

    # ---- what is already committed and not decided tonight: other books + orders still waiting
    for t in trades:
        b = t.get("book", "sleeve")
        if b not in tonight:
            held_value[f"{b}:{t['ticker']}"] = t["shares"] * px[t["ticker"]] * rate(t["ticker"])
    for p in state.get("pending", []):
        left = p["qty"] - p.get("filled", 0)
        if left > 0 and p["ticker"] in px:
            v = left * p.get("ref_px", px[p["ticker"]]) * p.get("fx", rate(p["ticker"]))
            held_value[f"pending:{p['ref']}"] = v if p["action"] == "BUY" else -v

    # ---- risk limits that only make the bot do less
    if prev_equity:
        change = equity / prev_equity - 1
        if change <= -s["risk"]["max_daily_loss_pause"]:
            plan.pause_now = True
            plan.entries_blocked = f"account fell {change:.1%} today: PAUSE file created"
        elif change <= -s["risk"]["max_daily_loss_no_new_sleeves"]:
            plan.entries_blocked = f"account fell {change:.1%} today: no new sleeve trades tonight"
    if paused and not plan.entries_blocked:
        plan.entries_blocked = "PAUSE file present: no new sleeve trades"
    peak = max(state.get("peak_equity") or equity, equity)          # drawdown brake: a long slide, not one bad day
    dd_lim = s["risk"].get("max_drawdown_no_new_sleeves")
    if dd_lim and equity / peak - 1 <= -dd_lim and not plan.entries_blocked:
        plan.entries_blocked = (f"account is {equity / peak - 1:.1%} below its peak of {peak:,.0f} USD: no new sleeve trades "
                                f"until it is back within {dd_lim:.0%} (exits and stops keep running)")

    # ---- broken bars: never decide on a ticker whose latest bar looks wrong
    bad = bad_bars(panel, day, s["data"].get("max_daily_move", 0.5))
    for tk, why in bad.items():
        plan.notes.append(f"data check: {tk} skipped tonight ({why}); no buy or sell on it until the bar looks normal")
    if do_core and ({s["core"]["risk_asset"], s["core"]["safe_asset"]} & set(bad)):
        do_core, plan.core_target = False, core["ticker"]           # keep the core as it is tonight

    from src.golive import sizing_equity
    equity = sizing_equity(s, equity)                               # live: never size off more than [live] max_capital_usd
    max_order = s["risk"].get("max_order_weight", 1.0) * equity      # USD cap for any single buy

    def capped(qty: int, one_usd: float, tk: str, tag: str = "") -> int:
        lim = math.floor(max_order / one_usd)
        if qty > lim:
            plan.notes.append(f"{tag}{tk}: buy cut from {qty} to {lim} shares (max {s['risk']['max_order_weight']:.0%} "
                              f"of the account per order = {max_order:,.0f} USD)" if lim > 0 else
                              f"{tag}{tk}: one share ({one_usd:,.0f} USD) is more than the {max_order:,.0f} USD order limit, skipped")
        return min(qty, lim)

    # ---- core
    if do_core:
        want = plan.core_target
        if want != core["ticker"]:
            if core["ticker"] and core["shares"] > 0:
                plan.orders.append(Order(core["ticker"], "SELL", int(core["shares"]), "core",
                                         float(px[core["ticker"]]), f"core switch {core['ticker']} -> {want or 'cash'}"))
            if want:
                qty = math.floor(s["core"]["weight"] * equity / (px[want] * rate(want)))
                qty = capped(qty, px[want] * rate(want), want, "core ")
                if qty > 0:
                    plan.orders.append(Order(want, "BUY", qty, "core", float(px[want]), f"core switch -> {want}", rate(want)))
                    held_value["core"] = qty * px[want] * rate(want)
        elif want:
            held_value["core"] = core["shares"] * px[want] * rate(want)
            # repair, not rebalancing: a core far below its target (e.g. after the 1% trim of 9 Dec) is bought back
            # up to the tested weight once. Normal drift never gets near the band, so account.py needs no twin.
            one = px[want] * rate(want)
            target = s["core"]["weight"] * equity
            if held_value["core"] < target * s["core"].get("topup_below", 0.5):
                qty = capped(math.floor((target - held_value["core"]) / one), one, want, "core ")
                if qty > 0:
                    plan.orders.append(Order(want, "BUY", qty, "core", float(px[want]),
                                             f"core top-up to {s['core']['weight']:.0%}", rate(want)))
                    held_value["core"] += qty * one
    elif core["ticker"]:
        held_value["core"] = core["shares"] * px[core["ticker"]] * rate(core["ticker"])

    # ---- each sleeve decided tonight: exits, then entries into free slots
    for b in tonight:
        cfg = bk[b]
        mine = [t for t in trades if t.get("book", "sleeve") == b]
        sig, mom, _, max_days = sleeve_signals(panel, s, day, cfg["idea"], cfg["candidates"])
        exiting = set()
        for t in mine:
            held = bars_held(panel, t["ticker"], t["entry_date"], day)
            if t["ticker"] in bad:                                   # broken bar: hold, decide tomorrow (its stop still guards it)
                held_value[f"{b}:{t['ticker']}"] = t["shares"] * px[t["ticker"]] * rate(t["ticker"])
                continue
            if sig[t["ticker"]]["exit"] > 0 or held >= max_days:
                why = "exit rule" if sig[t["ticker"]]["exit"] > 0 else f"held {held} days"
                plan.orders.append(Order(t["ticker"], "SELL", int(t["shares"]), b, float(px[t["ticker"]]),
                                         f"{cfg['name']} exit ({why})", rate(t["ticker"])))
                exiting.add(t["ticker"])
            else:
                held_value[f"{b}:{t['ticker']}"] = t["shares"] * px[t["ticker"]] * rate(t["ticker"])

        if not cfg["trade"]:                         # watch-only / retired: exits above, no new entries
            continue
        free = cfg["slots"] - (len(mine) - len(exiting))
        held_tk = {t["ticker"] for t in trades}      # never hold one ticker in two sleeves ...
        held_tk |= {o.ticker for o in plan.orders if o.action == "BUY"}            # ... nor buy it twice tonight
        held_tk |= {p["ticker"] for p in state.get("pending", []) if p["action"] == "BUY"}
        cands = [tk for tk, v in sig.items() if v["entry"] > 0 and tk not in held_tk and tk not in bad]
        cands.sort(key=lambda tk: -np.nan_to_num(mom[tk], nan=-9))
        tag = f"[{b}] " if b != "sleeve" else ""
        if cands and plan.entries_blocked:
            plan.notes.append(f"{tag}skipped entries {cands}: {plan.entries_blocked}")
            continue
        if not cands:
            continue
        if free <= 0:
            plan.notes.append(f"{tag}signals {cands} but no free slot")
        filled, rest = 0, []
        for tk in cands:             # best-ranked first; a ticker too expensive to buy leaves its slot to the next one
            if filled >= free:
                rest.append(tk)
                continue
            qty = math.floor(cfg["slot_weight"] * equity / (px[tk] * rate(tk)))
            if qty <= 0:
                plan.notes.append(f"{tag}{tk}: one share costs more than a slot, skipped")
                continue
            qty = capped(qty, px[tk] * rate(tk), tk, tag)
            if qty <= 0:
                continue
            plan.orders.append(Order(tk, "BUY", qty, b, float(px[tk]),
                                     f"{cfg['name']} entry (50d momentum {mom[tk]:.1%})", rate(tk)))
            held_value[f"{b}:{tk}"] = qty * px[tk] * rate(tk)
            filled += 1
        for tk in rest:
            plan.notes.append(f"{tag}{tk}: signal but slots full")

    # ---- exposure cap: drop the lowest-priority new sleeve buys, then trim the core buy
    cap = s["bot"]["max_gross"] * equity
    while sum(held_value.values()) > cap:
        buys = [o for o in plan.orders if o.action == "BUY" and o.book != "core"]
        if buys:
            o = buys[-1]
            plan.orders.remove(o)
            held_value.pop(f"{o.book}:{o.ticker}")
            plan.notes.append(f"{o.ticker}: not bought, no idle cash (would exceed {s['bot']['max_gross']:.0%} exposure)")
            continue
        core_buy = next((o for o in plan.orders if o.action == "BUY" and o.book == "core"), None)
        if not core_buy:
            plan.notes.append("exposure above cap from existing positions (prices moved); no new buys added")
            break
        over = sum(held_value.values()) - cap
        cut = math.ceil(over / (core_buy.ref_px * core_buy.fx))
        core_buy.qty -= cut
        held_value["core"] = core_buy.qty * core_buy.ref_px * core_buy.fx
        plan.notes.append(f"core buy trimmed by {cut} shares to stay within cap")
    plan.gross_after = sum(held_value.values()) / equity if equity else 0.0
    return plan


def risk_check(plan: Plan, s: dict, equity: float, state: dict) -> list[str]:
    """Last gate before anything is sent. Returns problems; any problem = nothing is sent."""
    problems = []
    tol = s["bot"]["order_tolerance"]
    bk = books(s)
    for o in plan.orders:
        if o.qty <= 0:
            problems.append(f"{o.ticker}: quantity {o.qty}")
        if o.action == "BUY":
            target = (s["core"]["weight"] if o.book == "core" else bk[o.book]["slot_weight"]) * equity
            one = o.ref_px * o.fx
            if o.qty * one > target * (1 + tol) + one:
                problems.append(f"{o.ticker}: buy of {o.qty * one:,.0f} USD is bigger than target {target:,.0f}")
        else:
            owned = (state.get("core", {}).get("shares", 0) if o.book == "core" and state.get("core", {}).get("ticker") == o.ticker
                     else sum(t["shares"] for t in state.get("sleeves", [])
                              if t["ticker"] == o.ticker and t.get("book", "sleeve") == o.book))
            if o.qty > owned:
                problems.append(f"{o.ticker}: selling {o.qty} but the {o.book} book owns {owned}")
    max_order = s["risk"].get("max_order_weight", 1.0) * equity
    for o in plan.orders:
        if o.action == "BUY" and o.qty * o.ref_px * o.fx > max_order + 1e-6:
            problems.append(f"{o.ticker}: buy of {o.qty * o.ref_px * o.fx:,.0f} USD breaks the "
                            f"{s['risk']['max_order_weight']:.0%}-per-order rule ({max_order:,.0f} USD)")
    if plan.gross_after > s["bot"]["max_gross"] + 1e-9 and any(o.action == "BUY" for o in plan.orders):
        problems.append(f"exposure after orders {plan.gross_after:.1%} above cap")
    return problems
