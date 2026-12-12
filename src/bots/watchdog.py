"""Watchdog bot: every tick on weekdays (15 min while a market is open, else 30), checks that everything is as the bot believes. Read-only:
it never places, changes or cancels anything.

  python -m src.bots.watchdog              run all checks, write logs/health.json, alert on new problems
  python -m src.bots.watchdog --offline    skip the IBKR checks

Checks
  IB Gateway        a read-only connection to the paper account works (and it is a DU... paper account)
  positions         IBKR positions == what the bot's books say it owns
  stop-losses       every open sleeve position has its stop order resting at IBKR (once the guard has run)
  waiting orders    orders the bot is waiting on still exist at IBKR
  book vs IBKR      the paper account holds at least the bot's book value (the bot manages a 100k slice of it)
  data              tonight's prices arrived (after the evening windows)
  bots              no bot failed today; no stale lock files; the always-on executor is alive in market hours
  pause             whether new sleeve trades are paused
A new warning or problem is sent to the phone (Telegram) once per day; all of it shows on the dashboard.
"""
from __future__ import annotations

import argparse
import sys
from datetime import datetime

from src import notify
from src.bot import LOCK, PAUSE, book_equity, broker_keys, connect, expected_positions, load_state
from src.bots.common import DONE, bot_lock, bots_dir, now_nl, read_json, summary, write_json
from src.config import load_settings, path
from src.data import load_panel

OK, WARN, BAD = "ok", "warn", "bad"


def _t(hhmm: str):
    h, m = map(int, hhmm.split(":"))
    return h * 60 + m


def ibkr_checks(s: dict, state: dict, add, now) -> None:
    try:
        broker = connect(s, False, state, keys=broker_keys(s, state), readonly=True, client_offset=5)
    except Exception as e:  # noqa: BLE001
        add("IB Gateway", BAD, f"can't connect read-only: {str(e)[:160]}. Start IB Gateway and log in (paper).")
        return
    try:
        add("IB Gateway", OK, f"connected read-only to the paper account ({broker.account_id()[:2]}...)")
        exp, got = expected_positions(state), broker.positions()
        diff = {k: (exp.get(k, 0), got.get(k, 0)) for k in set(exp) | set(got) if exp.get(k, 0) != got.get(k, 0)}
        add("Positions", BAD if diff else OK,
            f"bot vs IBKR differ (bot, IBKR): {diff}. The trader will refuse to trade until this is fixed." if diff
            else f"IBKR matches the bot's books ({sum(exp.values())} shares in {len(exp)} position(s))")
        other = broker.other_positions()
        if other:
            add("Other positions", WARN, f"the paper account also holds positions the bot doesn't manage: {other}")
        orders = {o.ref: o for o in broker.open_orders()}
        guard_ran = now.weekday() < 5 and _t(now.strftime("%H:%M")) >= _t(s["bot"]["morning_after"]) + 30
        missing = [t["ticker"] for t in state["sleeves"] if t["stop_ref"] not in orders]
        if state["sleeves"]:
            add("Stop-losses", (BAD if guard_ran else WARN) if missing else OK,
                f"no stop at IBKR for {missing}" + ("" if guard_ran else " (the morning guard will place them)")
                if missing else f"all {len(state['sleeves'])} sleeve position(s) have their stop at IBKR")
        lost = [p["ref"] for p in state["pending"] if p["ref"] not in orders]
        if state["pending"]:
            add("Waiting orders", WARN if lost else OK,
                f"not at IBKR any more (filled or expired; the next guard run records it): {lost}" if lost
                else f"{len(state['pending'])} order(s) waiting at IBKR as expected")
        held = list(expected_positions(state))
        px = load_panel(held, how="outer", folder="live")["close"].ffill().iloc[-1] if held else None
        book = book_equity(state, px, s, read_json(path("logs", "data_status.json"), {}).get("eu", {}).get("fx")) \
            if held else state["cash"]
        try:
            net = broker.net_liq_usd()
        except Exception as e:  # noqa: BLE001
            add("Book vs IBKR", WARN, f"IBKR net value not available: {e}")
        else:
            # the bot manages its own slice (project.starting_cash) of a bigger paper account: IBKR must hold at least that
            add("Book vs IBKR", WARN if not net >= book * 0.97 else OK,
                f"bot's book {book:,.0f} USD; the IBKR paper account holds {net:,.0f} USD in total"
                + ("" if net >= book * 0.97 else ": LESS than the bot thinks it has"))
    finally:
        broker.close()


