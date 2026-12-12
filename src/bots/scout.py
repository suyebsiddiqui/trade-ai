"""Scout bot: looks for improvements. It fixes only safe, operational things by itself; anything that changes what
the bot trades waits for your approval on the dashboard (Strategies tab -> Proposals).

  python -m src.bots.scout ops        every scheduler tick (15 min in market hours): safe fixes + collect results
  python -m src.bots.scout research   once a night: train untested (rule idea x basket) pairs, propose survivors

What it may do on its own (ops)
  * remove lock files left by a crashed bot (older than 1 hour)
  * trim log files that grew past 5 MB (keeps the newest lines)
  * collect the result of a finished research / locked-test job and act on it (below)

What needs your Approve (research -> proposal -> lock -> apply)
  1. research: every rule idea in src/signals.py SLEEVE_IDEAS that was never trained on a basket is trained on
     2022-2024 only (src/sleeves.py, the same fixed gates). It never tunes settings and never invents rules:
     new ideas are written into signals.py by a person, with their settings fixed before the first test.
  2. a survivor that no book trades yet becomes a PROPOSAL (Telegram + dashboard).
  3. Approve -> its locked test runs ONCE (2025+). Fail -> dropped for good (rule 6). Pass -> a new paper book
     is appended to config/auto_books.toml: 3 slots of 5%, only idle cash, lowest priority. Reject -> dropped.
Heavy jobs run detached (one at a time), so the 25-minute scheduler limit never cuts them off.

Files: logs/bots/proposals.json (proposals and their history), logs/bots/scout_job.json (the running job),
       logs/bots/scout_<kind>_<basket>.log (job output), logs/bots/scout_ops.json (last safe fixes).
"""
from __future__ import annotations

import ast
import csv
import subprocess
import sys
from datetime import datetime

from src import notify
from src.baskets import BASKETS as REG, basket_of
from src.bots.common import DONE, bots_dir, now_nl, pid_alive, read_json, spawn_detached, summary, write_json
from src.config import ROOT, add_auto_book, load_settings, path

BASKETS = {k: (b.sfx, b.run, b.label) for k, b in REG.items() if b.research}   # basket -> (suffix, run, label)
NEW_SLOTS, NEW_WEIGHT = 3, 0.05
LOG_MAX = 5_000_000
PROPS = lambda: bots_dir() / "proposals.json"      # noqa: E731
JOB = lambda: bots_dir() / "scout_job.json"         # noqa: E731


# ------------------------------------------------------------------ pure helpers (tested)
def trained_ideas(train_csv) -> set[str]:
    try:
        with open(train_csv, encoding="utf-8", newline="") as f:
            return {r["idea"] for r in csv.DictReader(f) if r.get("idea")}
    except FileNotFoundError:
        return set()


def untested(ideas: list[str], baskets: dict, results_dir) -> list[tuple[str, list[str]]]:
    """[(basket, ideas never trained on it)], in basket order."""
    out = []
    for b, (sfx, _, _) in baskets.items():
        miss = [i for i in ideas if i not in trained_ideas(results_dir / f"sleeves{sfx}_train.csv")]
        if miss:
            out.append((b, miss))
    return out


def parse_training(text: str) -> tuple[list[str], dict[str, dict]]:
    """(survivors, {idea: {trades, avg_trade, profit_factor, worst_neighbor_pf, pass}}) from `sleeves --brief`."""
    surv, rows, head = [], {}, None
    for ln in text.splitlines():
        if ln.startswith("Survivors:"):
            surv = ast.literal_eval(ln.split(":", 1)[1].split("(")[0].strip())
        parts = ln.split()
        if parts[:1] == ["idea"]:
            head = parts
        elif head and len(parts) >= 6 and parts[5] in ("True", "False"):
            rows[parts[0]] = {"trades": parts[1], "avg_trade": parts[2], "profit_factor": parts[3],
                              "worst_neighbor_pf": parts[4], "pass": parts[5] == "True"}
    return surv, rows


def parse_lock(text: str, idea: str) -> dict | None:
    """The locked-test row of one idea from `sleeves --lock --brief`: {'pass': bool, 'row': str} or None."""
    for ln in text.splitlines():
        p = ln.split()
        if p[:1] == [idea] and p[-1] in ("True", "False"):
            return {"pass": p[-1] == "True", "row": " ".join(p)}
    return None


