"""Whole-account backtest of the LIVE setup: every book in settings, sharing one pot of cash, in the live bot's order.

  python -m src.portfolio            the live mix, with realistic fills, per period + per book
  python -m src.portfolio --compare  the live mix against a few allocations fixed in advance (judged on 2015-2024 only)

Same mechanics as src/decide.py: signal at the close, fill at the next open, the core first, then each book in the
order of books() (idle cash only, never borrowing), no ticker in two books, a stop per position at the broker,
max days held, costs on both sides, the daily-loss block and the drawdown brake from [risk].
Realistic fills (default on): a buy opening more than bot.max_chase above its signal close is skipped (the live bot
would not chase it); one opening more than bot.limit_collar above pays that collar (the live retry price).
Prices: data/long/ (2013+) for every period, so all periods are judged on the same data. Signals use each ticker's
own prices; the account is valued in USD (EUR tickers converted with the day's EUR/USD, data/long/EURUSD.csv). Today's index members only (survivorship bias): results lean optimistic.
Choosing between allocations uses 2015-2024 only (history + training); 2025+ is shown, never used to choose (rule 6).
"""
from __future__ import annotations

import argparse
import copy
import json
from dataclasses import dataclass
from datetime import datetime

import numpy as np
import pandas as pd

from src import signals
from src.baskets import BASKETS, basket_of
from src.config import ROOT, load_settings, path


@dataclass
class Pos:
    book: str
    ticker: str
    shares: float
    entry_px: float
    stop_px: float
    entry_i: int


def load(s: dict, books: dict) -> dict:
    from src.data import load_panel
    keys = {s["core"]["risk_asset"], s["core"]["safe_asset"]}
    for b in books.values():
        keys |= set(b["candidates"])
    have = [k for k in sorted(keys) if path("data", "long", f"{k}.csv").exists()]
    return load_panel(have, how="outer", folder="long")


def to_usd(panel: dict, s: dict) -> dict:
    """The same prices in USD (EUR tickers x the day's EUR/USD), for valuing the account. Signals keep local prices."""
    from src.data import download, load_panel
    f = path("data", "long", "EURUSD.csv")
    if not f.exists():
        download("EURUSD", "EURUSD=X", s["history"]["download_start"], folder="long")
    fx = load_panel(["EURUSD"], folder="long")["close"]["EURUSD"].reindex(panel["close"].index).ffill().bfill()
    eur = [t for t in panel["close"].columns if s["universe"].get(t, {}).get("currency", "USD") == "EUR"]
    out = {}
    for k, v in panel.items():
        v = v.copy()
        if k in ("open", "high", "low", "close") and eur:
            v[eur] = v[eur].mul(fx, axis=0)
        out[k] = v
    return out


def precompute(panel: dict, s: dict, books: dict) -> dict:
    """Every signal, decided at each close from data up to that close (rules are look-ahead tested elsewhere)."""
    c = s["core"]
    w = signals.trend_switch(panel, c["risk_asset"], c["safe_asset"], c["ma_days"])
    core = pd.Series(np.where(w[c["risk_asset"]] > 0, c["risk_asset"], np.where(w[c["safe_asset"]] > 0, c["safe_asset"], "")),
                     index=w.index)
    out = {"core": core, "books": {}}
    for k, b in books.items():
        tks = [t for t in b["candidates"] if t in panel["close"].columns]
        if not tks:
            continue
        rule, central, _, stop, max_days = signals.IDEAS[b["idea"]]
        sub = {f: v[tks] for f, v in panel.items()}            # each rule only sees its own basket (as decide.py)
        sig = {t: rule(sub, t, **central) for t in tks}
        out["books"][k] = {"entry": pd.DataFrame({t: sig[t]["entry"] for t in tks}) > 0,
                           "exit": pd.DataFrame({t: sig[t]["exit"] for t in tks}) > 0,
                           "rank": sub["close"] / sub["close"].shift(50) - 1.0,
                           "stop": stop, "max_days": max_days, "slots": b["slots"], "w": b["slot_weight"]}
    return out


