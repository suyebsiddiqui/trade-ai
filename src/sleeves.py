"""Sleeve funnel: every sleeve idea x every candidate ticker, judged by the fixed gates in settings.

  python -m src.sleeves            training window funnel (entries 2022-2024)
  python -m src.sleeves --lock     locked test for the survivors, runs ONCE
  python -m src.sleeves --lock --force

Trade management (same as the live bot will use):
  signal at close -> fill at next open
  stop-loss sits at the broker: if a day's low touches it, exit at the stop (or at the open if it gapped below)
  exit signal at close or max days reached -> sell at the next open
"""
from __future__ import annotations

import argparse
import json
from datetime import datetime
from functools import partial

import numpy as np
import pandas as pd

from src import backtest, signals
from src.config import load_settings, path
from src.data import load_panel, refresh_all


def simulate(panel: dict, ticker: str, sig: pd.DataFrame, stop: float, max_days: int,
             cost: float) -> pd.DataFrame:
    o = panel["open"][ticker].to_numpy()
    lo = panel["low"][ticker].to_numpy()
    c = panel["close"][ticker].to_numpy()
    dates = panel["open"].index
    entry = sig["entry"].to_numpy() > 0
    exit_ = sig["exit"].to_numpy() > 0
    n, i, rows = len(o), 0, []
    while i < n - 1:
        if not entry[i] or np.isnan(o[i + 1]):
            i += 1
            continue
        k0 = i + 1
        px_in = o[k0]
        stop_px = px_in * (1 - stop)
        k, px_out, why = k0, None, None
        while k < n:
            if k > k0 and o[k] <= stop_px:
                px_out, why = o[k], "stop-gap"
                break
            if lo[k] <= stop_px:
                px_out, why = stop_px, "stop"
                break
            held = k - k0 + 1
            if exit_[k] or held >= max_days:
                nxt = k + 1
                while nxt < n and np.isnan(o[nxt]):   # no bar that day: sell at the next open that exists
                    nxt += 1
                if nxt < n:
                    px_out, why, k = o[nxt], ("exit" if exit_[k] else "max-days"), nxt
                break
            k += 1
        if px_out is None:  # still open at the end of the data
            k = min(k, n - 1)
            px_out, why = c[k], "open"
        rows.append({"ticker": ticker, "entry": dates[k0], "exit": dates[k], "days": k - k0 + 1,
                     "ret": px_out / px_in - 1 - 2 * cost, "why": why})
        i = k  # an entry signal on the exit day may start the next trade
    return pd.DataFrame(rows, columns=["ticker", "entry", "exit", "days", "ret", "why"])


def stats(t: pd.DataFrame) -> dict:
    if t.empty:
        return {"trades": 0, "win_rate": np.nan, "avg_trade": np.nan, "profit_factor": np.nan,
                "total": 0.0, "max_dd": 0.0, "avg_days": np.nan}
    wins, losses = t.ret[t.ret > 0].sum(), -t.ret[t.ret <= 0].sum()
    eq = (1 + t.ret).cumprod()
    return {"trades": len(t), "win_rate": (t.ret > 0).mean(), "avg_trade": t.ret.mean(),
            "profit_factor": wins / losses if losses > 0 else np.inf,
            "total": eq.iloc[-1] - 1, "max_dd": (eq / eq.cummax().clip(lower=1) - 1).min(),
            "avg_days": t.days.mean()}


def window(t: pd.DataFrame, start: str, end: str | None) -> pd.DataFrame:
    m = t.entry >= pd.Timestamp(start)
    if end:
        m &= t.entry <= pd.Timestamp(end)
    return t[m]


def trades_for(panel, idea: str, ticker: str, overrides: dict, cost: float, guard: bool) -> pd.DataFrame:
    rule, central, _, stop, max_days = signals.IDEAS[idea]
    fn = partial(rule, ticker=ticker, **{**central, **overrides})
    if guard:
        backtest.check_no_lookahead(fn, panel)
    return simulate(panel, ticker, fn(panel), stop, max_days, cost)


