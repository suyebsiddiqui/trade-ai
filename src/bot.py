"""The trading bot (IBKR paper). Plain Python: no Claude needed to run it.

  python -m src.bot evening              after the EU/UK close (17:30 NL): core + ETF sleeve + EU stocks, orders for the next open
  python -m src.bot us-evening           after the US close (22:00 NL): US stock sleeve, orders for the next US open
  python -m src.bot evening --dry-run    show what it would do; sends nothing, changes no files
  python -m src.bot evening --dry-run --offline [--asof 2026-11-20]   same, without IB Gateway (fake account from state)
  python -m src.bot now                  catch-up while the market is open: decide on yesterday's close, send orders now
  python -m src.bot morning              after an open (09:15 and again 15:45 NL): record fills, place / repair broker-side stops
  python -m src.bot trim-core            one-off (market open): sell the core down to risk.max_order_weight of the account
  python -m src.bot watch                refresh the equity watchlist for the dashboard (no broker, no orders)
  python -m src.bot evening --cached     use the prices the data bot saved (what the scheduler does)
  python -m src.bot status               what the bot thinks it owns
  python -m src.bot pause | resume       stop / allow new sleeve trades (core and exits keep running)

Safety: one run at a time (lock file), paper accounts only, reconcile before trading, never trade on
stale prices, every order has a unique ref so a second run the same night sends nothing new.
"""
from __future__ import annotations

import argparse
import copy
import json
import math
import os
import sys
from datetime import datetime
from zoneinfo import ZoneInfo

import pandas as pd

from src import notify
from src.broker import Broker, FakeBroker
from src.config import ROOT, load_settings, path
from src.decide import books, currency, decide, risk_check, sleeve_signals
from src.data import cache_file, download, load_panel
from src.signals import IDEAS

EXIT_STOPPED = 2      # reconcile / data / risk check stopped the run: needs a human
EXIT_NOT_YET = 3      # too early or no bar for today yet: the scheduler tries again later

STATE = path("logs", "state.json")
PAUSE = ROOT / "PAUSE"
LOCK = path("logs", "bot.lock")


# ------------------------------------------------------------------ small helpers
def log(msg: str, kind: str = "info") -> None:
    line = f"{datetime.now().isoformat(timespec='seconds')} [{kind}] {msg}"
    print(line)
    with open(path("logs", "bot.log"), "a", encoding="utf-8") as f:
        f.write(line + "\n")
    if kind == "ALERT":
        with open(path("logs", "alerts.log"), "a", encoding="utf-8") as f:
            f.write(line + "\n")


def new_state(s: dict) -> dict:
    return {"cash": float(s["project"]["starting_cash"]), "core": {"ticker": "", "shares": 0},
            "sleeves": [], "pending": [], "last_equity": None, "last_run": None}


def load_state(s: dict, file=STATE) -> dict:
    return json.loads(file.read_text()) if file.exists() else new_state(s)


def save_state(state: dict, file=STATE) -> None:
    tmp = file.with_suffix(".tmp")
    tmp.write_text(json.dumps(state, indent=2, default=str))
    os.replace(tmp, file)


