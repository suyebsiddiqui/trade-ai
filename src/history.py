"""History test: does each strategy also hold up on 2015-2021, years no rule or setting was ever chosen on?

  python -m src.history --download             fetch long daily history (from [history].download_start) into data/long/
  python -m src.history                        test every traded / watched strategy, year by year (writes results/history/)
  python -m src.history --gate IDEA --basket B one rule on one basket: prints PASS / FAIL (used by the lab and the scout)

Why it is fair: the rules were chosen on 2022-2024 (training) and checked once on 2025+ (locked test). 2015-2021 is a
third, earlier stretch they never saw, with the 2015-16 sell-off, Q4 2018, the 2020 crash and the 2021 boom.
Nothing is tuned here: same rule, same settings, same costs, same fills (signal at the close, fill at the next open).

Gate ([history] in settings): over 2015-2021, at least min_trades trades, profit factor >= min_profit_factor and a
positive average trade in at least min_good_years of the years with 5+ trades. The core is judged on its own terms:
positive return and a better return per drawdown than buying and holding its risk asset.
Caveat: the stock baskets are TODAY's index members (survivorship bias), so this check is on the optimistic side.
"""
from __future__ import annotations

import argparse
import json
import subprocess
import sys
from datetime import datetime

import numpy as np
import pandas as pd

from src.baskets import BASKETS, basket_of, tickers
from src.config import ROOT, load_settings, path

FOLDER = "long"


def keys_for(s: dict) -> dict[str, str]:
    """Every ticker of every basket + the core assets -> its Yahoo symbol."""
    ks = {s["core"]["risk_asset"], s["core"]["safe_asset"], "CSPX"}
    for name in BASKETS:
        ks |= set(tickers(s, name))
    return {k: (s["universe"][k]["yahoo"] if k in s["universe"] else k) for k in sorted(ks)}


def download(s: dict) -> tuple[list[str], list[str]]:
    from src.data import download_many
    return download_many(keys_for(s), s["history"]["download_start"], folder=FOLDER)


def _panel(keys: list[str]) -> tuple[dict, list[str]]:
    from src.data import load_panel
    have = [k for k in keys if path("data", FOLDER, f"{k}.csv").exists()]
    return (load_panel(have, how="outer", folder=FOLDER) if have else None), have


def yearly(t: pd.DataFrame) -> list[dict]:
    from src.sleeves import stats
    out = []
    if t.empty:
        return out
    for y, g in t.groupby(pd.to_datetime(t.entry).dt.year):
        st = stats(g)
        out.append({"year": int(y), "trades": int(st["trades"]), "avg_trade": float(st["avg_trade"]),
                    "pf": None if not np.isfinite(st["profit_factor"]) else round(float(st["profit_factor"]), 2),
                    "win_rate": float(st["win_rate"])})
    return out


def period_of(s: dict, year: int) -> str:
    """Which test a year belongs to: 'history' (2015-2021), 'training' (2022-2024) or 'locked' (2025+)."""
    w = s["windows"]
    if year < int(w["train_start"][:4]):
        return "history"
    return "training" if year <= int(w["train_end"][:4]) else "locked"


def all_years(s: dict, t: pd.DataFrame) -> list[dict]:
    """Every year from the history start to today, each tagged with its test period (for reading, not a gate)."""
    from src.sleeves import window
    return [{**y, "period": period_of(s, y["year"])} for y in yearly(window(t, s["windows"]["history_start"], None))]


def judge(s: dict, t: pd.DataFrame) -> dict:
    """Verdict on the 2015-2021 trades of one rule."""
    from src.sleeves import stats, window
    w, g = s["windows"], s["history"]
    h = window(t, w["history_start"], w["history_end"])
    st = stats(h)
    yrs = [y for y in yearly(h) if y["trades"] >= 5]
    good = sum(y["avg_trade"] > 0 for y in yrs) / len(yrs) if yrs else 0.0
    pf = float(st["profit_factor"]) if st["trades"] else 0.0
    why = []
    if st["trades"] < g["min_trades"]:
        why.append(f"only {st['trades']} trades")
    if pf < g["min_profit_factor"]:
        why.append(f"profit factor {pf:.2f} < {g['min_profit_factor']}")
    if good < g["min_good_years"]:
        why.append(f"good years {good:.0%} < {g['min_good_years']:.0%}")
    return {"trades": int(st["trades"]), "pf": round(pf, 2) if np.isfinite(pf) else None,
            "avg_trade": None if not st["trades"] else round(float(st["avg_trade"]), 4),
            "win_rate": None if not st["trades"] else round(float(st["win_rate"]), 3),
            "good_years": round(good, 2), "years": yearly(h), "pass": not why, "why": "; ".join(why)}


def rule_trades(s: dict, idea: str, basket: str) -> tuple[pd.DataFrame, int]:
    from src.sleeves import basket_trades
    panel, have = _panel(tickers(s, basket))
    if not have:
        raise FileNotFoundError(f"no long history for {basket}: run python -m src.history --download")
    return basket_trades(panel, idea, have, {}, s["costs"]["cost_per_side"], guard=False), len(have)


def gate(s: dict, idea: str, basket: str) -> dict:
    t, n = rule_trades(s, idea, basket)
    r = judge(s, t)
    r["tickers"] = n
    r["all_years"] = all_years(s, t)
    return r


