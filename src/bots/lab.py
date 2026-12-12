"""Algo lab: builds new rule ideas from fixed building blocks, backtests one at a time and, if it clears every
quality gate, adds it to the paper bot at full size (user decision 2026-12-11). Paper only, like everything else.

  python -m src.bots.lab tick     scheduler (every tick): starts a lab run if none is running and 30 min have passed
  python -m src.bots.lab run      one lab run (detached): retire losers, then generate -> train -> lock -> add

Quality gates (all must pass)
  1. training 2022-2024 on one basket: the same fixed gates as every rule ([sleeves.gates_train]) ...
  2. ... nearby settings must also work (worst neighbour profit factor >= the neighbour gate) ...
  3. ... and a LUCK CHECK that gets stricter the more ideas the lab has tried: the t-statistic of the trades'
     average return must beat 2 + sqrt(2 ln N), N = ideas tried so far (the expected best score of N pure-noise
     rules). Without it, trying hundreds of combinations would always "find" a few that only looked good.
  4. the history test: the same rule on 2015-2021 (src/history.py, [history] gates), years no idea was chosen on.
  5. the locked test 2025+ ([sleeves.gates_lock]), run ONCE for that idea, never tuned.
Pass -> config/lab_ideas.json (the building blocks; the logic is signals.combo) + a new book [equity.lab_<id>]
         in config/auto_books.toml: 3 slots x 5%, idle cash only, lowest priority. Telegram message.
Retire -> a lab book whose paper sales reach [lab].retire_after_trades with profit factor < 1 is set to
          watch only (trade = false). Telegram message.
Files: logs/bots/lab.json (every idea tried and why it passed / failed), logs/bots/lab_job.json, lab_run.log
"""
from __future__ import annotations

import csv
import hashlib
import json
import math
import random
import re
import subprocess
import sys
from datetime import datetime

from src import notify
from src.baskets import BASKETS as REG
from src.bots.common import DONE, bots_dir, now_nl, pid_alive, read_json, spawn_detached, summary, write_json
from src.config import ROOT, add_auto_book, load_settings, path, set_auto_book_watch_only

BASKETS = {k: (REG[k].run, REG[k].label) for k, b in REG.items() if b.research}   # where the lab may add rules
ROTATION = ["nasdaq100", "eu50", "sp500", "etf"]          # normal turn order; the research queue goes first
QUEUE = lambda: bots_dir() / "research_queue.json"         # noqa: E731  (written by src/bots/retire.py)


def next_basket(n_tried: int) -> tuple[str, str | None]:
    """(basket, why): an open research-queue item first (a retired strategy needs a replacement), else the rotation."""
    open_q = [x for x in read_json(QUEUE(), []) if not x.get("done") and x["basket"] in BASKETS]
    if open_q:
        x = open_q[n_tried % len(open_q)]
        return x["basket"], f"replacing retired '{x['book']}'"
    return ROTATION[n_tried % len(ROTATION)], None


def close_queue(basket: str, rule: str) -> None:
    q = read_json(QUEUE(), [])
    for x in q:
        if x["basket"] == basket and not x.get("done"):
            x["done"], x["filled_by"] = True, rule
    write_json(QUEUE(), q)
STATE = lambda: bots_dir() / "lab.json"         # noqa: E731
JOB = lambda: bots_dir() / "lab_job.json"       # noqa: E731
IDEAS_FILE = ROOT / "config" / "lab_ideas.json"

# ------------------------------------------------------------------ building blocks
TRIGGERS = {   # trigger -> (its numeric settings with their grid, exits that make sense for it)
    "high": ({"n": [20, 50, 100, 150]}, ["below_ma"]),
    "dip": ({"drop": [0.03, 0.05, 0.08], "look": [3, 5, 10]}, ["above_ma"]),
    "rsi": ({"rsi_n": [2, 3, 5], "rsi_below": [5, 10, 20]}, ["above_ma"]),
    "rank": ({"mom_days": [63, 126, 252], "top": [0.05, 0.1, 0.2]}, ["rank_out", "below_ma"]),
    "cross": ({"fast": [20, 50], "slow": [100, 200]}, ["below_ma"]),
    "near_high": ({"near": [0.01, 0.03, 0.05]}, ["below_ma"]),
    "squeeze": ({"sq_days": [10, 20, 40]}, ["below_ma"]),
    "pullback": ({"pb_ma": [10, 20, 50]}, ["below_ma", "above_ma"]),
}
EXITS = {"below_ma": {"exit_ma": [10, 20, 50]}, "above_ma": {"exit_ma": [3, 5, 10]}, "rank_out": {"keep": [0.3, 0.4, 0.5]}}
TRENDS = [0, 100, 200]
STOPS, HOLDS = [0.08, 0.10, 0.12], {"above_ma": [10, 20], "below_ma": [30, 60, 90], "rank_out": [60, 90]}


