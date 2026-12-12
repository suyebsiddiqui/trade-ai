"""Paper vs backtest scorecard ("Ready for real money?"): used by the dashboard and by the live-trading lock.

The expected return and worst drop come from the whole-account backtest of the LIVE mix (src/portfolio.py,
results/portfolio/summary.json: 2015 -> today, realistic fills), so paper is compared with what this exact setup
should do. Rerun `python -m src.portfolio` after changing books or sizing.
"""
from __future__ import annotations

import csv
import json
from datetime import datetime
from pathlib import Path

from src.bots.retire import results_for
from src.config import ROOT

LOGS = ROOT / "logs"


def tail(p: Path, n: int) -> list[str]:
    return p.read_text(encoding="utf-8").splitlines()[-n:] if p.exists() else []


def _csv(p: Path) -> list[dict]:
    if not p.exists():
        return []
    with open(p, encoding="utf-8", newline="") as f:
        return list(csv.DictReader(f))


def expected_metrics() -> dict:
    """CAGR and max drawdown the live mix should show (whole-account backtest, 2015 -> today, realistic fills)."""
    f = ROOT / "results" / "portfolio" / "summary.json"
    if f.exists():
        m = json.loads(f.read_text(encoding="utf-8"))["live"]["full 2015+"]
        return {"cagr": m["cagr"], "max_drawdown": m["max_drawdown"], "source": "live mix, 2015 -> today, realistic fills"}
    return {"cagr": 0.0, "max_drawdown": -1.0, "source": "no whole-account backtest yet (python -m src.portfolio)"}


def _pf(rows: list[dict]) -> float | None:
    win = sum(float(r["pnl_usd"]) for r in rows if float(r["pnl_usd"] or 0) > 0)
    loss = -sum(float(r["pnl_usd"]) for r in rows if float(r["pnl_usd"] or 0) < 0)
    return win / loss if loss > 0 else (None if not win else float("inf"))


