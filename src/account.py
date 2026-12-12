"""The whole account: core trend switch + breakout sleeve slots, simulated day by day.

  python -m src.account                      training window + locked window + slot-picking check
  python -m src.account --sleeve nasdaq100   same, but the 3 slots trade Nasdaq-100 stocks (research only)

Every day, in this order (the same order the live bot will follow):
  OPEN   fill orders queued last night: sells first (sleeve exits, core switch), then buys
         a sleeve already held whose open gapped below its stop exits at the open
  DAY    a sleeve whose low touches its stop exits at the stop (stop sits at the broker)
  CLOSE  value the account, then queue tomorrow's orders:
           core: if the switch says a different asset, sell it all and buy the new one (core_weight of equity)
           sleeves: exit on the rule's exit signal or max days held
                    new entries fill free slots (slot_weight of equity each), best-ranked first,
                    unless the account fell more than the daily-loss limit today
Costs: cost_per_side on the value of every buy and sell. Idle cash earns nothing (conservative).
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass, field

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
import numpy as np
import pandas as pd

from src import signals
from src.config import load_settings, path
from src.data import load_panel


@dataclass
class SleeveTrade:
    ticker: str
    shares: float
    entry_px: float
    stop_px: float
    entry_i: int


@dataclass
class AccountResult:
    equity: pd.Series
    trades: pd.DataFrame
    slots_used: pd.Series
    gross: pd.Series
    metrics: dict = field(default_factory=dict)


def precompute(panel: dict, s: dict, idea: str = "breakout", tks: list[str] | None = None):
    """All signals are decided from data up to each close (look-ahead guarded in run_core / sleeves)."""
    c = s["core"]
    core_w = signals.trend_switch(panel, c["risk_asset"], c["safe_asset"], c["ma_days"])
    core_asset = pd.Series(np.where(core_w[c["risk_asset"]] > 0, c["risk_asset"],
                                    np.where(core_w[c["safe_asset"]] > 0, c["safe_asset"], "")),
                           index=core_w.index)
    rule, central, _, stop, max_days = signals.SLEEVE_IDEAS[idea]
    tks = s["sleeves"]["candidates"] if tks is None else tks
    entry = pd.DataFrame({t: rule(panel, t, **central)["entry"] for t in tks}) > 0
    exit_ = pd.DataFrame({t: rule(panel, t, **central)["exit"] for t in tks}) > 0
    rank = panel["close"][tks] / panel["close"][tks].shift(50) - 1.0   # stronger 50-day run = picked first
    return core_asset, entry, exit_, rank, stop, max_days


def simulate(panel: dict, s: dict, start: str, end: str | None = None, core_weight: float | None = None,
             slots: int | None = None, slot_weight: float | None = None, pick: str = "momentum",
             seed: int = 0, pre=None) -> AccountResult:
    core_weight = s["core"]["weight"] if core_weight is None else core_weight
    slot_weight = s["sleeves"]["slot_weight"] if slot_weight is None else slot_weight
    slots = round(s["sleeves"]["total_weight"] / s["sleeves"]["slot_weight"]) if slots is None else slots
    cost = s["costs"]["cost_per_side"]
    loss_limit = s["risk"]["max_daily_loss_no_new_sleeves"]
    core_asset, entry, exit_, rank, stop, max_days = pre or precompute(panel, s)
    rng = np.random.default_rng(seed)

    dates = panel["open"].loc[start:end].index
    O = panel["open"].loc[dates]
    L = panel["low"].loc[dates]
    C = panel["close"].ffill().loc[dates]

    cash = 1.0
    core_tk, core_sh = "", 0.0
    open_trades: list[SleeveTrade] = []
    pend_core: str | None = None          # asset to switch the core into at the next open
    pend_exit: set[str] = set()
    pend_entry: list[str] = []
    prev_eq = 1.0
    eq_hist, slot_hist, gross_hist, done = [], [], [], []

    def value(px: pd.Series) -> float:
        v = cash + (core_sh * px[core_tk] if core_tk else 0.0)
        return v + sum(t.shares * px[t.ticker] for t in open_trades)

    for i, d in enumerate(dates):
        o, lo, c = O.loc[d], L.loc[d], C.loc[d]
        px_open = o.fillna(C.iloc[i - 1] if i else c)

        # ---- OPEN: sells first
        for t in [t for t in open_trades if t.ticker in pend_exit and not np.isnan(o[t.ticker])]:
            cash += t.shares * o[t.ticker] * (1 - cost)
            done.append((t, d, o[t.ticker], "exit"))
            open_trades.remove(t)
        pend_exit = {tk for tk in pend_exit if any(t.ticker == tk for t in open_trades)}  # unfilled stay queued
        if pend_core is not None and (not core_tk or not np.isnan(o[core_tk])):
            if core_tk:
                cash += core_sh * o[core_tk] * (1 - cost)
                core_tk, core_sh = "", 0.0
            eq_open = value(px_open)
            if pend_core and not np.isnan(o[pend_core]):
                spend = core_weight * eq_open
                core_tk, core_sh = pend_core, spend * (1 - cost) / o[pend_core]
                cash -= spend
            pend_core = None
        for t in [t for t in open_trades if t.entry_i < i and o[t.ticker] <= t.stop_px]:
            cash += t.shares * o[t.ticker] * (1 - cost)
            done.append((t, d, o[t.ticker], "stop-gap"))
            open_trades.remove(t)
        # ---- OPEN: buys
        eq_open = value(px_open)
        for tk in pend_entry:
            if len(open_trades) >= slots or np.isnan(o[tk]):
                continue
            spend = slot_weight * eq_open
            sh = spend * (1 - cost) / o[tk]
            cash -= spend
            open_trades.append(SleeveTrade(tk, sh, o[tk], o[tk] * (1 - stop), i))
        pend_entry = []

        # ---- DAY: stops at the broker
        for t in [t for t in open_trades if lo[t.ticker] <= t.stop_px]:
            cash += t.shares * t.stop_px * (1 - cost)
            done.append((t, d, t.stop_px, "stop"))
            open_trades.remove(t)

        # ---- CLOSE
        eq = value(c)
        eq_hist.append(eq)
        slot_hist.append(len(open_trades))
        gross_hist.append((eq - cash) / eq)
        blocked = eq < prev_eq * (1 - loss_limit)
        prev_eq = eq

        want = core_asset.get(d, "")
        if want != core_tk:
            pend_core = want
        for t in open_trades:
            if exit_.at[d, t.ticker] or (i - t.entry_i + 1) >= max_days:
                pend_exit.add(t.ticker)
        if not blocked:
            held = {t.ticker for t in open_trades}
            free = slots - (len(open_trades) - len(pend_exit))
            cands = [tk for tk in entry.columns if entry.at[d, tk] and tk not in held]
            if pick == "momentum":
                cands.sort(key=lambda tk: -np.nan_to_num(rank.at[d, tk], nan=-9))
            elif pick == "random":
                rng.shuffle(cands)
            else:  # alphabetical
                cands.sort()
            pend_entry = cands[:max(free, 0)]

    equity = pd.Series(eq_hist, index=dates)
    tr = pd.DataFrame([{"ticker": t.ticker, "entry": dates[t.entry_i], "exit": dx, "days": dates.get_loc(dx) - t.entry_i + 1,
                        "ret": px / t.entry_px * (1 - cost) ** 2 - 1, "why": why} for t, dx, px, why in done],
                      columns=["ticker", "entry", "exit", "days", "ret", "why"])
    res = AccountResult(equity, tr, pd.Series(slot_hist, index=dates), pd.Series(gross_hist, index=dates))
    res.metrics = account_metrics(res)
    return res


def account_metrics(r: AccountResult) -> dict:
    eq = r.equity
    years = max((eq.index[-1] - eq.index[0]).days / 365.25, 1e-9)
    daily = eq.pct_change().dropna()
    dd = (eq / eq.cummax() - 1).min()
    cagr = eq.iloc[-1] ** (1 / years) - 1
    t = r.trades
    wins, losses = t.ret[t.ret > 0].sum(), -t.ret[t.ret <= 0].sum()
    return {"total_return": eq.iloc[-1] - 1, "cagr": cagr, "max_drawdown": dd,
            "return_per_drawdown": cagr / abs(dd) if dd < 0 else np.inf,
            "sharpe": daily.mean() / daily.std() * np.sqrt(252) if daily.std() > 0 else np.nan,
            "sleeve_trades": len(t), "sleeve_pf": wins / losses if losses > 0 else np.nan,
            "avg_slots_used": r.slots_used.mean(), "max_gross": r.gross.max()}


BRIEF_COLS = ["cagr", "max_drawdown", "return_per_drawdown", "sleeve_trades", "sleeve_pf"]


def fmt(m: dict) -> dict:
    pct = {"total_return", "cagr", "max_drawdown", "max_gross"}
    return {k: (f"{v:.1%}" if k in pct else f"{v:.2f}" if isinstance(v, float) else v) for k, v in m.items()}


def compare(panel, s, start, end, pre, label="breakout", extra=None):
    runs = {
        f"ACCOUNT core 70% + 3 {label} slots": simulate(panel, s, start, end, pre=pre),
        **{k: simulate(panel, s, start, end, pre=p) for k, p in (extra or {}).items()},
        "core only 100%": simulate(panel, s, start, end, core_weight=1.0, slots=0, pre=pre),
        "core 70% + 30% cash": simulate(panel, s, start, end, slots=0, pre=pre),
        "buy & hold CSPX": simulate(panel, {**s, "core": {**s["core"], "risk_asset": "CSPX", "safe_asset": "CSPX"}},
                                    start, end, core_weight=1.0, slots=0),
    }
    return pd.DataFrame({k: fmt(v.metrics) for k, v in runs.items()}).T, runs


def chart(runs: dict, title: str, out):
    fig, ax = plt.subplots(figsize=(10, 5))
    for name, r in runs.items():
        ax.plot(r.equity.index, r.equity.values, lw=2.2 if name.startswith("ACCOUNT") else 1.0, label=name)
    ax.set_title(title)
    ax.set_ylabel("growth of 1")
    ax.grid(alpha=0.3)
    ax.legend(fontsize=8)
    fig.tight_layout()
    fig.savefig(out, dpi=110)
    plt.close(fig)


def load_account_panel(s: dict, sleeve: str):
    """Core + benchmark from data/raw; sleeve candidates from their own folder (outer join on dates)."""
    base = list(dict.fromkeys([s["core"]["risk_asset"], s["core"]["safe_asset"], "CSPX"]))
    if sleeve == "etf":
        tks = s["sleeves"]["candidates"]
        return load_panel(list(dict.fromkeys(base + tks)), how="outer"), tks
    tks = s["research"]["nasdaq100"]["candidates"]
    a, b = load_panel(base, how="outer"), load_panel(tks, how="outer", folder="nasdaq100")
    return {f: pd.concat([a[f], b[f]], axis=1, join="outer").sort_index() for f in a}, tks


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--sleeve", choices=["etf", "nasdaq100"], default="etf")
    ap.add_argument("--brief", action="store_true",
                    help="key columns only, skip the slot-picking check (full tables still saved)")
    a = ap.parse_args()
    s = load_settings()
    w = s["windows"]
    panel, tks = load_account_panel(s, a.sleeve)
    sfx = "" if a.sleeve == "etf" else f"_{a.sleeve}"
    label = "breakout" if a.sleeve == "etf" else "Nasdaq-100 breakout"
    extra = {}
    if a.sleeve != "etf":   # add the current ETF account on the same (merged) calendar, side by side
        etf_panel, etf_tks = load_account_panel(s, "etf")
        add = [k for k in etf_tks if k not in panel["open"]]
        panel = {f: pd.concat([panel[f], etf_panel[f][add]], axis=1, join="outer").sort_index() for f in panel}
        extra = {"ACCOUNT core 70% + 3 ETF breakout slots (current)": precompute(panel, s, tks=etf_tks)}
    pre = precompute(panel, s, tks=tks)

    for name, start, end, png in [("TRAINING", w["train_start"], w["train_end"], f"account{sfx}_train.png"),
                                  ("LOCKED (components already passed; this is a check)", w["lock_start"], None,
                                   f"account{sfx}_lock.png")]:
        table, runs = compare(panel, s, start, end, pre, label, extra)
        print(f"\n{name} {start} -> {end or 'latest'}\n")
        print((table[BRIEF_COLS] if a.brief else table).to_string())
        table.to_csv(path("results", f"{png.replace('.png', '')}.csv"))
        chart(runs, f"Account{sfx} - {name.split(' ')[0].lower()} window", path("reports", png))

    if a.brief:
        return
    print("\nSLOT PICKING CHECK (training window only): how much does the pick order matter?")
    rows = {"momentum (chosen)": simulate(panel, s, w["train_start"], w["train_end"], pre=pre).metrics,
            "alphabetical": simulate(panel, s, w["train_start"], w["train_end"], pick="alpha", pre=pre).metrics}
    rnd = [simulate(panel, s, w["train_start"], w["train_end"], pick="random", seed=k, pre=pre).metrics
           for k in range(20)]
    for q, nm in [(0.1, "random, 10th pct"), (0.5, "random, median"), (0.9, "random, 90th pct")]:
        rows[nm] = {k: float(np.quantile([m[k] for m in rnd], q)) for k in rnd[0]}
    print(pd.DataFrame({k: fmt(v) for k, v in rows.items()}).T[
        BRIEF_COLS].to_string())


if __name__ == "__main__":
    main()