def random_spec(rng: random.Random) -> dict:
    trig = rng.choice(list(TRIGGERS))
    grid, exits = TRIGGERS[trig]
    ex = rng.choice(exits)
    p = {"trend_ma": rng.choice(TRENDS), "trig": trig, "exit": ex}
    p.update({k: rng.choice(v) for k, v in grid.items()})
    p.update({k: rng.choice(v) for k, v in EXITS[ex].items()})
    return {"params": p, "stop": rng.choice(STOPS), "max_days": rng.choice(HOLDS[ex])}


def neighbors(p: dict) -> list[dict]:
    """One setting moved one step at a time (up to 4), exactly like the curated rules' neighbours."""
    grids = {**TRIGGERS[p["trig"]][0], **EXITS[p["exit"]], "trend_ma": TRENDS}
    out = []
    for k, g in grids.items():
        i = g.index(p[k]) if p[k] in g else None
        if i is None:
            continue
        for j in (i - 1, i + 1):
            if 0 <= j < len(g) and len(out) < 4:
                out.append({k: g[j]})
    return out


def spec_id(spec: dict, basket: str) -> str:
    return hashlib.sha1(json.dumps([spec, basket], sort_keys=True).encode()).hexdigest()[:8]


def describe(spec: dict) -> str:
    p = spec["params"]
    trend = f"above its {p['trend_ma']}-day average, " if p["trend_ma"] else ""
    trig = {"high": f"new {p.get('n')}-day high", "dip": f"fell {p.get('drop', 0):.0%} in {p.get('look')} days",
            "rsi": f"{p.get('rsi_n')}-day RSI under {p.get('rsi_below')}",
            "rank": f"{p.get('mom_days')}-day return in the top {p.get('top', 0):.0%}",
            "cross": f"{p.get('fast')}-day average crosses above the {p.get('slow')}-day",
            "near_high": f"within {p.get('near', 0):.0%} of its 1-year high",
            "squeeze": f"a quiet {p.get('sq_days')}-day range breaks to a new high",
            "pullback": f"closes back above its {p.get('pb_ma')}-day average after a dip"}[p["trig"]]
    ex = {"below_ma": f"close below the {p.get('exit_ma')}-day average", "above_ma": f"close above the {p.get('exit_ma')}-day average",
          "rank_out": f"out of the top {p.get('keep', 0):.0%} or below the 50-day"}[p["exit"]]
    return f"buy when {trend}{trig}; sell on {ex}; {spec['stop']:.0%} stop, {spec['max_days']} days max"


def luck_bar(n_tried: int) -> float:
    """t-statistic a rule must beat after n ideas were tried: the expected best of n noise rules, plus 2."""
    return 2.0 + math.sqrt(2.0 * math.log(max(n_tried, 1)))


def tstat(rets) -> float:
    n = len(rets)
    if n < 2:
        return 0.0
    m = sum(rets) / n
    sd = math.sqrt(sum((r - m) ** 2 for r in rets) / (n - 1))
    return m / sd * math.sqrt(n) if sd > 0 else 0.0


def book_block(book: str, basket: str, idea: str, spec: dict, candidates: list[str], when: str, cfg: dict) -> str:
    run, label = BASKETS[basket]
    cands = ", ".join(f'"{c}"' for c in candidates)
    return (f"\n[equity.{book}]\n"
            f'name = "Lab {idea[4:]}: {label}"\n'
            f"enabled = true\n"
            f'idea = "{idea}"\n'
            f'basket = "{basket}"\n'
            f'run = "{run}"\n'
            f"# Added automatically by the algo lab on {when}: {describe(spec)}.\n"
            f"slots = {cfg['slots']}\n"
            f"slot_weight = {cfg['slot_weight']}\n"
            f"candidates = [{cands}]\n")


def write_atomic(f, text: str) -> None:
    """Other bots read these files at any moment: never let them see a half-written one."""
    tmp = f.with_suffix(f.suffix + ".tmp")
    tmp.write_text(text, encoding="utf-8")
    tmp.replace(f)