def core_test(s: dict) -> dict:
    from src.account import precompute, simulate
    c = s["core"]
    keys = list(dict.fromkeys([c["risk_asset"], c["safe_asset"], "CSPX", *s["sleeves"]["candidates"]]))
    panel, have = _panel(keys)
    if c["risk_asset"] not in have or c["safe_asset"] not in have:
        return {"pass": False, "why": "no long history for the core assets"}
    s2 = {**s, "sleeves": {**s["sleeves"], "candidates": [k for k in s["sleeves"]["candidates"] if k in have]}}
    w = s["windows"]
    r = simulate(panel, s2, w["history_start"], w["history_end"], core_weight=1.0, slots=0, pre=precompute(panel, s2))
    bh = {**s2, "core": {**c, "safe_asset": c["risk_asset"]}}
    b = simulate(panel, bh, w["history_start"], w["history_end"], core_weight=1.0, slots=0, pre=precompute(panel, bh))
    eq = r.equity
    years = [{"year": int(y), "return": float(g.iloc[-1] / g.iloc[0] - 1)} for y, g in eq.groupby(eq.index.year)]
    full = simulate(panel, s2, w["history_start"], None, core_weight=1.0, slots=0, pre=precompute(panel, s2)).equity
    prev, every = None, []
    for y, g in full.groupby(full.index.year):          # year return from the previous year's last close
        start = prev if prev is not None else g.iloc[0]
        every.append({"year": int(y), "return": float(g.iloc[-1] / start - 1), "period": period_of(s, int(y))})
        prev = g.iloc[-1]
    m, mb = r.metrics, b.metrics
    ok = m["cagr"] > 0 and m["return_per_drawdown"] >= mb["return_per_drawdown"]
    return {"cagr": round(m["cagr"], 4), "max_drawdown": round(m["max_drawdown"], 4),
            "return_per_drawdown": round(m["return_per_drawdown"], 2), "hold_cagr": round(mb["cagr"], 4),
            "hold_max_drawdown": round(mb["max_drawdown"], 4), "hold_return_per_drawdown": round(mb["return_per_drawdown"], 2),
            "years": years, "all_years": every, "start": str(eq.index[0].date()), "pass": bool(ok),
            "why": "" if ok else "loses money or does worse per drawdown than just holding " + c["risk_asset"]}


def run_all(s: dict) -> list[dict]:
    from src.decide import books
    out = [{"book": "core", "name": "Core trend switch", "idea": "trend_switch", "basket": "core", **core_test(s)}]
    done = {}
    for k, b in books(s).items():
        bk = basket_of(k, b)
        if bk not in BASKETS:
            continue
        key = (b["idea"], bk)
        if key not in done:
            try:
                done[key] = gate(s, b["idea"], bk)
            except FileNotFoundError as e:
                done[key] = {"pass": False, "why": str(e)}
        out.append({"book": k, "name": b["name"], "idea": b["idea"], "basket": bk, "traded": b["trade"], **done[key]})
    return out


def show(rows: list[dict]) -> str:
    lines = [f"{'strategy':44s} {'trades':>6s} {'PF':>5s} {'avg':>6s} {'good yrs':>8s}  verdict"]
    for r in rows:
        if r["book"] == "core":
            lines.append(f"{r['name'][:44]:44s} CAGR {r.get('cagr', 0):+.1%} (hold {r.get('hold_cagr', 0):+.1%}), "
                         f"ret/DD {r.get('return_per_drawdown')} vs {r.get('hold_return_per_drawdown')}  "
                         f"{'PASS' if r['pass'] else 'FAIL: ' + r['why']}")
            continue
        lines.append(f"{r['name'][:44]:44s} {r.get('trades', 0):6d} {str(r.get('pf')):>5s} "
                     f"{(r.get('avg_trade') or 0):+6.1%} {r.get('good_years', 0):8.0%}  "
                     f"{'PASS' if r['pass'] else 'FAIL: ' + r['why']}")
    return "\n".join(lines)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--download", action="store_true")
    ap.add_argument("--gate")
    ap.add_argument("--basket")
    ap.add_argument("--lock", action="store_true", help="with --gate: if it passes, run the one-time locked test")
    a = ap.parse_args()
    s = load_settings()
    if a.download:
        ok, failed = download(s)
        print(f"long history: {len(ok)} saved, {len(failed)} failed {failed[:20]}")
        return 0
    if a.gate:
        r = gate(s, a.gate, a.basket)
        print(f"HISTORY {'PASS' if r['pass'] else 'FAIL'} {a.gate} on {a.basket}: {r['trades']} trades, PF {r['pf']}, "
              f"good years {r['good_years']:.0%} {r['why']}".rstrip(), flush=True)
        if r["pass"] and a.lock:
            py = sys.executable.replace("pythonw.exe", "python.exe")
            return subprocess.run([py, "-W", "ignore", "-u", "-m", "src.sleeves", "--basket", a.basket, "--lock",
                                   "--ideas", a.gate, "--brief"], cwd=ROOT).returncode
        return 0 if r["pass"] else 1
    rows = run_all(s)
    out = path("results", "history", "summary.json")
    out.write_text(json.dumps({"run_at": datetime.now().isoformat(timespec="seconds"), "window":
                               [s["windows"]["history_start"], s["windows"]["history_end"]], "rows": rows},
                              indent=1, default=str), encoding="utf-8")
    print(f"HISTORY TEST {s['windows']['history_start']} -> {s['windows']['history_end']} (rules chosen on "
          f"{s['windows']['train_start'][:4]}-{s['windows']['train_end'][:4]}; nothing tuned)\n")
    print(show(rows))
    print(f"\nSaved {out.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