def passes(st: dict, g: dict) -> bool:
    return (st["trades"] >= g["min_trades"] and st["avg_trade"] >= g["min_avg_trade"]
            and st["profit_factor"] >= g["min_profit_factor"])


def basket_trades(panel, idea: str, tickers: list[str], overrides: dict, cost: float, guard: bool) -> pd.DataFrame:
    """A sleeve is judged as a basket: the same rule on every candidate ticker, trades pooled.
    This is how it trades live (one sleeve, a few slots, filled by whichever tickers signal).
    Slot limits are applied later, when the account is built."""
    t = pd.concat([trades_for(panel, idea, tk, overrides, cost, guard) for tk in tickers], ignore_index=True)
    return t.sort_values("entry").reset_index(drop=True)


from src.baskets import BASKETS as _REG, tickers as _tickers  # noqa: E402  (one registry for every basket)

BASKETS = {k: (b.settings, b.sfx, b.folder) for k, b in _REG.items()}  # name -> (settings path, suffix, folder)


def basket_tickers(s: dict, name: str) -> list[str]:
    return _tickers(s, name)


def funnel(s: dict, tks: list[str], folder: str = "raw") -> tuple[pd.DataFrame, pd.DataFrame]:
    """Returns (per-idea basket verdicts, per-ticker breakdown for information only).
    Every basket is judged by the same fixed gates in [sleeves.gates_train]."""
    sl, w, cost = s["sleeves"], s["windows"], s["costs"]["cost_per_side"]
    g = sl["gates_train"]
    panel = load_panel(tks, how="outer", folder=folder)
    rows, per_ticker = [], []
    for idea, (_, _, neighbors, _, _) in signals.SLEEVE_IDEAS.items():
        t = window(basket_trades(panel, idea, tks, {}, cost, guard=True), w["train_start"], w["train_end"])
        st = stats(t)
        nb = [stats(window(basket_trades(panel, idea, tks, o, cost, guard=False), w["train_start"], w["train_end"]))
              for o in neighbors]
        nb_pf = min(x["profit_factor"] for x in nb)
        base_ok, nb_ok = passes(st, g), nb_pf >= g["neighbor_min_profit_factor"]
        fail = ("" if base_ok and nb_ok else
                "trades" if st["trades"] < g["min_trades"] else
                "avg" if st["avg_trade"] < g["min_avg_trade"] else
                "pf" if st["profit_factor"] < g["min_profit_factor"] else "neighbors")
        rows.append({"idea": idea, **st, "worst_neighbor_pf": nb_pf, "pass": base_ok and nb_ok, "failed_on": fail})
        for tk, tt in t.groupby("ticker"):
            per_ticker.append({"idea": idea, "ticker": tk, **stats(tt)})
    return pd.DataFrame(rows), pd.DataFrame(per_ticker)


BRIEF_COLS = ["idea", "trades", "avg_trade", "profit_factor", "worst_neighbor_pf", "pass", "failed_on"]


NOT_ACCOUNT = ("total", "max_dd")   # compounding OVERLAPPING basket trades one after another: not an account result