def readiness(s: dict, runs: list[dict], now: datetime) -> dict:
    """Paper vs backtest scorecard: is the bot ready to be considered for real money? Counts only from
    project.paper_start (the day the tested sizing began). Every target comes from [readiness] in settings."""
    import pandas as pd
    from src.decide import books
    g, start = s["readiness"], s["project"]["paper_start"]
    today = now.strftime("%Y-%m-%d")
    real = [r for r in runs if not r.get("dry_run") and r.get("at", "")[:10] >= start]
    evening = [r for r in real if r.get("cmd") in ("evening", "us-evening")]
    # every weekday since the start whose two evening runs are over (today counts after 23:30)
    days = [d.strftime("%Y-%m-%d") for d in pd.bdate_range(start, today)]
    if now.strftime("%H:%M") < "23:30":
        days = [d for d in days if d != today]
    alerts = [a for a in tail(LOGS / "alerts.log", 2000) if a[:10] >= start]
    mismatch = [a for a in alerts if "Positions" in a or "differ" in a]
    probs = {}
    for d in days:
        done = {r["cmd"] for r in evening if r["at"][:10] == d and not r.get("stopped")}
        miss = [c for c in ("evening", "us-evening") if c not in done]
        stopped = [r["stopped"] for r in evening if r["at"][:10] == d and r.get("stopped")]
        if miss or stopped or any(a[:10] == d for a in mismatch):
            probs[d] = (["missed " + ", ".join(miss)] if miss else []) + [f"stopped: {x[:80]}" for x in stopped]
    window = days[-g["clean_days"]:]
    bad_window = [d for d in window if d in probs]

    eq = [(r["at"][:10], r["equity"]) for r in evening if r.get("equity")]
    bt = expected_metrics()
    n = len(days)
    paper_ret = eq[-1][1] / eq[0][1] - 1 if len(eq) >= 2 else None
    expected = (1 + bt["cagr"]) ** (n / 252) - 1 if n else 0.0
    peak, mdd = -1e18, 0.0
    for _, v in eq:
        peak = max(peak, v)
        mdd = min(mdd, v / peak - 1)

    trades = [t for t in _csv(LOGS / "trades.csv") if t.get("exit_date", "") >= start and t.get("pnl_usd") not in ("", None)]
    rules = []
    for k, b in books(s).items():
        if not b["trade"]:
            continue
        mine = [t for t in trades if t.get("book") == k]
        lock_pf = results_for(s, k, b).get("lock")
        pf = _pf(mine) if mine else None
        rules.append({"book": k, "name": b["name"], "trades": len(mine),
                      "win_rate": sum(float(t["pnl_usd"]) > 0 for t in mine) / len(mine) if mine else None,
                      "pf": None if pf in (None, float("inf")) else round(pf, 2), "all_wins": pf == float("inf"),
                      "pnl": round(sum(float(t["pnl_usd"]) for t in mine), 2), "lock_pf": lock_pf,
                      "ok": None if len(mine) < g["min_trades_per_rule"] else (pf is not None and pf >= 1.0)})

    def check(name, ok, value, target, progress, note=""):
        return {"name": name, "ok": ok, "value": value, "target": target, "progress": max(0.0, min(1.0, progress)), "note": note}
    enough = n >= g["min_days"]
    paper_ann = (1 + paper_ret) ** (252 / n) - 1 if paper_ret is not None and n else None
    checks = [
        check("Paper trading days", enough, f"{n} trading days", f"{g['min_days']}+", n / g["min_days"],
              f"since {start}, when the tested sizing began"),
        check(f"No missed or stopped runs (last {g['clean_days']} trading days)",
              None if len(window) < g["clean_days"] else not bad_window,
              f"{len(bad_window)} problem day(s) of {len(window)}", "0",
              (len(window) - len(bad_window)) / g["clean_days"],
              "; ".join(f"{d}: {', '.join(p)}" for d, p in list(probs.items())[-3:])),
        check("IBKR always matched the books", not mismatch if n else None, f"{len(mismatch)} mismatch alert(s)", "0",
              1.0 if not mismatch else 0.0),
        check("Enough closed trades to judge", len(trades) >= g["min_trades"], f"{len(trades)} sale(s)", f"{g['min_trades']}+",
              len(trades) / g["min_trades"]),
        check("Paper return keeps up with the backtest",
              None if not enough or paper_ann is None else paper_ann >= g["min_return_share"] * bt["cagr"],
              "–" if paper_ret is None else f"{paper_ret:+.1%} paper vs {expected:+.1%} expected",
              f"at least {g['min_return_share']:.0%} of the backtest's {bt['cagr']:.1%}/yr",
              0 if paper_ann is None or bt["cagr"] <= 0 else paper_ann / (g["min_return_share"] * bt["cagr"]),
              "judged after the minimum number of days"),
        check("Worst drop no deeper than the backtest's", None if not enough else mdd >= bt["max_drawdown"],
              f"{mdd:.1%} so far", f"not below {bt['max_drawdown']:.1%}", 1.0 if mdd >= bt["max_drawdown"] else 0.0),
        check("Every traded rule profitable on paper",
              None if any(r["ok"] is None for r in rules) else all(r["ok"] for r in rules),
              f"{sum(r['ok'] is True for r in rules)} of {len(rules)} rules", f"profit factor ≥ 1 after {g['min_trades_per_rule']} trades each",
              sum(min(1, r["trades"] / g["min_trades_per_rule"]) for r in rules) / max(1, len(rules))),
    ]
    ready = all(c["ok"] is True for c in checks)
    return {"start": start, "days": n, "ready": ready, "expected_from": bt.get("source"), "checks": checks, "rules": rules,
            "equity": eq, "expected_cagr": bt["cagr"], "paper_return": paper_ret, "expected_return": expected,
            "passed": sum(c["ok"] is True for c in checks), "total": len(checks)}
