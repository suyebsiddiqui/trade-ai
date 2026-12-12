r"""Bot dashboard: http://127.0.0.1:8766 (this PC only, read-only).

  & "$env:USERPROFILE\.venvs\trading-new\Scripts\python.exe" dashboard/app.py

Serves exactly four things: the page, /api/status (JSON built from logs/ and results/), /api/chart?t=TICKER
(daily bars of a ticker the bot knows + its buys and sells, see charts.py) and the backtest charts in
reports/*.png. Never serves .env, config or any file by name.
"""
from __future__ import annotations

import csv
import json
import re
import socket
import subprocess
import sys
import time
from datetime import datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit
from zoneinfo import ZoneInfo

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from src import notify  # noqa: E402  (only asks "is Telegram set up?", never reads values out)
from src.bots.registry import BOTS, window  # noqa: E402
from src.config import load_settings  # noqa: E402
import charts  # noqa: E402  (dashboard/charts.py: price-chart data)

PAGE = Path(__file__).with_name("bot.html")
LOGS = ROOT / "logs"
TASK = "Trading-new bot tick"
_cache: dict = {}


def cached(key: str, ttl: float, fn):
    hit = _cache.get(key)
    if hit and time.time() - hit[0] < ttl:
        return hit[1]
    val = fn()
    _cache[key] = (time.time(), val)
    return val


def scheduler() -> dict:
    ps = (f"$t=Get-ScheduledTask -TaskName '{TASK}' -ErrorAction SilentlyContinue; if($t){{$i=$t|Get-ScheduledTaskInfo;"
          f"[pscustomobject]@{{state=[string]$t.State;last=$i.LastRunTime.ToString('s');next=$i.NextRunTime.ToString('s')}}"
          f"|ConvertTo-Json}}")
    try:
        out = subprocess.run(["powershell", "-NoProfile", "-Command", ps], capture_output=True, text=True, timeout=15,
                             creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0)).stdout.strip()
        return json.loads(out) if out else {"state": "Not registered"}
    except Exception:  # noqa: BLE001
        return {"state": "Unknown"}


def gateway_up() -> bool:
    for port in (4002, 7497):          # IB Gateway paper / TWS paper
        with socket.socket() as s:
            s.settimeout(0.3)
            if s.connect_ex(("127.0.0.1", port)) == 0:
                return True
    return False


def last_prices(tickers) -> dict:
    out = {}
    for t in tickers:
        for folder in ("live", "raw"):
            f = ROOT / "data" / folder / f"{t}.csv"
            if f.exists():
                rows = f.read_text().strip().splitlines()
                last = rows[-1].split(",")
                out[t] = {"date": last[0][:10], "close": float(last[4])}
                break
    return out


def backtest_curve() -> dict:
    """Expected path from the account backtest, for comparison with paper. Computed once."""
    from src.account import simulate
    from src.data import load_panel
    s = load_settings()
    keys = list(dict.fromkeys([s["core"]["risk_asset"], s["core"]["safe_asset"], "CSPX", *s["sleeves"]["candidates"]]))
    r = simulate(load_panel(keys, how="outer"), s, s["windows"]["lock_start"], None)
    m = r.metrics
    return {"points": [[d.strftime("%Y-%m-%d"), round(v, 4)] for d, v in r.equity.items()],
            "metrics": {k: m[k] for k in ("cagr", "max_drawdown", "return_per_drawdown", "sleeve_trades")}}


def eur_per_usd() -> float | None:
    """EUR value of 1 USD, for showing the book in euros (display only, never used for trading)."""
    try:
        import yfinance as yf
        return 1.0 / float(yf.Ticker("EURUSD=X").fast_info.last_price)
    except Exception:  # noqa: BLE001
        return None


