"""Retire bot: every book must keep passing all three tests, or it stops opening trades and a replacement is searched.

  python -m src.bots.retire            judge every traded book, retire the failures, queue research for their baskets
  python -m src.bots.retire --dry-run  only show the verdicts

A book is judged on its rule + basket with the [retire] thresholds (fixed in settings before being applied):
  training 2022-24 profit factor, history 2015-21 (the src/history.py gate) and locked test 2025+ profit factor.
Results come from results/ (training csv, history summary, lock tables) or, for algo-lab rules, logs/bots/lab.json.
A missing result is reported, never guessed: the book is left alone until it has one.
Retired = a [[retired]] entry in config/auto_books.toml (your settings.toml is not edited): no new trades; positions
already held still exit by their rules and stops. The basket goes into logs/bots/research_queue.json, which the
algo lab works on first until a new rule for that basket passes every gate. The core (trend switch) is not judged here.
"""
from __future__ import annotations

import csv
import json
import sys
from datetime import datetime

from src import notify
from src.baskets import BASKETS, basket_of
from src.bots.common import DONE, bots_dir, now_nl, read_json, summary, write_json
from src.config import ROOT, load_settings, retire_book

RES = ROOT / "results"
QUEUE = lambda: bots_dir() / "research_queue.json"     # noqa: E731


def _train_pf(sfx: str, idea: str) -> float | None:
    try:
        with open(RES / f"sleeves{sfx}_train.csv", encoding="utf-8", newline="") as f:
            for r in csv.DictReader(f):
                if r.get("idea") == idea and r.get("profit_factor") not in (None, ""):
                    return float(r["profit_factor"])
    except FileNotFoundError:
        pass
    return None


def _lock_pf(sfx: str, idea: str) -> float | None:
    f = RES / "lock" / f"sleeves{sfx}.json"
    if not f.exists():
        return None
    j = json.loads(f.read_text(encoding="utf-8"))
    for r in j.get("rows", []):                       # structured rows (new); the printed table is the fallback
        if r.get("idea") == idea and r.get("profit_factor") is not None:
            return float(r["profit_factor"])
    lines = j.get("table", "").splitlines()
    head = lines[0].split() if lines else []
    for ln in lines[1:]:
        p = ln.split()
        if p[:1] == [idea] and len(p) == len(head) and "profit_factor" in head:
            return float(p[head.index("profit_factor")])
    return None


def results_for(s: dict, book: str, b: dict) -> dict:
    """{'train': pf, 'history': {'pass', 'pf', 'why'}, 'lock': pf} for one book (None = not available)."""
    hist = {r["book"]: r for r in json.loads((RES / "history" / "summary.json").read_text(encoding="utf-8"))["rows"]} \
        if (RES / "history" / "summary.json").exists() else {}
    if b["idea"].startswith("lab_"):                          # algo-lab rule: its own record
        rec = next((t for t in read_json(bots_dir() / "lab.json", {"tried": []})["tried"] if f"lab_{t['id']}" == b["idea"]), {})
        return {"train": (rec.get("train") or {}).get("pf"), "history": rec.get("history"), "lock": (rec.get("lock") or {}).get("pf")}
    sfx = BASKETS[basket_of(book, b)].sfx if basket_of(book, b) in BASKETS else ""
    h = hist.get(book)
    return {"train": _train_pf(sfx, b["idea"]), "lock": _lock_pf(sfx, b["idea"]),
            "history": {"pass": h.get("pass"), "pf": h.get("pf"), "why": h.get("why", "")} if h else None}


def verdict(s: dict, r: dict) -> tuple[bool | None, str]:
    """(keep?, reason). None = can't judge yet (a result is missing). A failed test retires even if others are missing."""
    g = s["retire"]
    fails = []
    if r.get("history") and r["history"].get("pass") is False and r.get("lock") is None and r.get("train") is None:
        return False, f"history 2015-21 failed ({r['history'].get('why')})"
    if r.get("train") is not None and r["train"] < g["train_min_profit_factor"] and r.get("lock") is None:
        return False, f"training PF {r['train']:.2f} < {g['train_min_profit_factor']} (never reached a locked test)"
    missing = [k for k in ("train", "history", "lock") if r.get(k) is None]
    if missing:
        return None, "no result yet for " + ", ".join(missing)
    if r["train"] < g["train_min_profit_factor"]:
        fails.append(f"training PF {r['train']:.2f} < {g['train_min_profit_factor']}")
    if r["history"].get("pass") is False:
        fails.append(f"history 2015-21 failed ({r['history'].get('why') or 'PF ' + str(r['history'].get('pf'))})")
    if r["lock"] < g["lock_min_profit_factor"]:
        fails.append(f"locked test PF {r['lock']:.2f} < {g['lock_min_profit_factor']}")
    return (not fails), "; ".join(fails) or "passes all three tests"


def queue_research(basket: str, book: str, why: str) -> None:
    q = read_json(QUEUE(), [])
    if not any(x["basket"] == basket and not x.get("done") for x in q):
        q.append({"basket": basket, "book": book, "why": why, "at": datetime.now().isoformat(timespec="seconds"), "done": False})
        write_json(QUEUE(), q)


def main() -> int:
    dry = "--dry-run" in sys.argv
    s = load_settings()
    from src.decide import books
    out, retired = [], []
    retired_now = {r.get("book") for r in s.get("retired", [])}
    for k, b in books(s).items():                         # traded AND watch-only books: a weak rule leaves the list
        if k in retired_now:
            continue
        keep, why = verdict(s, results_for(s, k, b))
        out.append(f"{k:12s} {'KEEP' if keep else 'RETIRE' if keep is False else 'WAIT'}: {why}")
        if keep is False and not dry:
            bk = basket_of(k, b)
            if retire_book(k, why, now_nl(s).strftime("%Y-%m-%d")):
                retired.append(k)
                if bk in BASKETS and BASKETS[bk].research:
                    queue_research(bk, k, why)
                notify.send(f"🧹 Strategy '{b['name']}' retired: {why}. It opens no new trades (held positions exit by "
                            f"their rules and stops). The algo lab now searches a replacement for {BASKETS[bk].label if bk in BASKETS else bk}.")
    print("\n".join(out), flush=True)
    summary(f"retired {retired}" if retired else f"{len(out)} book(s) checked, none retired")
    return DONE


if __name__ == "__main__":
    sys.exit(main())
