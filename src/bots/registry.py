"""Which bots exist, what each one does, when it runs and what it waits for.

The scheduler (src/tick.py) walks this list top to bottom on every tick (every 15 min while a market is open (30 min otherwise)), so a bot that
needs another one (the trader needs tonight's prices) is always listed after it. Times come from settings.
"""
from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class BotSpec:
    name: str              # short id, used in logs/bots/
    title: str             # shown on the dashboard
    what: str              # one plain sentence
    cmd: tuple             # python -m <cmd...>
    window: tuple          # (settings table, key prefix): runs between <prefix>_after and <prefix>_until
    needs: tuple = ()      # bots that must have finished today first
    repeat: bool = False   # True: every tick inside the window; False: once per day (retried until done)
    timeout: int = 900     # seconds before the scheduler gives up on it


BOTS = [
    BotSpec("live", "Live executor (always on)", "Runs continuously while a market is open: within a minute it records "
            "fills, sets each new position's stop under its real fill price and retries a buy that missed the open "
            "because of a gap. Only acts on the tested daily rules' orders.", ("src.bots.live", "--start"),
            ("bots", "live"), repeat=True, timeout=60),
    BotSpec("guard_am", "Guard (EU/UK open)", "Records last night's fills and puts the stop-loss of every new "
            "position at IBKR.", ("src.bot", "morning"), ("bot", "morning")),
    BotSpec("guard_pm", "Guard (US open)", "Same check after the US open: records US fills and places their stops.",
            ("src.bot", "morning"), ("bot", "afternoon")),
    BotSpec("data_eu", "Data bot (EU/UK)", "Downloads today's prices of the core and ETF sleeve ETFs, the EU stocks "
            "and the EUR/USD rate after the 17:30 close.", ("src.bots.data_bot", "eu"), ("bot", "evening"), timeout=600),
    BotSpec("scan_eu", "Scanner (EU/UK)", "Works out the watchlist and tonight's plan from those prices, without "
            "touching the broker.", ("src.bots.scanner", "eu"), ("bot", "evening"), needs=("data_eu",), timeout=300),
    BotSpec("trader_eu", "Trader (EU/UK)", "Checks IBKR matches the books, applies the rules and sends tonight's "
            "orders for the 09:00 open.", ("src.bot", "evening", "--cached"), ("bot", "evening"), needs=("data_eu",),
            timeout=1200),
    BotSpec("data_us", "Data bot (US)", "Downloads today's US stock prices (Nasdaq-100 sleeve + S&P 500 watch list) "
            "after the 22:00 US close.", ("src.bots.data_bot", "us"), ("bot", "us_evening"), timeout=600),
    BotSpec("scan_us", "Scanner (US)", "US watchlist and tonight's US plan.", ("src.bots.scanner", "us"),
            ("bot", "us_evening"), needs=("data_us",), timeout=300),
    BotSpec("trader_us", "Trader (US)", "Sends tonight's US stock orders for the 15:30 US open.",
            ("src.bot", "us-evening", "--cached"), ("bot", "us_evening"), needs=("data_us",), timeout=1200),
    BotSpec("radar_us", "Breakout radar (US)", "Every 15 min in US hours: the tested breakout rule on live prices of "
            "~550 US stocks, as if the market closed now. Shows what is breaking out; never trades (the close decides).",
            ("src.bots.radar",), ("bots", "radar_us"), repeat=True, timeout=300),
    BotSpec("watchdog", "Watchdog", "Every 15 min while a market is open (30 min otherwise): IBKR vs the books, stops in place, data arrived, no bot failed. "
            "Read-only.", ("src.bots.watchdog",), ("bots", "watchdog"), repeat=True, timeout=300),
    BotSpec("review", "Evening review", "Once a night after the US trader: one plain digest of the day to the phone "
            "(book value, holdings, orders, fills, closed trades, which bots ran, house rules re-checked). "
            "Read-only: never touches IBKR or the books.", ("src.bots.review",), ("bots", "review"), timeout=120),
    BotSpec("scout", "Scout (improvements)", "Every tick: safe fixes only (stale locks, oversized logs) and collects "
            "finished research. Anything that changes what is traded waits for your Approve on the Strategies tab.",
            ("src.bots.scout", "ops"), ("bots", "scout"), repeat=True, timeout=120),
    BotSpec("research", "Scout research (nightly)", "Trains every rule idea not yet tried on a basket (2022-2024 only, "
            "fixed gates, no tuning) and proposes the survivors to you. Runs detached so it is never cut off.",
            ("src.bots.scout", "research"), ("bots", "research"), timeout=120),
    BotSpec("lab", "Algo lab", "Every 30 min: builds a new rule from fixed building blocks, backtests it (training, nearby "
            "settings, a luck check that gets stricter with every idea tried, one locked test) and adds it at full size "
            "if it passes. Retires lab rules that lose on paper. Runs detached.", ("src.bots.lab", "tick"),
            ("bots", "lab"), repeat=True, timeout=60),
    BotSpec("retire", "Retire bot", "Nightly: every strategy must still pass training, the 2015-2021 history test and its "
            "locked test ([retire] thresholds). A failure stops opening trades and its basket goes to the research queue, "
            "which the algo lab works on first.", ("src.bots.retire",), ("bots", "retire"), timeout=120),
]
BY_NAME = {b.name: b for b in BOTS}


def window(s: dict, b: BotSpec) -> tuple[str, str]:
    table, prefix = b.window
    return s[table][f"{prefix}_after"], s[table][f"{prefix}_until"]