def market(s: dict, now: datetime) -> dict:
    b = s["bot"]
    hm = now.strftime("%H:%M")
    weekday = now.weekday() < 5
    is_open = weekday and b["market_open"] <= hm < b["market_close"]
    if is_open:
        nxt = f"closes {b['market_close']}"
    elif weekday and hm < b["market_open"]:
        nxt = f"opens {b['market_open']} today"
    else:
        nxt = f"opens {'Monday' if now.weekday() >= 4 else 'tomorrow'} {b['market_open']}"
    us_open = weekday and "15:30" <= hm < "22:00"        # regular US session in NL time (most of the year)
    return {"open": is_open, "hours": f"{b['market_open']}–{b['market_close']}", "next": nxt,
            "morning": b["morning_after"], "evening": b["evening_after"],
            "us_open": us_open, "us_hours": "15:30–22:00", "afternoon": b.get("afternoon_after"),
            "us_evening": b.get("us_evening_after")}


def tail(path: Path, n: int) -> list[str]:
    return path.read_text(encoding="utf-8").splitlines()[-n:] if path.exists() else []


def order_log(real_runs: list[dict], n: int = 12) -> list[dict]:
    """Every order the bot sent and every fill it recorded, newest first (from logs/runs.jsonl)."""
    out = []
    for r in real_runs:
        for o in r.get("orders") or []:
            out.append({"at": r["at"], "kind": "sent", "text": o, "run": r["cmd"]})
        for f in r.get("fills") or []:
            out.append({"at": r["at"], "kind": "alert" if f.startswith(("ALERT", "STOP")) else "fill", "text": f, "run": r["cmd"]})
    seen, uniq = set(), []
    for e in out:                       # the same order line logged by a retried run counts once
        if (e["kind"], e["text"]) not in seen:
            seen.add((e["kind"], e["text"]))
            uniq.append(e)
    return uniq[::-1][:n]


def read(name: str, default=None):
    try:
        return json.loads((LOGS / name).read_text(encoding="utf-8"))
    except (FileNotFoundError, json.JSONDecodeError):
        return default


def bots(s: dict, today: str) -> list[dict]:
    st = read("bots/state.json", {})
    out = []
    for b in BOTS:
        e = st.get(b.name, {})
        after, until = window(s, b)
        code = e.get("last_code")
        result = ("never ran" if not e else "done" if code == 0 else "stopped itself" if code == 2
                  else "waiting (data not in yet)" if code == 3 else f"FAILED (exit {code})")
        out.append({"name": b.name, "title": b.title, "what": b.what, "when": f"{after}–{until}",
                    "repeat": b.repeat, "needs": list(b.needs), "last": e.get("last_start"), "secs": e.get("secs"),
                    "summary": e.get("summary", ""), "result": result, "ok": code in (None, 0, 2, 3),
                    "today": e.get("date") == today and e.get("done", False)})
    return out


def rules(s: dict) -> list[str]:
    r, b = s["risk"], s["bot"]
    return [
        f"Paper account only: the bot refuses to start unless broker.mode = paper and the IBKR account id starts with DU.",
        f"No single buy above {r.get('max_order_weight', 1):.0%} of the bot's money (backstop against a runaway order; sizing as tested since 11 Dec); a share that costs more is skipped.",
        f"Never more than {b['max_gross']:.0%} of the bot's money invested: no borrowing. Stocks only use idle cash.",
        f"If the account falls {r['max_daily_loss_no_new_sleeves']:.0%} in a day: no new sleeve trades that night. "
        f"At {r['max_daily_loss_pause']:.0%}: the PAUSE file is created (only core and exits keep running).",
        f"Every order is a limit order at most {b['limit_collar']:.1%} from the last price, so a wild opening price can't fill it.",
        "Before trading, IBKR's positions must equal the bot's books exactly; any difference stops the trader.",
        "Never trades on old prices: no bar for today = no trading tonight.",
        "Every sleeve buy is sent together with its stop-loss (a bracket): live the moment the buy fills, moved to "
        "10% (EU stocks 8%) under the actual fill price by the guard. The core has no stop: its exit is the trend switch.",
        "Signals use the day's close; orders fill at the next open (the same as the backtest).",
    ]


from src.baskets import BASKETS as _REG, LEGACY_BOOKS as _LEGACY  # noqa: E402  (one basket registry)
BASKET_SFX = {**{k: b.sfx for k, b in _REG.items()}, **{bk: _REG[b].sfx for bk, b in _LEGACY.items()}}
RES = ROOT / "results"