def book_block(book: str, basket: str, idea: str, label: str, run: str, candidates: list[str], when: str) -> str:
    cands = ", ".join(f'"{c}"' for c in candidates)
    return (f"\n[equity.{book}]\n"
            f'name = "{label} {idea.replace("_", " ")} (scout, approved {when})"\n'
            f"enabled = true\n"
            f'idea = "{idea}"\n'
            f'basket = "{basket}"\n'
            f'run = "{run}"\n'
            f"# Added by the scout after you approved it and its locked test passed. Only idle cash, lowest priority.\n"
            f"slots = {NEW_SLOTS}\n"
            f"slot_weight = {NEW_WEIGHT}\n"
            f"candidates = [{cands}]\n")


# ------------------------------------------------------------------ jobs (detached, one at a time)
def _py() -> str:
    return sys.executable.replace("pythonw.exe", "python.exe")


def start_job(kind: str, basket: str, args: list[str], meta: dict, module: str = "src.sleeves") -> None:
    log = bots_dir() / f"scout_{kind}_{basket}.log"
    base = ["--basket", basket, "--brief"] if module == "src.sleeves" else ["--basket", basket]
    with open(log, "w", encoding="utf-8") as out:
        p = spawn_detached([_py(), "-W", "ignore", "-u", "-m", module, *base, *args], ROOT, out)
    write_json(JOB(), {"kind": kind, "basket": basket, "pid": p.pid, "log": str(log),
                       "started": datetime.now().isoformat(timespec="seconds"), **meta})


def _alive(pid: int) -> bool:
    return pid_alive(pid)


def collect(s: dict, props: list[dict], log) -> None:
    """If the running job finished, act on its output."""
    job = read_json(JOB())
    if not job or _alive(job["pid"]):
        return
    JOB().unlink(missing_ok=True)
    text = open(job["log"], encoding="utf-8", errors="replace").read() if job.get("log") else ""
    basket, label = job["basket"], BASKETS[job["basket"]][2]
    if job["kind"] == "train":
        surv, rows = parse_training(text)
        if not rows:
            log(f"training on {label} ended without results (see {job['log']})")
            return
        from src.decide import books
        traded = {(basket_of(k, b), b["idea"]) for k, b in books(s).items() if b["trade"]}
        known = {p["id"] for p in props}
        for idea in job.get("ideas", []):
            r = rows.get(idea)
            if not r:
                continue
            log(f"trained {idea} on {label}: PF {r['profit_factor']} (worst neighbour {r['worst_neighbor_pf']}), "
                f"{r['trades']} trades -> {'PASSED' if r['pass'] else 'failed'}")
            pid = f"{basket}:{idea}"
            if idea in surv and (basket, idea) not in traded and pid not in known:
                props.append({"id": pid, "basket": basket, "idea": idea, "label": label, "status": "proposed",
                              "created": now_nl(s).isoformat(timespec="seconds"), "train": r,
                              "history": [f"{now_nl(s):%d %b %H:%M} passed training (2022-24)"]})
                notify.send(f"🔭 Scout proposal: trade '{idea}' on {label}.\nTraining 2022-24: profit factor "
                            f"{r['profit_factor']} (worst neighbour {r['worst_neighbor_pf']}), {r['trades']} trades, "
                            f"avg {r['avg_trade']}.\nApprove or reject it on the dashboard (Strategies tab). "
                            "Approve runs its one-time locked test first.")
    elif job["kind"] == "lock":
        p = next((x for x in props if x["id"] == job["proposal"]), None)
        if not p:
            return
        stamp = f"{now_nl(s):%d %b %H:%M}"
        hist = next((ln for ln in text.splitlines() if ln.startswith("HISTORY ")), "")
        if hist.startswith("HISTORY FAIL"):
            p["status"] = "failed history test"
            p["history"].append(f"{stamp} FAILED the history test (2015-2021), so it is dropped. {hist[13:]}")
            notify.send(f"🔭 '{p['idea']}' on {p['label']} failed the history test (2015-2021), so it is dropped.\n{hist[13:]}")
            return
        if hist:
            p["history"].append(f"{stamp} passed the history test. {hist[13:]}")
        res = parse_lock(text, p["idea"])
        if res is None:
            p["status"] = "approved"            # retried on the next tick
            p["history"].append(f"{stamp} locked test gave no result, will retry")
            return
        p["lock"] = res
        if not res["pass"]:
            p["status"] = "failed lock"
            p["history"].append(f"{stamp} FAILED its locked test (2025+): dropped for good. {res['row']}")
            notify.send(f"🔭 '{p['idea']}' on {p['label']} FAILED its locked test, so it is dropped (not tuned).\n{res['row']}")
            return
        book = f"{basket}_{p['idea']}"
        from src.sleeves import basket_tickers
        block = book_block(book, basket, p["idea"], p["label"], BASKETS[basket][1], basket_tickers(s, basket),
                           now_nl(s).strftime("%Y-%m-%d"))
        add_auto_book(book, block)               # locked, atomic, checked: config/auto_books.toml
        p["status"] = "live"
        p["history"].append(f"{stamp} passed its locked test and was added as paper book '{book}' "
                            f"({NEW_SLOTS} x {NEW_WEIGHT:.0%}). {res['row']}")
        notify.send(f"✅ '{p['idea']}' on {p['label']} passed its locked test and now trades on paper as book "
                    f"'{book}' ({NEW_SLOTS} slots of {NEW_WEIGHT:.0%}, idle cash only).\n{res['row']}")