# ------------------------------------------------------------------ one lab run
def _pf(rows) -> float:
    w = sum(r for r in rows if r > 0)
    lo = -sum(r for r in rows if r < 0)
    return w / lo if lo > 0 else float("inf")


def retire(s: dict, st: dict, log) -> None:
    lim = s["lab"]["retire_after_trades"]
    try:
        with open(path("logs", "trades.csv"), encoding="utf-8", newline="") as f:
            trades = list(csv.DictReader(f))
    except FileNotFoundError:
        return
    for k, e in s.get("equity", {}).items():
        if not k.startswith("lab_") or not e.get("trade", True):
            continue
        pnl = [float(t["pnl_usd"]) for t in trades if t.get("book") == k and t.get("pnl_usd")]
        if len(pnl) >= lim and _pf(pnl) < 1.0:
            set_auto_book_watch_only(k, f"retired by the algo lab: profit factor {_pf(pnl):.2f} after {len(pnl)} paper sales")
            q = read_json(QUEUE(), [])                       # and search a replacement for its basket
            if e.get("basket") and not any(x["basket"] == e["basket"] and not x.get("done") for x in q):
                q.append({"basket": e["basket"], "book": k, "why": "lost money on paper", "at": datetime.now().isoformat(timespec="seconds"), "done": False})
                write_json(QUEUE(), q)
            st.setdefault("retired", []).append({"book": k, "at": datetime.now().isoformat(timespec="seconds"),
                                                 "sales": len(pnl), "pf": round(_pf(pnl), 2)})
            log(f"retired {k}: profit factor {_pf(pnl):.2f} after {len(pnl)} paper sales")
            notify.send(f"🧪 Lab rule '{e['name']}' retired (watch only): profit factor {_pf(pnl):.2f} after {len(pnl)} paper sales.")