class RunLock:
    """One program at a time touches the broker and the books. A second one waits its turn (up to `wait` s);
    a lock older than an hour is left over from a crash and removed."""
    def __init__(self, wait: float = 180.0):
        self.wait = wait

    def __enter__(self):
        import time
        t0 = time.time()
        while True:
            try:
                self.fd = os.open(LOCK, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
                break
            except FileExistsError:
                try:
                    age = datetime.now().timestamp() - LOCK.stat().st_mtime
                except FileNotFoundError:
                    continue
                if age >= 3600:
                    LOCK.unlink(missing_ok=True)   # stale lock from a crash more than an hour ago
                    continue
                if time.time() - t0 > self.wait:
                    raise SystemExit("Another bot run is in progress (logs/bot.lock). Stopping.")
                time.sleep(2)
        os.write(self.fd, str(os.getpid()).encode())
        return self

    def __exit__(self, *exc):
        os.close(self.fd)
        LOCK.unlink(missing_ok=True)


def book_equity(state: dict, px: pd.Series, s: dict | None = None, fx: dict | None = None) -> float:
    """Bot book value in USD (cash + positions at `px`, EUR positions converted with `fx`)."""
    fx = {"USD": 1.0, **(fx or {})}
    r = (lambda tk: fx[currency(s, tk)]) if s else (lambda tk: 1.0)   # noqa: E731
    v = state["cash"]
    if state["core"]["ticker"]:
        v += state["core"]["shares"] * px[state["core"]["ticker"]] * r(state["core"]["ticker"])
    return v + sum(t["shares"] * px[t["ticker"]] * r(t["ticker"]) for t in state["sleeves"])


def expected_positions(state: dict) -> dict[str, int]:
    exp: dict[str, int] = {}
    if state["core"]["ticker"] and state["core"]["shares"]:
        exp[state["core"]["ticker"]] = exp.get(state["core"]["ticker"], 0) + int(state["core"]["shares"])
    for t in state["sleeves"]:
        exp[t["ticker"]] = exp.get(t["ticker"], 0) + int(t["shares"])
    return exp


# ------------------------------------------------------------------ fills -> state
def sync_fills(broker: Broker, state: dict, s: dict, today: str) -> list[str]:
    """Apply new executions of the bot's own orders to the state. Safe to call repeatedly."""
    msgs, cost = [], s["costs"]["cost_per_side"]
    bk = books(s)
    usd = lambda tk: broker.usd_per(currency(s, tk))      # noqa: E731  money is booked in USD
    agg: dict[str, dict] = {}
    for e in broker.executions():
        a = agg.setdefault(e.ref, {"qty": 0, "value": 0.0, "comm": 0.0})
        a["qty"] += e.qty
        a["value"] += e.qty * e.price
        a["comm"] += e.commission
    open_refs = {o.ref for o in broker.open_orders()}

    for p in list(state["pending"]):
        a = agg.get(p["ref"])
        done = a["qty"] if a else 0
        delta = done - p.get("filled", 0)
        if delta > 0:
            px = a["value"] / a["qty"]                       # in the ticker's own currency
            rate = usd(p["ticker"])
            comm = a["comm"] * delta / a["qty"] if a["comm"] else delta * px * rate * cost   # commission is USD
            sign = 1 if p["action"] == "BUY" else -1
            state["cash"] -= sign * delta * px * rate + comm
            p["filled"] = done
            if p["book"] == "core":
                c = state["core"]
                if p["action"] == "BUY":   # cost basis includes commission (same as IBKR's average cost)
                    same = c["ticker"] == p["ticker"]
                    cost_basis = (c.get("cost", 0.0) if same else 0.0) + delta * px + comm
                    c["ticker"], c["shares"] = p["ticker"], c["shares"] + delta if same else delta
                    c["cost"], c["entry_px"] = cost_basis, cost_basis / c["shares"]
                    if not same:
                        c["entry_date"] = today
                else:
                    _realized(c["ticker"], "core", c.get("entry_date", ""), c.get("entry_px"), 1.0, delta, px, 1.0, comm,
                              today, "core trim" if "TRIM" in p["ref"] else "core sell")
                    if c["shares"] > 0 and "cost" in c:
                        c["cost"] *= max(c["shares"] - delta, 0) / c["shares"]
                    c["shares"] -= delta
                    if c["shares"] <= 0:
                        state["core"] = {"ticker": "", "shares": 0}
            elif p["action"] == "BUY":
                t = next((t for t in state["sleeves"] if t.get("entry_ref") == p["ref"]), None)
                if t is None:
                    b = p["book"]
                    stop = IDEAS[bk[b]["idea"] if b in bk else "breakout"][3]
                    t = {"ticker": p["ticker"], "book": b, "shares": 0, "entry_px": px, "entry_date": today,
                         "currency": currency(s, p["ticker"]), "fx_in": rate,
                         "stop_px": px * (1 - stop),
                         "stop_ref": p.get("stop_ref") or f"STP-{p['ticker']}-{today.replace('-', '')}",
                         "entry_ref": p["ref"]}
                    state["sleeves"].append(t)
                t["shares"] += delta
            else:
                t = next((t for t in state["sleeves"] if t["ticker"] == p["ticker"]
                          and t.get("book", "sleeve") == p["book"]), None)
                if t:
                    _realized(t["ticker"], t.get("book", "sleeve"), t["entry_date"], t["entry_px"], t.get("fx_in", rate),
                              delta, px, rate, comm, today, "exit")
                    t["shares"] -= delta
                    if t["shares"] <= 0:
                        state["sleeves"].remove(t)
            msgs.append(f"filled {p['action']} {delta} {p['ticker']} @ {px:.2f} ({p['book']})")
        if p.get("filled", 0) >= p["qty"]:
            state["pending"].remove(p)
        elif p["ref"] not in open_refs:
            state["pending"].remove(p)
            msgs.append(f"ALERT: order {p['ref']} ended with {p.get('filled', 0)}/{p['qty']} filled")

    for t in list(state["sleeves"]):
        a = agg.get(t["stop_ref"])
        if a and a["qty"] > t.get("stop_filled", 0):
            delta = a["qty"] - t.get("stop_filled", 0)
            px = a["value"] / a["qty"]
            rate = usd(t["ticker"])
            comm = a["comm"] or delta * px * rate * cost
            state["cash"] += delta * px * rate - comm
            _realized(t["ticker"], t.get("book", "sleeve"), t["entry_date"], t["entry_px"], t.get("fx_in", rate),
                      delta, px, rate, comm, today, "stop")
            t["stop_filled"] = a["qty"]
            t["shares"] -= delta
            msgs.append(f"STOP filled: sold {delta} {t['ticker']} @ {px:.2f}")
            if t["shares"] <= 0:
                state["sleeves"].remove(t)
    return msgs


TRADES_HEADER = "ticker,book,entry_date,entry_px,exit_date,exit_px,shares,currency,ret,pnl_usd,why\n"


def _realized(ticker: str, book: str, entry_date: str, entry_px: float | None, fx_in: float,
              qty: int, px: float, fx_out: float, comm: float, today: str, why: str) -> None:
    """logs/trades.csv: one row per sale fill (core or sleeve, full or partial) with the realised P&L in USD.
    Prices are in the ticker's own currency; P&L = sale value - commission - what those shares cost."""
    f = path("logs", "trades.csv")
    new = not f.exists()
    ret = px / entry_px - 1 if entry_px else float("nan")
    pnl = qty * px * fx_out - comm - qty * entry_px * fx_in if entry_px else float("nan")
    with open(f, "a", encoding="utf-8") as fh:
        if new:
            fh.write(TRADES_HEADER)
        fh.write(f"{ticker},{book},{entry_date},{entry_px or 0:.4f},{today},{px:.4f},{qty},"
                 f"{'USD' if fx_out == 1.0 else 'EUR'},{ret:.4f},{pnl:.2f},{why}\n")


# ------------------------------------------------------------------ evening run
def run_evening(s: dict, broker: Broker, panel: dict, state: dict, day: pd.Timestamp,
                dry_run: bool = False, run: str = "evening", fx: dict | None = None) -> dict:
    """Returns a report dict. Mutates `state` (caller decides whether to save it).
    run="evening": core + the books decided at 18:15; run="us_evening": the US books only."""
    today = day.strftime("%Y-%m-%d")
    rep = {"day": today, "run": run, "orders": [], "notes": [], "stopped": None}
    tonight = [b for b, c in books(s).items() if c["run"] == run and c["trade"]]

    rep["fills"] = sync_fills(broker, state, s, today)        # kept in runs.jsonl for the dashboard's order history
    for m in rep["fills"]:
        log(m, "ALERT" if m.startswith(("ALERT", "STOP")) else "info")

    # 1. reconcile: broker positions must equal what the bot thinks it owns
    exp, got = expected_positions(state), broker.positions()
    diff = {k: (exp.get(k, 0), got.get(k, 0)) for k in set(exp) | set(got) if exp.get(k, 0) != got.get(k, 0)}
    if diff:
        rep["stopped"] = f"positions don't match (bot, broker): {diff}"
        return rep
    other = broker.other_positions()
    if other:
        rep["notes"].append(f"account also holds positions outside the bot's universe: {other}")

    # 2. prices must be today's for everything decided tonight (other books are only valued, at their last close)
    close = panel["close"]
    held = {t["ticker"] for t in state["sleeves"] if t.get("book", "sleeve") in tonight}
    if run == "evening" and state["core"]["ticker"]:
        held.add(state["core"]["ticker"])
    stale = [k for k in held if close[k].dropna().index[-1] != day]
    if stale:
        rep["stopped"] = f"no fresh price today for held {stale}: never trade on old prices"
        return rep
    px = close.ffill().loc[day]

    # 3. decide
    equity = min(book_equity(state, px, s, fx), broker.net_liq_usd())
    prev = state.get("last_equity") if run == "evening" else None   # the daily-loss limits are checked once a day
    plan = decide(panel, s, state, equity, prev, PAUSE.exists(), day, run, fx)
    rep.update(equity=round(equity, 2), core_target=plan.core_target, gross_after=round(plan.gross_after, 3))
    rep["notes"] += plan.notes
    if plan.entries_blocked:
        rep["notes"].append(plan.entries_blocked)
    problems = risk_check(plan, s, equity, state)
    if problems:
        rep["stopped"] = f"risk check failed: {problems}"
        return rep
    if plan.pause_now and not dry_run:
        PAUSE.write_text(f"created by the bot on {today}: {plan.entries_blocked}\n")

    # 4. orders, each with a unique ref; anything already sent tonight is skipped
    existing = {o.ref for o in broker.open_orders()} | {p["ref"] for p in state["pending"]}
    collar = s["bot"]["limit_collar"]
    for o in plan.orders:
        ref = f"{today.replace('-', '')}-{o.book}-{o.ticker}-{o.action}"
        lmt = broker.round_price(o.ticker, o.ref_px * (1 + collar if o.action == "BUY" else 1 - collar), o.action)
        cur = currency(s, o.ticker)
        bracket = o.action == "BUY" and o.book != "core"      # sleeve buys carry their stop-loss from the start
        stop = stop_ref = None
        if bracket:
            stop_pct = IDEAS[books(s)[o.book]["idea"]][3]
            stop = broker.round_price(o.ticker, o.ref_px * (1 - stop_pct), "SELL")   # moved to the fill price later
            stop_ref = f"STP-{o.ticker}-{today.replace('-', '')}"
        line = (f"{o.action} {o.qty} {o.ticker} LMT {lmt}{'' if cur == 'USD' else ' ' + cur}"
                + (f" + STOP {stop}" if bracket else "") + f" ({o.book}: {o.reason})")
        if ref in existing:
            rep["notes"].append(f"already sent: {line}")
            continue
        rep["orders"].append(line)
        if dry_run:
            continue
        if o.book != "core" and o.action == "SELL":
            t = next(t for t in state["sleeves"] if t["ticker"] == o.ticker and t.get("book", "sleeve") == o.book)
            broker.cancel(t["stop_ref"])       # a resting stop would block the sale
        try:
            if bracket:
                broker.place_bracket(o.ticker, o.qty, lmt, stop, ref, stop_ref)
            else:
                broker.place_limit(o.ticker, o.action, o.qty, lmt, ref)
        except RuntimeError as e:
            rep["notes"].append(f"ALERT: {e}")
            log(f"ALERT: {e}", "ALERT")
            continue
        state["pending"].append({"ref": ref, "ticker": o.ticker, "action": o.action, "qty": o.qty,
                                 "book": o.book, "date": today, "filled": 0, "ref_px": o.ref_px, "fx": o.fx,
                                 **({"stop_ref": stop_ref} if bracket else {})})
    if run == "evening":
        state["last_equity"], state["last_run"] = equity, today
        state["peak_equity"] = max(state.get("peak_equity") or equity, equity)     # for the drawdown brake
    else:
        state[f"last_{run}"] = today
    return rep


# ------------------------------------------------------------------ morning check
def run_morning(s: dict, broker: Broker, state: dict, today: str, dry_run: bool = False) -> dict:
    rep = {"day": today, "fills": [], "stops": [], "notes": []}
    rep["fills"] = sync_fills(broker, state, s, today)
    open_orders = {o.ref: o for o in broker.open_orders()}
    for t in state["sleeves"]:
        o = open_orders.get(t["stop_ref"])
        if o and o.qty == t["shares"]:
            want = broker.round_price(t["ticker"], t["stop_px"], "SELL")
            if abs(o.price - want) > 1e-9:        # a bracket stop priced off the close: move it under the real fill
                rep["stops"].append(f"STOP moved {t['ticker']} {o.price} -> {want} (under the fill price)")
                if not dry_run:
                    broker.modify_stop(t["stop_ref"], want)
            continue
        if o:                                   # wrong size: replace it
            if not dry_run:
                broker.cancel(t["stop_ref"])
        stop_px = broker.round_price(t["ticker"], t["stop_px"], "SELL")
        rep["stops"].append(f"STOP SELL {t['shares']} {t['ticker']} @ {stop_px}")
        if not dry_run:
            broker.place_stop(t["ticker"], int(t["shares"]), stop_px, t["stop_ref"])
    for p in state["pending"]:
        rep["notes"].append(f"still open: {p['action']} {p['qty'] - p.get('filled', 0)} {p['ticker']} ({p['ref']})")
    return rep


# ------------------------------------------------------------------ one-off: shrink the core position
def run_trim(s: dict, broker: Broker, state: dict, price: float, fx: dict, today: str, dry_run: bool = False) -> dict:
    """Sell the core down to risk.max_order_weight of the account (user rule 2026-12-09). Marketable limit, DAY."""
    rep = {"day": today, "orders": [], "notes": [], "stopped": None}
    for m in sync_fills(broker, state, s, today):
        rep["notes"].append(m)
    c = state["core"]
    if not c["ticker"]:
        rep["notes"].append("core holds nothing: nothing to trim")
        return rep
    got = broker.positions().get(c["ticker"], 0)
    if got != c["shares"]:
        rep["stopped"] = f"core {c['ticker']}: bot owns {c['shares']}, broker shows {got}"
        return rep
    book = state["cash"] + c["shares"] * price + sum(t["shares"] * t["entry_px"] * t.get("fx_in", 1.0)
                                                      for t in state["sleeves"])     # sleeves at cost: no fresh prices here
    equity = min(book, broker.net_liq_usd())
    keep = math.floor(s["risk"]["max_order_weight"] * equity / price)
    qty = int(c["shares"] - keep)
    rep["equity"] = round(equity, 2)
    if qty <= 0:
        rep["notes"].append(f"core {c['ticker']} is already within {s['risk']['max_order_weight']:.0%}")
        return rep
    ref = f"{today.replace('-', '')}-core-{c['ticker']}-TRIM"
    if ref in {o.ref for o in broker.open_orders()} | {p_['ref'] for p_ in state["pending"]}:
        rep["notes"].append(f"already sent: {ref}")
        return rep
    lmt = broker.round_price(c["ticker"], price * (1 - s["bot"]["limit_collar"]), "SELL")
    rep["orders"].append(f"SELL {qty} {c['ticker']} LMT {lmt} (core: trim to {keep} shares = "
                         f"{s['risk']['max_order_weight']:.0%} of {equity:,.0f} USD)")
    if not dry_run:
        broker.place_limit(c["ticker"], "SELL", qty, lmt, ref)
        state["pending"].append({"ref": ref, "ticker": c["ticker"], "action": "SELL", "qty": qty, "book": "core",
                                 "date": today, "filled": 0, "ref_px": price, "fx": 1.0})
    return rep


# ------------------------------------------------------------------ entry point
def needed_keys(s: dict, state: dict, run: str) -> list[str]:
    """Tonight's tickers: core assets, every candidate of the books decided tonight, everything held."""
    keys = [s["core"]["risk_asset"], s["core"]["safe_asset"]]
    keys += [tk for c in books(s).values() if c["run"] == run for tk in c["candidates"]]
    keys += list(expected_positions(state)) + [p["ticker"] for p in state["pending"]]
    return list(dict.fromkeys(keys))


def fresh_panel(s: dict, keys: list[str] | None = None) -> dict:
    keys = keys or list(s["universe"])
    failed = []
    for key in keys:
        try:
            yahoo = s["universe"][key]["yahoo"] if key in s["universe"] else key     # watch-only US tickers
            download(key, yahoo, s["data"]["download_start"], folder="live")
        except Exception:  # noqa: BLE001  a missing download falls back to the last saved copy
            failed.append(key)
    if failed:
        log(f"price download failed for {failed}; using the last saved copy", "ALERT")
    return load_panel(keys, how="outer", folder="live")


def live_panel(s: dict, keys: list[str]) -> dict:
    """The prices the data bot saved in data/live/ (no network); a ticker with no saved file is downloaded."""
    for key in keys:
        if not cache_file(key, "live").exists():
            try:
                download(key, s["universe"][key]["yahoo"] if key in s["universe"] else key,
                         s["data"]["download_start"], folder="live")
            except Exception:  # noqa: BLE001
                pass
    have = [k for k in keys if cache_file(k, "live").exists()]
    return load_panel(have, how="outer", folder="live")


def fx_rates(s: dict, cached: bool = False) -> dict[str, float]:
    """USD per 1 unit of every non-USD currency the bot trades (Yahoo daily close). cached=True: saved rate."""
    out = {}
    for cur in sorted({spec["ibkr"]["currency"] for spec in s["universe"].values()} - {"USD"}):
        key = f"FX_{cur}USD"
        df = None
        if not cached or not cache_file(key, "live").exists():
            try:
                df = download(key, f"{cur}USD=X", "2024-01-01", folder="live")
            except Exception:  # noqa: BLE001  fall back to the last saved rate
                df = None
        if df is None:
            df = load_panel([key], folder="live")["close"].rename(columns=lambda c: "Close")
        out[cur] = float(df["Close"].dropna().iloc[-1])
    return out


def session_day(panel: dict, s: dict, run: str) -> pd.Timestamp:
    """The date of tonight's session: the core asset's last bar (EU/UK run) or the latest US bar (US run)."""
    if run == "evening":
        return panel["close"][s["core"]["risk_asset"]].dropna().index[-1]
    us = [tk for c in books(s).values() if c["run"] == run for tk in c["candidates"] if tk in panel["close"]]
    # the latest day on which at least half of the US tickers have a bar: one ticker priced elsewhere (ASML trades
    # as its Amsterdam line, which closes earlier) must not make a day with no US bars look like tonight's session
    have = panel["close"][us].notna().sum(axis=1)
    full = have[have >= max(1, len(us) // 2)]
    return full.index[-1] if len(full) else panel["close"][us].dropna(how="all").index[-1]


def broker_keys(s: dict, state: dict, run: str | None = None) -> list[str]:
    """Tickers IBKR must recognise for this run (only tradable ones): far fewer than the whole universe."""
    keys = needed_keys(s, state, run) if run else (
        [s["core"]["risk_asset"], s["core"]["safe_asset"]] + list(expected_positions(state))
        + [p["ticker"] for p in state["pending"]])
    return [k for k in dict.fromkeys(keys) if k in s["universe"]]


def write_watchlist(s: dict, panel: dict, state: dict, run: str) -> None:
    """logs/watchlist.json: today's signal for every candidate (ETFs and stocks) of the books decided in this run."""
    f = path("logs", "watchlist.json")
    data = json.loads(f.read_text()) if f.exists() else {}
    held = {t["ticker"]: t for t in state["sleeves"]}
    close = panel["close"]
    for b, c in books(s).items():
        if c["run"] != run:
            continue
        tks = [tk for tk in c["candidates"] if tk in close and close[tk].notna().any()]
        day = max(close[tk].dropna().index[-1] for tk in tks)
        sig, mom, _, _ = sleeve_signals(panel, s, day, c["idea"], tks)
        rows = []
        for tk in tks:
            cc = close[tk].dropna()
            rows.append({"ticker": tk, "currency": currency(s, tk), "date": cc.index[-1].strftime("%Y-%m-%d"),
                         "close": round(float(cc.iloc[-1]), 4),
                         "chg_1d": float(cc.iloc[-1] / cc.iloc[-2] - 1) if len(cc) > 1 else None,
                         "chg_5d": float(cc.iloc[-1] / cc.iloc[-6] - 1) if len(cc) > 5 else None,
                         "mom_50d": None if pd.isna(mom[tk]) else float(mom[tk]),
                         "from_50d_high": float(cc.iloc[-1] / cc.iloc[-50:].max() - 1),
                         "above_200d": bool(len(cc) >= 200 and cc.iloc[-1] > cc.iloc[-200:].mean()),
                         "entry": bool(sig[tk]["entry"] > 0), "exit": bool(sig[tk]["exit"] > 0),
                         "held": tk in held and held[tk].get("book", "sleeve") == b})
        rows.sort(key=lambda r: (not r["held"], not r["entry"], -(r["mom_50d"] or -9)))
        data[b] = {"name": c["name"], "idea": c["idea"], "day": day.strftime("%Y-%m-%d"), "trade": c["trade"],
                   "slots": c["slots"] if c["trade"] else 0,
                   "slot_weight": c["slot_weight"], "updated": datetime.now().isoformat(timespec="seconds"), "rows": rows}
    tmp = f.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, indent=1))
    os.replace(tmp, f)


def connect(s: dict, offline: bool, state: dict, fx: dict | None = None, keys: list[str] | None = None,
            readonly: bool = False, client_offset: int = 0) -> Broker:
    if offline:
        from src.broker import OpenOrder
        b = FakeBroker(cash=state["cash"], fx=dict(fx or {}),
                       ccy={k: v["ibkr"]["currency"] for k, v in s["universe"].items() if v["ibkr"]["currency"] != "USD"})
        b.pos = expected_positions(state)
        for p in state["pending"]:          # orders still waiting at the broker stay waiting in the fake account
            b.orders[p["ref"]] = OpenOrder(p["ref"], p["ticker"], p["action"], p["qty"] - p.get("filled", 0), "LMT",
                                           p.get("ref_px", 0.0))
        for t in state["sleeves"]:
            b.orders[t["stop_ref"]] = OpenOrder(t["stop_ref"], t["ticker"], "SELL", t["shares"], "STP", t["stop_px"])
        return b
    if s["broker"]["mode"] == "live":                      # real money: every lock must be open (src/golive.py)
        from src.golive import check
        closed = check(s)
        if closed:
            raise SystemExit("LIVE BLOCKED, nothing traded. Closed locks: " + " | ".join(closed))
    elif s["broker"]["mode"] != "paper":
        raise SystemExit("broker.mode must be 'paper' or 'live': refusing to run")
    from src.broker import IBKRBroker
    return IBKRBroker(s, readonly=readonly, keys=keys, client_offset=client_offset)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["evening", "us-evening", "now", "morning", "trim-core", "watch", "status", "pause", "resume"])
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--offline", action="store_true", help="no IB Gateway: fake account built from state")
    ap.add_argument("--asof", help="dry run as if it were this date (YYYY-MM-DD)")
    ap.add_argument("--cached", action="store_true", help="use the prices the data bot saved; don't download")
    a = ap.parse_args()
    s = load_settings()
    b = s["bot"]
    tz = ZoneInfo(b["timezone"])
    now = datetime.now(tz)

    if a.cmd == "pause":
        PAUSE.write_text(f"created by hand on {now:%Y-%m-%d %H:%M}\n")
        print("Paused: no new sleeve trades. Core and exits keep running. `python -m src.bot resume` to undo.")
        return 0
    if a.cmd == "resume":
        PAUSE.unlink(missing_ok=True)
        print("Resumed: new sleeve trades allowed from the next evening run.")
        return 0
    state = load_state(s)
    if a.cmd == "status":
        print(json.dumps(state, indent=2, default=str))
        print("PAUSED" if PAUSE.exists() else "not paused")
        return 0
    if a.cmd == "watch":
        for run in ("evening", "us_evening"):
            write_watchlist(s, fresh_panel(s, needed_keys(s, state, run)), state, run)
        print("watchlist written: logs/watchlist.json")
        return 0
    if (a.offline or a.asof) and not a.dry_run:
        raise SystemExit("--offline / --asof are for dry runs only")

    code = 0
    with RunLock():
        work = copy.deepcopy(state) if a.dry_run else state
        tag = "DRY RUN " if a.dry_run else ""
        msg: list[str] = []
        if a.cmd == "trim-core":
            hm = now.strftime("%H:%M")
            if not a.dry_run and (now.weekday() >= 5 or not (b["market_open"] <= hm < b["market_close"])):
                log(f"trim-core needs the market open ({b['market_open']}-{b['market_close']} NL); it's {now:%a %H:%M}")
                return EXIT_NOT_YET
            tk = work["core"]["ticker"]
            price = float(fresh_panel(s, [tk])["close"][tk].dropna().iloc[-1]) if tk else 0.0
            broker = connect(s, a.offline, work)
            if a.offline and tk:
                broker.marks[tk] = price
            try:
                rep = run_trim(s, broker, work, price, fx_rates(s), now.strftime("%Y-%m-%d"), a.dry_run)
            finally:
                broker.close()
            log(f"{tag}trim-core: " + (f"STOPPED: {rep['stopped']}" if rep["stopped"] else
                                       "; ".join(rep["orders"] + rep["notes"]) or "nothing to do"),
                "ALERT" if rep["stopped"] else "info")
            msg.append(f"✂️ {tag}Core trim {rep['day']}\n" + "\n".join(rep["orders"] + rep["notes"] + [rep["stopped"] or ""]))
            code = EXIT_STOPPED if rep["stopped"] else 0
        elif a.cmd in ("evening", "us-evening", "now"):
            run = "us_evening" if a.cmd == "us-evening" else "evening"
            title = "US evening" if run == "us_evening" else "Evening"
            if a.cmd != "now" and not a.dry_run:
                hh, mm = map(int, b[f"{run}_after"].split(":"))
                if now.weekday() >= 5 or (now.hour, now.minute) < (hh, mm):
                    log(f"{title} run skipped: {now:%a %H:%M} Netherlands time is not a weekday after {b[f'{run}_after']}")
                    return EXIT_NOT_YET
            if a.cmd == "now" and not a.dry_run:
                hm = now.strftime("%H:%M")
                if now.weekday() >= 5 or not (b["market_open"] <= hm < b["market_close"]):
                    log(f"'now' needs the market open ({b['market_open']}-{b['market_close']} NL); it's {now:%a %H:%M}. Use the evening run.")
                    return EXIT_NOT_YET
            keys = needed_keys(s, work, run)
            panel = live_panel(s, keys) if a.cached else fresh_panel(s, keys)
            fx = fx_rates(s, cached=a.cached)
            if a.cmd == "now":
                # catch-up: decide on the last COMPLETED close (yesterday); today's bar is still forming
                panel = {f: df.loc[df.index < pd.Timestamp(now.date())] for f, df in panel.items()}
            if a.asof:
                panel = {f: df.loc[:a.asof] for f, df in panel.items()}
            day = session_day(panel, s, run)
            if a.cmd != "now" and not a.asof and day.date() != now.date():
                log(f"{title}: no bar for today ({now.date()}); last bar {day.date()}: holiday or data not in yet. Nothing to do.")
                print(f"SUMMARY: waiting: no {day.date()} -> {now.date()} bar yet")
                return EXIT_NOT_YET
            if a.cmd == "now":
                tag += "CATCH-UP (orders sent now, on the close of " + day.strftime("%a %d %b") + ") "
            broker = connect(s, a.offline, work, fx, keys=broker_keys(s, work, run))
            if a.offline:   # the fake account is valued at the same closes the bot sees
                broker.marks.update(panel["close"].ffill().loc[day].dropna().to_dict())
            try:
                rep = run_evening(s, broker, panel, work, day, a.dry_run, run, fx)
            finally:
                broker.close()
            rep["fx"] = fx
            if rep["stopped"]:
                code = EXIT_STOPPED
                log(f"{tag}{title} run STOPPED: {rep['stopped']}", "ALERT")
                msg.append(f"🛑 {tag}{title} {rep['day']}: bot STOPPED, nothing traded.\n{rep['stopped']}")
            else:
                log(f"{tag}{title.lower()} {rep['day']}: equity {rep['equity']:,.0f} USD, core -> {rep['core_target'] or 'cash'}, "
                    f"exposure after {rep['gross_after']:.0%}, {len(rep['orders'])} order(s)")
                for o in rep["orders"]:
                    log(f"  {o}")
                sl = ", ".join(f"{t['ticker']} {t['shares']} ({t.get('book', 'sleeve')})" for t in work["sleeves"]) or "none"
                head = f"🌙 {tag}{title} {rep['day']}\nBook value: {rep['equity']:,.0f} USD\n"
                if run == "evening":
                    head += f"Core holds tomorrow: {rep['core_target'] or 'cash'}\n"
                msg.append(head + f"Sleeves open: {sl}\n"
                           f"Orders for the open: " + ("\n• " + "\n• ".join(rep["orders"]) if rep["orders"] else "none"))
            for n in rep["notes"]:
                log(f"  note: {n}")
            if rep["notes"]:
                msg.append("Notes:\n• " + "\n• ".join(rep["notes"]))
            print("SUMMARY: " + (f"STOPPED: {rep['stopped']}" if rep["stopped"] else
                                 f"{len(rep['orders'])} order(s) {'planned (dry run)' if a.dry_run else 'sent'}, book {rep['equity']:,.0f} USD, "
                                 f"invested after orders {rep['gross_after']:.0%}"))
        else:
            broker = connect(s, a.offline, work, keys=broker_keys(s, work))
            try:
                rep = run_morning(s, broker, work, now.strftime("%Y-%m-%d"), a.dry_run)
            finally:
                broker.close()
            log(f"{tag}morning check: {len(rep['fills'])} fill message(s), {len(rep['stops'])} stop(s) placed")
            lines = rep["fills"] + rep["stops"] + rep["notes"]
            for m in lines:
                log(f"  {m}", "ALERT" if m.startswith(("ALERT", "STOP filled")) else "info")
            print(f"SUMMARY: {len(rep['fills'])} fill(s) recorded, {len(rep['stops'])} stop(s) placed, "
                  f"{len(rep['notes'])} order(s) still open")
            msg.append(f"☀️ {tag}Fill check {rep['day']}\n" + ("• " + "\n• ".join(lines) if lines else "nothing to do"))
        with open(path("logs", "runs.jsonl"), "a", encoding="utf-8") as f:
            f.write(json.dumps({"at": now.isoformat(timespec="seconds"), "cmd": a.cmd, "dry_run": a.dry_run,
                                **{k: v for k, v in rep.items()}}, default=str) + "\n")
        if not a.dry_run:
            save_state(work)
            notify.send("\n\n".join(msg))
    return code


if __name__ == "__main__":
    sys.exit(main())