# ------------------------------------------------------------------ the two modes
def safe_fixes(log) -> None:
    now = datetime.now().timestamp()
    for f in [path("logs", "bot.lock"), *bots_dir().glob("*.lock")]:
        if f.exists() and now - f.stat().st_mtime > 3600 and f.name != "scout.lock":
            f.unlink(missing_ok=True)
            log(f"removed stale lock {f.name}")
    for f in [path("logs", "bot.log"), path("logs", "tick.log"), bots_dir() / "history.jsonl"]:
        if f.exists() and f.stat().st_size > LOG_MAX:
            lines = f.read_text(encoding="utf-8", errors="replace").splitlines()
            f.write_text("\n".join(lines[-20000:]) + "\n", encoding="utf-8")
            log(f"trimmed {f.name} to its newest 20,000 lines")


def main() -> int:
    mode = sys.argv[1] if len(sys.argv) > 1 else "ops"
    s = load_settings()
    props = read_json(PROPS(), [])
    actions: list[str] = []
    log = actions.append

    safe_fixes(log)
    collect(s, props, log)
    busy = read_json(JOB())
    if not busy:                                 # approved proposals get their locked test first
        p = next((x for x in props if x["status"] == "approved"), None)
        if p:
            p["status"] = "locked test running"
            p["history"].append(f"{now_nl(s):%d %b %H:%M} history test 2015-2021, then the locked test, started")
            # history test first (src/history.py --gate); only a pass runs the one-time locked test
            start_job("lock", p["basket"], ["--gate", p["idea"], "--lock"], {"proposal": p["id"]}, module="src.history")
            log(f"started the locked test of {p['id']}")
            busy = True
    if mode == "research" and not busy:
        from src.signals import SLEEVE_IDEAS
        todo = untested(list(SLEEVE_IDEAS), BASKETS, ROOT / "results")
        if todo:
            basket, ideas = todo[0]
            start_job("train", basket, [], {"ideas": ideas})
            log(f"started training of {ideas} on {BASKETS[basket][2]}")
        else:
            log("every rule idea has been trained on every basket: nothing new to research")

    write_json(PROPS(), props)
    prev = read_json(bots_dir() / "scout_ops.json", {})
    write_json(bots_dir() / "scout_ops.json", {"at": now_nl(s).isoformat(timespec="seconds"),
                                               "actions": actions or prev.get("actions", []),
                                               "job": read_json(JOB())})
    waiting = sum(p["status"] == "proposed" for p in props)
    summary((("; ".join(actions)) or "nothing to fix") + (f"; {waiting} proposal(s) waiting for you" if waiting else ""))
    return DONE


if __name__ == "__main__":
    sys.exit(main())