def show(df: pd.DataFrame) -> str:
    d = df.drop(columns=[c for c in NOT_ACCOUNT if c in df.columns])   # misleading for a basket (see NOT_ACCOUNT)
    for k in ("win_rate", "avg_trade", "total", "max_dd"):
        if k in d:
            d[k] = d[k].map(lambda v: f"{v:.1%}" if pd.notna(v) else "-")
    for k in ("profit_factor", "worst_neighbor_pf", "avg_days"):
        if k in d:
            d[k] = d[k].map(lambda v: f"{v:.2f}" if pd.notna(v) else "-")
    return d.to_string(index=False)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lock", action="store_true")
    ap.add_argument("--force", action="store_true")
    ap.add_argument("--brief", action="store_true", help="short summary output (full tables still saved)")
    ap.add_argument("--refresh", action="store_true", help="re-download prices first")
    ap.add_argument("--basket", choices=list(BASKETS), default="etf", help="which candidate list to test")
    ap.add_argument("--ideas", default="", help="--lock: only these training survivors (comma list), e.g. one approved idea")
    a = ap.parse_args()
    s = load_settings()
    if a.refresh:
        refresh_all(s)
    _, sfx, folder = BASKETS[a.basket]
    tks = basket_tickers(s, a.basket)

    if not a.lock:
        df, per_ticker = funnel(s, tks, folder)
        df.to_csv(path("results", f"sleeves{sfx}_train.csv"), index=False)
        per_ticker.to_csv(path("results", f"sleeves{sfx}_train_by_ticker.csv"), index=False)
        surv = df[df["pass"]]["idea"].tolist()
        path("results", f"sleeves{sfx}_survivors.json").write_text(json.dumps(surv, indent=2))
        print(f"TRAINING FUNNEL [{a.basket}] {s['windows']['train_start']} -> {s['windows']['train_end']}  "
              f"(each idea as a basket over {len(tks)} tickers)\n")
        print(show(df[BRIEF_COLS] if a.brief else df))
        print(f"\nSurvivors: {surv}   (per-ticker breakdown: results/sleeves{sfx}_train_by_ticker.csv)")
        return

    lock_file = path("results", "lock", f"sleeves{sfx}.json")
    surv = json.loads(path("results", f"sleeves{sfx}_survivors.json").read_text())
    old = json.loads(lock_file.read_text()) if lock_file.exists() else None
    done = set((old or {}).get("runs", {})) | {ln.split()[0] for ln in (old or {}).get("table", "").splitlines()[1:] if ln.split()}
    if a.ideas:
        want = [i.strip() for i in a.ideas.split(",") if i.strip()]
        surv = [i for i in surv if i in want]
    if old and not a.force:
        new = [i for i in surv if i not in done]          # an idea added later gets its own single locked run
        if not new:
            print(f"Locked test already run on {old['run_at']}:\n")
            print(old["table"])
            return
        print(f"Locked test of {sorted(done)} already run on {old['run_at']}; now running ONCE for new idea(s): {new}\n")
        surv = new
    else:
        old = None
    if not surv:
        print("No survivors from training: nothing to lock-test.")
        return
    g, cost = s["sleeves"]["gates_lock"], s["costs"]["cost_per_side"]
    panel = load_panel(tks, how="outer", folder=folder)
    rows, per_ticker = [], []
    for idea in surv:
        t = window(basket_trades(panel, idea, tks, {}, cost, guard=True), s["windows"]["lock_start"], None)
        st = stats(t)
        rows.append({"idea": idea, **st, "pass": passes(st, g)})
        t.to_csv(path("results", "lock", f"sleeve{sfx}_{idea}_trades.csv"), index=False)
        for tk, tt in t.groupby("ticker"):
            per_ticker.append({"idea": idea, "ticker": tk, **stats(tt)})
    df = pd.DataFrame(rows)
    table = show(df)
    print(f"LOCKED TEST {s['windows']['lock_start']} -> latest (run once)\n\n{table}")
    if per_ticker and not a.brief:
        print("\nBy ticker (information only, not a gate):\n" + show(pd.DataFrame(per_ticker)))
    now = datetime.now().isoformat(timespec="seconds")
    passed = df[df["pass"]]["idea"].tolist()
    if old:                                              # keep the earlier runs; add the new idea's row once
        table = old["table"] + "\n" + "\n".join(table.splitlines()[1:])
        passed = old.get("passed", []) + passed
    runs = {**(old or {}).get("runs", {}), **{i: now for i in df["idea"]}}
    rows = [r for r in (old or {}).get("rows", []) if r["idea"] not in set(df["idea"])] + [
        {k: (v.item() if hasattr(v, "item") else v) for k, v in r.items() if k not in NOT_ACCOUNT}
        for r in df.to_dict("records")]                  # structured: readers never parse the printed table
    lock_file.write_text(json.dumps({"run_at": (old or {}).get("run_at", now), "table": table, "passed": passed,
                                     "runs": runs, "rows": rows}, indent=2, default=str))
    print(f"\nPassed: {df['pass'].sum()} of {len(df)}. Saved results/lock/sleeves{sfx}.json")


if __name__ == "__main__":
    main()