def _csv(p: Path, n: int | None = None) -> list[dict]:
    if not p.exists():
        return []
    with open(p, encoding="utf-8", newline="") as f:
        rows = list(csv.DictReader(f))
    return rows[-n:] if n else rows


def _lock(sfx: str, idea: str) -> dict | None:
    """The locked-test line of one idea from results/lock/sleeves<sfx>.json (header + that idea's row)."""
    p = RES / "lock" / f"sleeves{sfx}.json"
    if not p.exists():
        return None
    j = json.loads(p.read_text(encoding="utf-8"))
    lines = j.get("table", "").splitlines()
    mine = [ln for ln in lines[1:] if ln.split() and ln.split()[0] == idea]
    if not mine:
        return {"run_at": j.get("run_at"), "tested": False}
    return {"run_at": j.get("run_at"), "tested": True, "header": lines[0], "row": mine[0],
            "passed": idea in j.get("passed", [])}


def strategies(s: dict, state: dict | None) -> list[dict]:
    """Every rule the bot trades or watches, plus the US research candidates: the rule in words, its settings,
    training + locked-test results (from results/), the backtest's own trades and the bot's real trades."""
    import inspect

    from src import signals
    from src.decide import books
    live = _csv(LOGS / "trades.csv")
    held = (state or {}).get("sleeves", [])
    hf = RES / "history" / "summary.json"          # src/history.py: 2015-2021 test, year by year
    hist = {r["book"]: r for r in json.loads(hf.read_text(encoding="utf-8"))["rows"]} if hf.exists() else {}
    out = []

    c = s["core"]
    core_lock = RES / "lock" / f"core_trend_MA{c['ma_days']}.json"
    out.append({"id": "core", "name": "Core trend switch", "book": "core", "status": "traded",
                "rule": f"Hold {c['risk_asset']} while it closes above its {c['ma_days']}-day average, otherwise hold "
                        f"{c['safe_asset']}. Checked every evening; switches fill at the next open.",
                "settings": {"risk asset": c["risk_asset"], "safe asset": c["safe_asset"], "average": f"{c['ma_days']} days",
                             "weight": f"{c['weight']:.0%} of the book", "neighbours tested": ", ".join(map(str, c["neighbors"]))},
                "train": _csv(RES / "core_train.csv"),
                "lock": json.loads(core_lock.read_text(encoding="utf-8")) if core_lock.exists() else None,
                "bt_trades": [], "history": hist.get("core"), "live": [t for t in live if t.get("book") == "core"],
                "open": [{"ticker": state["core"]["ticker"], "shares": state["core"]["shares"],
                          "entry_date": state["core"].get("entry_date"), "entry_px": state["core"].get("entry_px")}]
                        if state and state["core"].get("ticker") else []})

    def card(book: str, idea: str, name: str, status: str, cfg: dict | None):
        fn, central, neigh, stop, max_days = signals.IDEAS[idea]
        sfx = BASKET_SFX.get((cfg or {}).get("basket") or book, "")
        doc =" ".join((inspect.getdoc(fn) or "").split())
        lock = _lock(sfx, idea)
        train = [r for r in _csv(RES / f"sleeves{sfx}_train.csv") if r.get("idea", idea) == idea]
        st = status
        if status == "research":
            surv_f = RES / f"sleeves{sfx}_survivors.json"
            surv = json.loads(surv_f.read_text()) if surv_f.exists() else []
            st = ("passed locked test" if lock and lock.get("passed") else "failed locked test" if lock and lock.get("tested")
                  else "passed training, locked test next" if idea in surv else "failed training" if train else "not tested yet")
        settings = {**{k: v for k, v in central.items()}, "stop-loss": f"{stop:.0%}", "max days held": max_days,
                    "neighbours tested": "; ".join(", ".join(f"{k}={v}" for k, v in n.items()) for n in neigh)}
        if cfg:
            settings.update({"slots": cfg["slots"], "per slot": f"{cfg['slot_weight']:.0%} of the book",
                             "basket": f"{len(cfg['candidates'])} tickers"})
        out.append({"id": f"{book}:{idea}", "name": name, "book": book, "idea": idea, "status": st, "rule": doc,
                    "settings": settings, "train": train, "lock": lock,
                    "bt_trades": _csv(RES / "lock" / f"sleeve{sfx}_{idea}_trades.csv", 300),
                    "history": hist.get(book) if cfg else None,
                    "live": [t for t in live if t.get("book") == book] if cfg else [],
                    "open": [t for t in held if t.get("book", "sleeve") == book] if cfg else []})

    for k, b in books(s).items():
        card(k, b["idea"], b["name"], "traded" if b["trade"] else "watch only", b)
    traded = {(BASKET_SFX.get(b.get("basket") or k, ""), b["idea"]) for k, b in books(s).items() if b["trade"]}
    for book, label in (("us", "Nasdaq-100"), ("sp500", "S&P 500"), ("eu50", "EU large caps")):   # research (not traded)
        for idea in (("rsi2", "rs_leader") if book != "eu50" else tuple(signals.SLEEVE_IDEAS)):
            if idea in signals.SLEEVE_IDEAS and (BASKET_SFX[book], idea) not in traded:
                card(book, idea, f"{label}: {idea.replace('_', ' ')} (research)", "research", None)
    return out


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
    bt = cached("bt", 3600, backtest_curve)["metrics"]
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
        lock = _lock(BASKET_SFX.get(b.get("basket") or k, ""), b["idea"]) or {}
        lock_pf = None
        if lock.get("row"):
            head, row = lock["header"].split(), lock["row"].split()
            if len(head) == len(row) and "profit_factor" in head:
                lock_pf = row[head.index("profit_factor")]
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
    return {"start": start, "days": n, "ready": ready, "checks": checks, "rules": rules,
            "equity": eq, "expected_cagr": bt["cagr"], "paper_return": paper_ret, "expected_return": expected,
            "passed": sum(c["ok"] is True for c in checks), "total": len(checks)}


