# Architecture

How the parts of the trading bot fit together: which programs run, what they read and write, and the rules
that keep them from stepping on each other. For the plain-language tour of the strategy, see `HOW_IT_WORKS.md`.

## 1. Layers

```
config/      settings.toml (you)   universe.toml (tickers, research lists)   auto_books.toml (scout + lab)
               \                        |                                      /
                ---------------  src/config.py  load_settings()  --------------      one merged dict, clashes = error
                                         |
src/signals.py      every rule (core switch, sleeve ideas, lab building blocks)  <- the ONLY place rules live
src/baskets.py      every basket: candidate list, price folder, result suffix, evening run
        |                                   |
   RESEARCH (offline)                  LIVE (scheduled)
   src/backtest.py  engine             src/decide.py   tonight's orders = same rules, same order as account.py
   src/sleeves.py   funnel + lock      src/bot.py      trader / guard: books <-> IBKR, risk_check, orders
   src/account.py   whole account      src/broker.py   IBKRBroker (paper only, DU...) | FakeBroker (tests)
   src/run_core.py  core study         src/data.py     Yahoo daily bars -> data/<folder>/*.csv
        |                                   |
   results/  results/lock/ (once)      logs/  state.json (the books), runs.jsonl, trades.csv, health.json ...
```

Research and live import the same `signals.py`, so a backtest and tonight's decision cannot drift apart
(house rule 3). `decide.py` mirrors `account.py` step by step: signal at the close, fill at the next open (rule 4).

## 2. Processes

Windows Task Scheduler starts `tbw.exe tick` (Rust, `rust/crates/bots/src/tick.rs`) every 15 minutes. The scheduler acts
every 15 min while a market is open and every 30 min otherwise. It reads `rust/crates/bots/src/registry.rs` and runs each due bot as its **own process** with
its own time limit, so one crash or hang never stops the others.

| Bot | When (NL) | Touches IBKR | Writes |
|---|---|---|---|
| live executor | always on 09:00–22:00 | yes, inside `RunLock` | state.json, runs.jsonl |
| guard (EU/US) | 09:15 / 15:45 | yes, `RunLock` | state.json, runs.jsonl |
| data bot (EU/US) | 18:15 / 22:15 | no | data/live/, data_status.json |
| scanner (EU/US) | after its data bot | no | plan_*.json, watchlist.json |
| trader (EU/US) | after its data bot | yes, `RunLock` | state.json, runs.jsonl, trades.csv |
| radar | every tick in US hours | no | radar_us.json |
| watchdog | every tick | read-only, own client id | health.json, alerts.log |
| review | 23:30 | no | reports/review/<day>.md |
| scout | every tick + nightly research | no | proposals.json, auto_books.toml (after your Approve) |
| algo lab | every 30 min | no | lab.json, lab_ideas.json, auto_books.toml; works the research queue first |
| retire | 23:30 | no | `[[retired]]` in auto_books.toml, research_queue.json |

Long jobs (scout research, the lab) run **detached** and break away from the scheduler's job object
(`common.spawn_detached`). Otherwise Windows would kill them when the ~20-second tick ends.

The dashboard (`tbdashw.exe`, `rust/crates/dashboard`, serving `dashboard/bot.html` on http://127.0.0.1:8766) is a separate read-only process. Its one write is a
proposal's Approve or Reject, which needs the `X-Bot-Dashboard` header.
It runs as its own Windows task, **"Trading-new dashboard (Rust)"**, which works without the Claude app:
- **Start:** at logon.
- **After a crash or a stop:** the task checks every minute and starts it again; while it runs, the check does nothing.
- **One copy at a time:** a second start is ignored while it runs.
- **After changing the dashboard crate:** `cargo build --release` in `rust/`, then end `tbdashw.exe`; the task restarts it on the new build.
- **Previews:** `.claude/launch.json` attaches the Claude app's preview to this server instead of starting a second one.

## 3. Who may write what (and how)

| File | Writers | Safety |
|---|---|---|
| `logs/state.json` | trader, guard, live executor | `RunLock` (one at a time) + atomic replace |
| `config/settings.toml` | **you only** | no bot writes it |
| `config/universe.toml` | you, setup scripts | adding tickers is a deliberate step |
| `config/auto_books.toml` | scout, lab | only through `config.add_auto_book` / `set_auto_book_watch_only`: file lock, atomic replace, must parse, must merge without clashes |
| `config/lab_ideas.json` | lab | atomic replace |
| `logs/bots/*.json` | each bot its own file | `common.write_json` (atomic) |
| `results/lock/*` | funnel, scout, lab | written once per strategy, never re-run unless `--force` (rule 6) |

## 4. How a rule earns its place (every path: by hand, scout, algo lab)

| Step | Data | What it guards against |
|---|---|---|
| Training | 2022-2024 | the rule simply doesn't work |
| Neighbours | 2022-2024, one setting moved | a lucky exact setting |
| Luck check (lab only) | 2022-2024, t-stat vs 2 + sqrt(2 ln N) | a rule that passed only because the lab tried many |
| History test | 2015-2021, year by year (`src/history.py`) | a rule made for recent markets only, or carried by one lucky year |
| Locked test (once) | 2025 onward | everything above failing on unseen, recent data |

All steps use the same rule code (`signals.py`), costs on both sides, and signals at the close filled at the next open.
The stock baskets are today's index members, so these results lean optimistic (survivorship bias).

## 5. Safety layers (outer to inner)

1. Paper by default: in `paper` mode `IBKRBroker` refuses anything but exactly one `DU...` account. Live (real money)
   needs all five locks in `src/golive.py`, checked in `bot.connect` before every connection: `mode = "live"`, the live
   port + account in `.env`, a `LIVE_ARMED` file with that account id, a passed readiness scorecard, and sizing capped at
   `[live] max_capital_usd`. `python -m src.golive status` lists the closed locks; `start` swaps to fresh live books.
2. Contracts: every ticker a run needs must map to exactly one IBKR instrument, or the run stops before trading.
3. Books = IBKR: any position difference stops the trader.
4. `decide.py` sizing + `risk_check`: per-buy backstop, never more than 100% invested, daily-loss stop, PAUSE.
5. Every sleeve buy is a bracket: its stop-loss lives at IBKR from the moment it fills.
6. The watchdog checks all of the above every tick and alerts once per problem per day.

## 6. Adding things

- **A rule:** write it in `signals.py` with its settings fixed. Then:
  1. Train it: `python -m src.sleeves --basket X --brief` (2022-2024).
  2. History-test it, then lock it once: `python -m src.history --gate <rule> --basket X --lock` (2015-2021, then 2025+).
  3. Add an `[equity.*]` book to `settings.toml` only if it passed every step.

  Or let the scout propose it. The scout and the lab run the same steps.
- **A basket:** list it in `config/universe.toml`, put its prices in `data/<folder>/`, add one line to
  `src/baskets.py`. Every tradable ticker needs a `[universe.X]` entry with its IBKR contract.
- **A bot:** one entry in `rust/crates/bots/src/registry.rs` and a window in `[bots]`. Exit codes: 0 done, 2 stopped
  itself, 3 not yet (retry next tick), anything else failed.