def simulate(panel: dict, s: dict, pre: dict, start: str, end: str | None = None, core_weight: float | None = None,
             realistic: bool = True) -> dict:
    cw = s["core"]["weight"] if core_weight is None else core_weight
    cost, collar, chase = s["costs"]["cost_per_side"], s["bot"]["limit_collar"], s["bot"]["max_chase"]
    day_lim, dd_lim = s["risk"]["max_daily_loss_no_new_sleeves"], s["risk"].get("max_drawdown_no_new_sleeves")
    dates = panel["open"].loc[start:end].index
    O, L = panel["open"].loc[dates], panel["low"].loc[dates]
    C = panel["close"].ffill().loc[dates]
    sig_close = panel["close"].ffill()
    cash, core_tk, core_sh = 1.0, "", 0.0
    pos: list[Pos] = []
    pend_core, pend_exit, pend_entry = None, set(), []          # pend_entry: (book, ticker, signal close)
    peak, prev_eq = 1.0, 1.0
    eq_hist, gross_hist, closed, skipped = [], [], [], 0

    def value(px):
        return cash + (core_sh * px[core_tk] if core_tk else 0.0) + sum(p.shares * px[p.ticker] for p in pos)

    for i, d in enumerate(dates):
        o, lo, c = O.loc[d], L.loc[d], C.loc[d]
        px_open = o.fillna(C.iloc[i - 1] if i else c)
        for p in [p for p in pos if (p.book, p.ticker) in pend_exit and not np.isnan(o[p.ticker])]:
            cash += p.shares * o[p.ticker] * (1 - cost)
            closed.append((p, d, o[p.ticker], "exit"))
            pos.remove(p)
        pend_exit = {x for x in pend_exit if any((p.book, p.ticker) == x for p in pos)}
        if pend_core is not None and (not core_tk or not np.isnan(o[core_tk])):
            if core_tk:
                cash += core_sh * o[core_tk] * (1 - cost)
                core_tk, core_sh = "", 0.0
            if pend_core and not np.isnan(o[pend_core]):
                spend = min(cw * value(px_open), cash)
                core_tk, core_sh = pend_core, spend * (1 - cost) / o[pend_core]
                cash -= spend
            pend_core = None
        for p in [p for p in pos if p.entry_i < i and o[p.ticker] <= p.stop_px]:
            cash += p.shares * o[p.ticker] * (1 - cost)
            closed.append((p, d, o[p.ticker], "stop-gap"))
            pos.remove(p)
        eq_open = value(px_open)
        for bk, tk, ref in pend_entry:                           # book priority order is kept in the list
            b = pre["books"][bk]
            if np.isnan(o[tk]) or sum(p.book == bk for p in pos) >= b["slots"] or any(p.ticker == tk for p in pos):
                continue
            fill = o[tk]
            if realistic and ref > 0:
                if fill > ref * (1 + chase):
                    skipped += 1
                    continue                                     # gapped too far: the live bot doesn't chase
                if fill > ref * (1 + collar):
                    fill = fill * (1 + collar)                   # the live retry pays the collar
            spend = b["w"] * eq_open
            if spend > cash:                                     # idle cash only: never borrow
                continue
            cash -= spend
            pos.append(Pos(bk, tk, spend * (1 - cost) / fill, fill, fill * (1 - b["stop"]), i))
        pend_entry = []
        for p in [p for p in pos if lo[p.ticker] <= p.stop_px]:
            cash += p.shares * p.stop_px * (1 - cost)
            closed.append((p, d, p.stop_px, "stop"))
            pos.remove(p)

        eq = value(c)
        eq_hist.append(eq)
        gross_hist.append((eq - cash) / eq)
        peak = max(peak, eq)
        blocked = eq < prev_eq * (1 - day_lim) or (dd_lim and eq / peak - 1 <= -dd_lim)
        prev_eq = eq
        want = pre["core"].get(d, "")
        if cw > 0 and want != core_tk:
            pend_core = want
        for p in pos:
            b = pre["books"][p.book]
            if b["exit"].at[d, p.ticker] or (i - p.entry_i + 1) >= b["max_days"]:
                pend_exit.add((p.book, p.ticker))
        if not blocked:
            taken = {p.ticker for p in pos}
            for bk, b in pre["books"].items():
                free = b["slots"] - (sum(p.book == bk for p in pos) - sum(x[0] == bk for x in pend_exit))
                if free <= 0 or d not in b["entry"].index:
                    continue
                row = b["entry"].loc[d]
                cands = [t for t in row.index[row.values] if t not in taken]
                cands.sort(key=lambda t: -np.nan_to_num(b["rank"].at[d, t], nan=-9))
                for t in cands[:free]:
                    pend_entry.append((bk, t, float(sig_close.at[d, t])))
                    taken.add(t)

    eq = pd.Series(eq_hist, index=dates)
    tr = pd.DataFrame([{"book": p.book, "ticker": p.ticker, "entry": dates[p.entry_i], "exit": dx,
                        "ret": px / p.entry_px * (1 - cost) ** 2 - 1, "weight": pre["books"][p.book]["w"], "why": why}
                       for p, dx, px, why in closed], columns=["book", "ticker", "entry", "exit", "ret", "weight", "why"])
    return {"equity": eq, "trades": tr, "gross": pd.Series(gross_hist, index=dates), "skipped": skipped}


def metrics(r: dict) -> dict:
    eq = r["equity"]
    yrs = max((eq.index[-1] - eq.index[0]).days / 365.25, 1e-9)
    daily = eq.pct_change().dropna()
    dd = float((eq / eq.cummax() - 1).min())
    cagr = float(eq.iloc[-1] ** (1 / yrs) - 1)
    return {"cagr": cagr, "max_drawdown": dd, "return_per_drawdown": cagr / abs(dd) if dd < 0 else float("inf"),
            "sharpe": float(daily.mean() / daily.std() * np.sqrt(252)) if daily.std() > 0 else float("nan"),
            "avg_invested": float(r["gross"].mean()), "trades": int(len(r["trades"])), "skipped_gaps": int(r["skipped"])}