def latest_review() -> dict | None:
    """The newest evening review (src/bots/review.py writes reports/review/<day>.md)."""
    files = sorted((ROOT / "reports" / "review").glob("*.md"))
    if not files:
        return None
    return {"day": files[-1].stem, "text": files[-1].read_text(encoding="utf-8")}


def status() -> dict:
    s = load_settings()
    tz = ZoneInfo(s["bot"]["timezone"])
    now = datetime.now(tz)
    state = json.loads((LOGS / "state.json").read_text()) if (LOGS / "state.json").exists() else None
    runs = [json.loads(l) for l in tail(LOGS / "runs.jsonl", 400)]
    real = [r for r in runs if not r.get("dry_run")]
    held = set()
    if state:
        held |= {state["core"]["ticker"]} - {""}
        held |= {t["ticker"] for t in state["sleeves"]}
        held |= {p["ticker"] for p in state["pending"]}
    px = last_prices(held | {s["core"]["risk_asset"], s["core"]["safe_asset"]})

    eur = cached("fx", 3600, eur_per_usd)
    usd_per = {"USD": 1.0, "EUR": 1 / eur if eur else None}
    names = {"core": "Core", "sleeve": "ETF sleeve", **{k: v.get("name", k) for k, v in s.get("equity", {}).items()}}
    positions, value = [], None
    if state:
        value = state["cash"]
        c = state["core"]
        if c["ticker"]:
            p = px[c["ticker"]]["close"]
            value += c["shares"] * p
            e = c.get("entry_px")
            positions.append({"book": "core", "book_name": names["core"], "currency": "USD", "ticker": c["ticker"], "shares": c["shares"], "price": p,
                              "value": c["shares"] * p, "entry": e, "pnl": p / e - 1 if e else None,
                              "pnl_usd": c["shares"] * (p - e) if e else None, "stop": None,
                              "since": c.get("entry_date"), "price_date": px[c["ticker"]].get("date")})
        for t in state["sleeves"]:
            p = px[t["ticker"]]["close"]
            cur = s["universe"][t["ticker"]]["ibkr"]["currency"]
            r = usd_per.get(cur) or 1.0
            value += t["shares"] * p * r
            b = t.get("book", "sleeve")
            positions.append({"book": b, "book_name": names.get(b, b), "currency": cur, "ticker": t["ticker"],
                              "shares": t["shares"], "price": p,
                              "value": t["shares"] * p * r, "entry": t["entry_px"], "pnl": p / t["entry_px"] - 1,
                              "pnl_usd": t["shares"] * (p - t["entry_px"]) * r,
                              "stop": t["stop_px"], "since": t["entry_date"], "price_date": px[t["ticker"]].get("date")})

    trades = []
    if (LOGS / "trades.csv").exists():
        with open(LOGS / "trades.csv", encoding="utf-8") as f:
            trades = list(csv.DictReader(f))[-50:]

    def brief(r):
        if r["cmd"] in ("evening", "us-evening", "now", "trim-core"):
            what = f"STOPPED: {r['stopped']}" if r.get("stopped") else \
                f"{len(r.get('orders', []))} order(s) sent" + (f", core → {r.get('core_target') or 'cash'}" if r["cmd"] in ("evening", "now") else "")
        else:
            what = f"{len(r.get('fills', []))} fill message(s), {len(r.get('stops', []))} stop(s) placed"
        return {"at": r["at"], "cmd": r["cmd"], "dry_run": r.get("dry_run", False), "what": what,
                "ok": not r.get("stopped"), "orders": r.get("orders", []), "notes": r.get("notes", [])}

    return {
        "now": now.isoformat(timespec="seconds"),
        "market": market(s, now),
        "eur_per_usd": eur,
        "watchlist": json.loads((LOGS / "watchlist.json").read_text()) if (LOGS / "watchlist.json").exists() else {},
        "start_cash": s["project"]["starting_cash"],
        "settings": {"core_weight": s["core"]["weight"], "slots": round(s["sleeves"]["total_weight"] / s["sleeves"]["slot_weight"]),
                     "us_evening_after": s["bot"].get("us_evening_after"), "afternoon_after": s["bot"].get("afternoon_after"),
                     "evening_after": s["bot"]["evening_after"], "morning_after": s["bot"]["morning_after"]},
        "health": {"scheduler": cached("sched", 60, scheduler), "gateway": gateway_up(),
                   "telegram": cached("tg", 60, notify.enabled), "paused": (ROOT / "PAUSE").exists(),
                   "pause_reason": (ROOT / "PAUSE").read_text().strip() if (ROOT / "PAUSE").exists() else "",
                   "last_evening": next((r["at"] for r in reversed(real) if r["cmd"] == "evening"), None),
                   "last_morning": next((r["at"] for r in reversed(real) if r["cmd"] == "morning"), None)},
        "state": state, "value": value, "positions": positions,
        "pending": state["pending"] if state else [],
        "order_log": order_log(real),
        "bots": bots(s, now.strftime("%Y-%m-%d")),
        "health_checks": read("health.json", {}),
        "plans": {k: read(f"plan_{k}.json") for k in ("evening", "us_evening")},
        "radar": read("radar_us.json", {}),
        "data_status": read("data_status.json", {}),
        "rules": rules(s),
        "chart_groups": charts.groups(s, state),
        "equity": [[r["day"], r["equity"]] for r in real if r["cmd"] == "evening" and r.get("equity")],
        "runs": [brief(r) for r in runs[-15:]][::-1],
        "alerts": tail(LOGS / "alerts.log", 15)[::-1],
        "review": latest_review(),
        "proposals": read("bots/proposals.json", []),
        "running": read("bots/running.json"),
        "scout": read("bots/scout_ops.json", {}),
        "bot_history": [json.loads(l) for l in tail(LOGS / "bots" / "history.jsonl", 60)][::-1],
        "trades": trades[::-1],
        "backtest": cached("bt", 3600, backtest_curve),
        "readiness": readiness(s, [json.loads(l) for l in tail(LOGS / "runs.jsonl", 3000)], now),
        "core_signal": {"risk": s["core"]["risk_asset"], "safe": s["core"]["safe_asset"],
                        "prices": px},
    }