def run_once(s: dict, log) -> dict:
    import pandas as pd

    from src import signals
    from src.data import load_panel
    from src.sleeves import BASKETS as SB, basket_tickers, basket_trades, passes, stats, window
    st = read_json(STATE(), {"tried": []})
    retire(s, st, log)
    lab, w, cost = s["lab"], s["windows"], s["costs"]["cost_per_side"]
    live = [k for k, e in s.get("equity", {}).items() if k.startswith("lab_") and e.get("trade", True)]
    tried_ids = {t["id"] for t in st["tried"]}
    rng = random.Random()
    basket, reason = next_basket(len(st["tried"]))
    for _ in range(200):
        spec = random_spec(rng)
        sid = spec_id(spec, basket)
        if sid not in tried_ids:
            break
    else:
        log("every combination tried on this basket")
        return st
    n_tried = len(st["tried"]) + 1
    name = f"lab_{sid}"
    rec = {"id": sid, "basket": basket, "spec": spec, "describe": describe(spec), "at": now_nl(s).isoformat(timespec="seconds"),
           "n": n_tried, "verdict": "failed training", "why_basket": reason}
    tks = basket_tickers(s, basket)
    panel = load_panel(tks, how="outer", folder=SB[basket][2])
    nb = neighbors(spec["params"])
    signals.IDEAS[name] = (signals.combo, spec["params"], nb, spec["stop"], spec["max_days"])   # in memory only
    try:
        t = window(basket_trades(panel, name, tks, {}, cost, guard=True), w["train_start"], w["train_end"])
        tr = stats(t)
        nbs = [stats(window(basket_trades(panel, name, tks, o, cost, guard=False), w["train_start"], w["train_end"]))
               for o in nb]
        nb_pf = min((x["profit_factor"] for x in nbs), default=float("nan"))
        ts, bar = tstat(t.ret.tolist()), luck_bar(n_tried)
        g = s["sleeves"]["gates_train"]
        rec["train"] = {"trades": int(tr["trades"]), "avg_trade": round(float(tr["avg_trade"]), 4) if tr["trades"] else None,
                        "pf": round(float(tr["profit_factor"]), 2) if tr["trades"] else None,
                        "worst_neighbor_pf": round(float(nb_pf), 2) if nb_pf == nb_pf else None,
                        "tstat": round(ts, 2), "luck_bar": round(bar, 2)}
        ok = passes(tr, g) and nb_pf >= g["neighbor_min_profit_factor"]
        if ok and ts < bar:
            rec["verdict"] = "failed the luck check"
        hist_ok = True
        if ok and ts >= bar:                      # history test: 2015-2021, years no idea was chosen on
            from src.history import judge, rule_trades
            try:
                ht, _ = rule_trades(s, name, basket)
                h = judge(s, ht)
                rec["history"] = {k: h[k] for k in ("trades", "pf", "avg_trade", "good_years", "pass", "why")}
                hist_ok = h["pass"]
                if not hist_ok:
                    rec["verdict"] = "failed the history test (2015-2021)"
            except FileNotFoundError:
                rec["history"] = {"pass": None, "why": "no long history for this basket yet"}
        if ok and ts >= bar and hist_ok:
            lt = window(basket_trades(panel, name, tks, {}, cost, guard=True), w["lock_start"], None)
            ls = stats(lt)
            lock_ok = passes(ls, s["sleeves"]["gates_lock"])
            rec["lock"] = {"trades": int(ls["trades"]), "pf": round(float(ls["profit_factor"]), 2) if ls["trades"] else None,
                           "avg_trade": round(float(ls["avg_trade"]), 4) if ls["trades"] else None, "pass": bool(lock_ok)}
            path("results", "lock", f"lab_{sid}.json").write_text(json.dumps({"run_at": rec["at"], "basket": basket,
                                                                              "spec": spec, "lock": rec["lock"]}, indent=1))
            if not lock_ok:
                rec["verdict"] = "failed locked test"
            elif len(live) >= lab["max_live"]:
                rec["verdict"] = "passed, but the lab already runs its maximum number of rules"
            else:
                ideas = json.loads(IDEAS_FILE.read_text(encoding="utf-8")) if IDEAS_FILE.exists() else {}
                ideas[name] = {"params": spec["params"], "neighbors": nb, "stop": spec["stop"], "max_days": spec["max_days"],
                               "basket": basket, "added": rec["at"], "describe": describe(spec)}
                write_atomic(IDEAS_FILE, json.dumps(ideas, indent=1))
                add_auto_book(name, book_block(name, basket, name, spec, tks, rec["at"][:10], lab))
                rec["verdict"] = "added to the bot"
                close_queue(basket, name)
                notify.send(f"🧪 New rule added by the algo lab ({BASKETS[basket][1]}): {describe(spec)}.\n"
                            f"Training PF {rec['train']['pf']} (luck check t={ts:.1f} > {bar:.1f}), locked test PF "
                            f"{rec['lock']['pf']} over {rec['lock']['trades']} trades. Trades on paper as book '{name}' "
                            f"({lab['slots']} x {lab['slot_weight']:.0%}).")
    except Exception as e:  # noqa: BLE001  (a broken combination never stops the lab)
        rec["verdict"] = f"error: {type(e).__name__}: {str(e)[:120]}"
    finally:
        signals.IDEAS.pop(name, None) if rec["verdict"] != "added to the bot" else None
    st["tried"].append(rec)
    log(f"#{n_tried} {BASKETS[basket][1]}: {describe(spec)} -> {rec['verdict']}")
    return st


# ------------------------------------------------------------------ scheduler hook
def _alive(pid: int) -> bool:
    return pid_alive(pid)


def tick(s: dict) -> str:
    job = read_json(JOB())
    if job and _alive(job["pid"]):
        return f"lab run busy since {job['started'][11:16]}"
    last = (job or {}).get("started")
    if last and (datetime.now() - datetime.fromisoformat(last)).total_seconds() < s["lab"]["every_minutes"] * 60:
        return f"next lab run after {s['lab']['every_minutes']} min (last {last[11:16]})"
    py = sys.executable.replace("pythonw.exe", "python.exe")
    with open(bots_dir() / "lab_run.log", "a", encoding="utf-8") as out:
        out.write(f"--- {datetime.now():%Y-%m-%d %H:%M:%S} lab run started\n")
        out.flush()
        p = spawn_detached([py, "-W", "ignore", "-u", "-m", "src.bots.lab", "run"], ROOT, out)
    write_json(JOB(), {"pid": p.pid, "started": datetime.now().isoformat(timespec="seconds")})
    return "started a lab run"


def main() -> int:
    mode = sys.argv[1] if len(sys.argv) > 1 else "tick"
    s = load_settings()
    if not s.get("lab", {}).get("enabled", False):
        summary("algo lab is switched off ([lab].enabled)")
        return DONE
    if mode == "tick":
        summary(tick(s))
        return DONE
    msgs: list[str] = []
    st = run_once(s, msgs.append)
    write_json(STATE(), st)
    print("\n".join(msgs), flush=True)
    summary("; ".join(msgs) or "nothing done")
    return DONE


if __name__ == "__main__":
    sys.exit(main())
