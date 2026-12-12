"""The bots: small programs with one job each, started by the scheduler (src/tick.py).

  data bot     src.bots.data_bot      downloads prices after each close (batch: ~25 s for 550 tickers)
  scanner      src.bots.scanner       watchlist + "tonight's plan" preview from saved prices (no broker)
  trader       src.bot evening        reconcile with IBKR, decide, send orders (uses the data bot's prices)
  guard        src.bot morning        after each open: record fills, place / repair stop-losses
  watchdog     src.bots.watchdog      every tick: IBKR vs the bot's books, stops in place, data fresh, bots healthy

Each bot prints one "SUMMARY: ..." line and exits with 0 (done), 2 (stopped itself, needs a human),
3 (not yet: try again next tick) or anything else (failed). The scheduler records that in logs/bots/.
Schedule and order: src/bots/registry.py. Plain-language overview: docs/HOW_IT_WORKS.md.
"""