class Handler(BaseHTTPRequestHandler):
    def _send(self, code: int, body: bytes, ctype: str):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):  # noqa: N802
        p = urlsplit(self.path).path
        if p == "/":
            return self._send(200, PAGE.read_bytes(), "text/html; charset=utf-8")
        if p == "/api/status":
            try:
                return self._send(200, json.dumps(status(), default=str).encode(), "application/json")
            except Exception as e:  # noqa: BLE001
                return self._send(500, json.dumps({"error": f"{type(e).__name__}: {e}"}).encode(), "application/json")
        if p == "/api/live":                       # cheap, polled every few seconds by the Live tab
            s = load_settings()
            now = datetime.now(ZoneInfo(s["bot"]["timezone"]))
            body = {"now": now.isoformat(timespec="seconds"), "running": read("bots/running.json"),
                    "bots": bots(s, now.strftime("%Y-%m-%d")),
                    "history": [json.loads(l) for l in tail(LOGS / "bots" / "history.jsonl", 25)][::-1],
                    "heart": read("bots/live.json", {})}
            return self._send(200, json.dumps(body, default=str).encode(), "application/json")
        if p == "/api/strategies":
            try:
                st = json.loads((LOGS / "state.json").read_text()) if (LOGS / "state.json").exists() else None
                return self._send(200, json.dumps(strategies(load_settings(), st), default=str).encode(), "application/json")
            except Exception as e:  # noqa: BLE001
                return self._send(500, json.dumps({"error": f"{type(e).__name__}: {e}"}).encode(), "application/json")
        if p == "/api/chart":
            t = parse_qs(urlsplit(self.path).query).get("t", [""])[0]
            try:
                st = json.loads((LOGS / "state.json").read_text()) if (LOGS / "state.json").exists() else None
                return self._send(200, json.dumps(charts.chart(load_settings(), t, st)).encode(), "application/json")
            except KeyError as e:
                return self._send(404, json.dumps({"error": str(e).strip("'\"")}).encode(), "application/json")
            except Exception as e:  # noqa: BLE001
                return self._send(500, json.dumps({"error": f"{type(e).__name__}: {e}"}).encode(), "application/json")
        m = re.fullmatch(r"/reports/([A-Za-z0-9_\-]+\.png)", p)
        if m and (ROOT / "reports" / m.group(1)).exists():
            return self._send(200, (ROOT / "reports" / m.group(1)).read_bytes(), "image/png")
        self._send(404, b"not found", "text/plain")

    def do_POST(self):  # noqa: N802
        """The only write: approve / reject a scout proposal. Needs the dashboard's own header, so another web page
        can't send it (a custom header forces a CORS preflight, which this server never answers)."""
        if urlsplit(self.path).path != "/api/proposal" or self.headers.get("X-Bot-Dashboard") != "1":
            return self._send(403, b'{"error": "forbidden"}', "application/json")
        try:
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0)) or 0) or b"{}")
            pid, action = str(body.get("id", "")), body.get("action")
            if action not in ("approve", "reject"):
                raise ValueError("action must be approve or reject")
            f = LOGS / "bots" / "proposals.json"
            props = json.loads(f.read_text(encoding="utf-8")) if f.exists() else []
            p = next((x for x in props if x["id"] == pid), None)
            if not p or p["status"] != "proposed":
                raise ValueError("no open proposal with that id")
            p["status"] = "approved" if action == "approve" else "rejected"
            p["history"].append(datetime.now().strftime("%d %b %H:%M") + (" you approved it: its locked test runs on the next tick"
                                                                          if action == "approve" else " you rejected it"))
            tmp = f.with_suffix(".tmp"); tmp.write_text(json.dumps(props, indent=1), encoding="utf-8"); tmp.replace(f)
            return self._send(200, json.dumps(p).encode(), "application/json")
        except Exception as e:  # noqa: BLE001
            return self._send(400, json.dumps({"error": str(e)}).encode(), "application/json")

    def log_message(self, *a):
        pass


def main():
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8766
    srv = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    print(f"Bot dashboard: http://127.0.0.1:{port}   (Ctrl+C to stop)", flush=True)
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