def by_book(r: dict) -> dict:
    t = r["trades"]
    out = {}
    for bk, g in t.groupby("book"):
        w, lo = g.ret[g.ret > 0].sum(), -g.ret[g.ret <= 0].sum()
        out[bk] = {"trades": int(len(g)), "pf": round(float(w / lo), 2) if lo > 0 else None,
                   "avg_trade": round(float(g.ret.mean()), 4), "contribution": round(float((g.ret * g.weight).sum()), 3)}
    return out


def periods(s: dict) -> dict:
    w = s["windows"]
    return {"history 2015-21": (w["history_start"], w["history_end"]), "training 2022-24": (w["train_start"], w["train_end"]),
            "locked 2025+": (w["lock_start"], None), "choose on 2015-24": (w["history_start"], w["train_end"]),
            "full 2015+": (w["history_start"], None)}


def run(s: dict, books: dict, core_weight=None, realistic=True, panel=None):
    panel = panel if panel is not None else load(s, books)
    pre = precompute(panel, s, books)                      # signals: local prices
    usd = to_usd(panel, s)                                 # account value: USD
    return {name: metrics(simulate(usd, s, pre, a, b, core_weight, realistic)) for name, (a, b) in periods(s).items()}, \
        by_book(simulate(usd, s, pre, s["windows"]["history_start"], None, core_weight, realistic)), panel


def live_books(s: dict) -> dict:
    from src.decide import books
    return {k: b for k, b in books(s).items() if b["trade"]}


def table(res: dict) -> str:
    rows = [f"{'period':20s} {'CAGR':>7s} {'max DD':>7s} {'ret/DD':>6s} {'Sharpe':>6s} {'invested':>8s} {'trades':>6s} {'gaps skipped':>12s}"]
    for k, m in res.items():
        rows.append(f"{k:20s} {m['cagr']:+7.1%} {m['max_drawdown']:7.1%} {m['return_per_drawdown']:6.2f} {m['sharpe']:6.2f} "
                    f"{m['avg_invested']:8.0%} {m['trades']:6d} {m['skipped_gaps']:12d}")
    return "\n".join(rows)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--compare", action="store_true")
    a = ap.parse_args()
    s = load_settings()
    live = live_books(s)
    res, bb, panel = run(s, live)
    print("WHOLE ACCOUNT, live mix, realistic fills (data/long; today's index members: optimistic)\n")
    print(table(res))
    print("\nBy book, 2015 -> today (contribution = sum of trade returns x slot size):")
    for k, v in bb.items():
        print(f"  {k:10s} {v['trades']:5d} trades  PF {v['pf']}  avg {v['avg_trade']:+.2%}  contribution {v['contribution']:+.2f}")
    pre = precompute(panel, s, live)                           # the expected path the dashboard compares paper with
    curve = simulate(to_usd(panel, s), s, pre, s["windows"]["lock_start"], None)["equity"]
    naive, _, _ = run(s, live, realistic=False, panel=panel)
    print(f"\nFill realism costs: CAGR {naive['full 2015+']['cagr']:+.1%} with every open filled vs "
          f"{res['full 2015+']['cagr']:+.1%} realistic (2015 -> today).")
    out = {"run_at": datetime.now().isoformat(timespec="seconds"), "live": res, "by_book": bb,
           "every_open_filled": naive, "books": sorted(live),
           "curve": [[d.strftime("%Y-%m-%d"), round(float(v), 4)] for d, v in curve.items()]}
    if a.compare:
        variants = {
            "live mix": (live, None),
            "no US breakout book (overlaps US rel. strength)": ({k: v for k, v in live.items() if k != "us"}, None),
            "core 70% (as originally tested)": (live, 0.70),
            "no core (stock books + ETF sleeve only)": (live, 0.0),
        }
        print("\nALLOCATIONS (fixed in advance). Chosen on 2015-2024 only; 2025+ for information.\n")
        print(f"{'allocation':48s} {'2015-24 ret/DD':>14s} {'CAGR':>7s} {'max DD':>7s} | {'2025+ CAGR':>10s} {'max DD':>7s}")
        out["compare"] = {}
        for name, (bks, cw) in variants.items():
            r, _, _ = run(s, bks, core_weight=cw, panel=panel)
            ch, lk = r["choose on 2015-24"], r["locked 2025+"]
            out["compare"][name] = r
            print(f"{name:48s} {ch['return_per_drawdown']:14.2f} {ch['cagr']:+7.1%} {ch['max_drawdown']:7.1%} | "
                  f"{lk['cagr']:+10.1%} {lk['max_drawdown']:7.1%}")
    f = path("results", "portfolio", "summary.json")
    f.write_text(json.dumps(out, indent=1, default=str), encoding="utf-8")
    print(f"\nSaved {f.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