def local_checks(s: dict, state: dict, add, now) -> None:
    hm, weekday = _t(now.strftime("%H:%M")), now.weekday() < 5
    ds = read_json(path("logs", "data_status.json"), {})
    for session, run_after, label in (("eu", "evening_after", "EU/UK"), ("us", "us_evening_after", "US")):
        due = weekday and hm >= _t(s["bot"][run_after]) + 45
        d = ds.get(session, {})
        if due and d.get("day") != now.strftime("%Y-%m-%d"):
            add(f"Data {label}", WARN, f"tonight's {label} prices not in yet (last: {d.get('day', 'never')})")
        elif d:
            add(f"Data {label}", OK, f"latest bars {d['day']}, {d['saved']}/{d['tickers']} saved at {d['at'][11:16]}"
                + (f", failed {d['failed'][:5]}" if d.get("failed") else ""))
    st = read_json(bots_dir() / "state.json", {})
    today = now.strftime("%Y-%m-%d")
    failed = [f"{n} (exit {v.get('last_code')})" for n, v in st.items()
              if isinstance(v, dict) and v.get("date") == today and v.get("last_code") not in (None, 0, 2, 3)]
    add("Bots", BAD if failed else OK, f"failed today: {failed}" if failed else "no bot failed today")
    from src.bots.live import HEART, alive, markets_open
    if markets_open(s, now):
        h = read_json(HEART, {})
        add("Live executor", OK if alive(s) else WARN,
            f"running, {h.get('cycles', 0)} checks, last at {h.get('last_cycle', '?')[11:16]}" if alive(s)
            else "not running while a market is open (the scheduler restarts it on its next tick)")
    stale = [f.name for f in [LOCK, *bots_dir().glob("*.lock")]
             if f.exists() and datetime.now().timestamp() - f.stat().st_mtime > 3600]
    if stale:
        add("Lock files", WARN, f"left over from a crash (removed automatically after 1 h): {stale}")
    add("Pause", WARN if PAUSE.exists() else OK,
        f"new sleeve trades PAUSED: {PAUSE.read_text().strip()[:120]}" if PAUSE.exists() else "new sleeve trades allowed")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--offline", action="store_true")
    a = ap.parse_args()
    s = load_settings()
    now = now_nl(s)
    state = load_state(s)
    checks: list[dict] = []

    def add(name, level, detail):
        checks.append({"name": name, "level": level, "detail": detail})

    with bot_lock("watchdog", max_age_s=900):
        if not a.offline:
            ibkr_checks(s, state, add, now)
        local_checks(s, state, add, now)
    write_json(path("logs", "health.json"), {"at": now.isoformat(timespec="seconds"), "checks": checks})

    # phone alert once per day per problem
    sent_f = bots_dir() / "watchdog_alerted.json"
    today = now.strftime("%Y-%m-%d")
    sent = {k: v for k, v in read_json(sent_f, {}).items() if v == today}
    new = [c for c in checks if c["level"] != OK and c["name"] not in sent]
    if new:
        notify.send("🐕 Watchdog\n" + "\n".join(f"{'🔴' if c['level'] == BAD else '🟠'} {c['name']}: {c['detail']}" for c in new))
        with open(path("logs", "alerts.log"), "a", encoding="utf-8") as f:
            for c in new:
                f.write(f"{now.isoformat(timespec='seconds')} [ALERT] watchdog {c['name']}: {c['detail']}\n")
        sent.update({c["name"]: today for c in new})
    write_json(sent_f, sent)
    bad = [c["name"] for c in checks if c["level"] == BAD]
    warn = [c["name"] for c in checks if c["level"] == WARN]
    summary(f"{len(checks) - len(bad) - len(warn)} ok" + (f", problems: {', '.join(bad)}" if bad else "")
            + (f", warnings: {', '.join(warn)}" if warn else ""))
    return DONE


if __name__ == "__main__":
    sys.exit(main())
