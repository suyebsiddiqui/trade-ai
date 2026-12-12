"""Core strategy study: trend switch between the risk asset and the safe asset.

  python -m src.run_core            training window: chosen MA + neighbors + benchmarks
  python -m src.run_core --brief    same, but print only the chosen MA and benchmarks
  python -m src.run_core --lock     locked test, runs ONCE (result saved to results/lock/)
  python -m src.run_core --lock --force   re-run the locked test (only if the code was wrong, never to tune)
"""
from __future__ import annotations

import argparse
import json
from datetime import datetime
from functools import partial

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
import pandas as pd

from src import backtest, signals
from src.config import load_settings, path
from src.data import load_panel

COLS = ["total_return", "cagr", "max_drawdown", "return_per_drawdown", "sharpe",
        "trades", "win_rate", "profit_factor"]


def fmt(m: dict) -> dict:
    out = {}
    for k in COLS:
        v = m[k]
        if k in ("total_return", "cagr", "max_drawdown", "win_rate"):
            out[k] = f"{v:.1%}"
        elif k == "trades":
            out[k] = int(v)
        else:
            out[k] = f"{v:.2f}"
    return out


def study(s: dict, start: str, end: str | None):
    c = s["core"]
    keys = list(dict.fromkeys([c["risk_asset"], c["safe_asset"], "CSPX"]))
    panel = load_panel(keys)
    cost = s["costs"]["cost_per_side"]
    rows, curves = {}, {}

    for ma in c["neighbors"]:
        fn = partial(signals.trend_switch, risk=c["risk_asset"], safe=c["safe_asset"], ma_days=ma)
        backtest.check_no_lookahead(fn, panel)
        r = backtest.run(panel, fn(panel), cost, start, end)
        name = f"trend {c['risk_asset']}/{c['safe_asset']} MA{ma}" + ("  <- chosen" if ma == c["ma_days"] else "")
        rows[name], curves[f"MA{ma}"] = fmt(r.metrics), r.equity

    for asset in keys:
        r = backtest.run(panel, signals.buy_and_hold(panel, asset), cost, start, end)
        rows[f"buy & hold {asset}"], curves[f"hold {asset}"] = fmt(r.metrics), r.equity
    return pd.DataFrame(rows).T, curves


def chart(curves: dict, title: str, out):
    fig, ax = plt.subplots(figsize=(10, 5))
    for name, eq in curves.items():
        ax.plot(eq.index, eq.values, lw=2.2 if name == "MA200" else 1.0, label=name)
    ax.set_title(title)
    ax.set_ylabel("growth of 1")
    ax.grid(alpha=0.3)
    ax.legend(fontsize=8)
    fig.tight_layout()
    fig.savefig(out, dpi=110)
    plt.close(fig)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lock", action="store_true")
    ap.add_argument("--force", action="store_true")
    ap.add_argument("--brief", action="store_true", help="short summary output (full tables still saved)")
    a = ap.parse_args()
    s = load_settings()
    w = s["windows"]

    if not a.lock:
        table, curves = study(s, w["train_start"], w["train_end"])
        print(f"TRAINING WINDOW {w['train_start']} -> {w['train_end']}\n")
        shown = table.loc[[i for i in table.index if "chosen" in i or "buy & hold" in i]] if a.brief else table
        print(shown.to_string())
        table.to_csv(path("results", "core_train.csv"))
        chart(curves, "Core trend switch - training window", path("reports", "core_train.png"))
        print("\nsaved results/core_train.csv and reports/core_train.png")
        return

    lock_file = path("results", "lock", f"core_trend_MA{s['core']['ma_days']}.json")
    if lock_file.exists() and not a.force:
        print(f"Locked test already run on {json.loads(lock_file.read_text())['run_at']}. Stored result:\n")
        print(pd.read_json(lock_file.read_text(), typ="series")["table"])
        return
    table, curves = study(s, w["lock_start"], None)
    chosen = table.loc[[i for i in table.index if "chosen" in i or "buy & hold" in i]]
    print(f"LOCKED TEST {w['lock_start']} -> latest (run once)\n")
    print(chosen.to_string())
    lock_file.write_text(json.dumps({"run_at": datetime.now().isoformat(timespec="seconds"),
                                     "table": chosen.to_string()}, indent=2))
    chart({k: v for k, v in curves.items() if k == "MA200" or k.startswith("hold")},
          "Core trend switch - LOCKED test", path("reports", "core_lock.png"))
    print(f"\nsaved {lock_file.relative_to(path('x').parent)} and reports/core_lock.png")


if __name__ == "__main__":
    main()
