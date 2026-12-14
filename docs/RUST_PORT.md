# Rust port plan

Goal: the whole system in Rust, without ever trading on code that hasn't been proven to match the Python version.
The Python bot keeps trading until each Rust part has passed its parity test. Started 2026-12-12 (user decision).

## Ground rules

1. **Parity first.** Every Rust module ships with a parity test against the Python version: same inputs (the same
   CSV prices, the same settings files), same outputs to the cent / same signal on the same day. No parity, no switch.
2. **Same files, same formats.** Rust reads `config/*.toml`, `data/**/*.csv` and writes `logs/*.json(l)`,
   `results/**` in exactly the formats Python uses, so both can run side by side and the dashboard keeps working.
3. **House rules unchanged.** All rules in `CLAUDE.md` carry over: paper by default and the five live locks, one
   source of signals, signal at the close and fill at the next open, costs always on, train vs locked test (never
   re-run a locked test), and never touching `.env` contents in code reviews or logs.
4. **The order-placing parts go last.** The IBKR connection is the riskiest piece: it stays in Python until everything
   else has been proven in Rust, and then runs against the paper account for a week next to the Python bot.

## Workspace (`rust/`)

```
rust/Cargo.toml                 workspace
rust/crates/tradecore/          config (3-file merge, candidates_from, retired), CSV bars, panel, calendar
rust/crates/signals/            every rule in src/signals.py (trend_switch, breakout, dip_buy, rsi2, rs_leader,
                                trend_hold, combo building blocks); look-ahead guard
rust/crates/backtest/           sleeve simulator (next-open fills, stops, gaps, max days, costs), stats, funnel,
                                history test, locked test (refuses repeats), whole-account portfolio simulator
rust/crates/decide/             tonight's plan (books, priority, slots, caps, risk_check, data guard, drawdown brake)
rust/crates/bots/               scheduler (tick), data bot (Yahoo), scanner, review, retire, scout, algo lab, watchdog
rust/crates/broker/             IBKR paper client (TWS API) + fake broker; live locks (golive)
rust/crates/dashboard/          HTTP server for dashboard/bot.html (the page itself stays as is)
rust/crates/parity/             parity tests: run Python + Rust on the same inputs, compare outputs
```

Main Rust libraries: `polars` or plain `Vec<f64>` columns for bars, `toml`/`serde` for settings, `csv`, `chrono` +
`chrono-tz` (Europe/Amsterdam), `reqwest` for Yahoo, `axum` for the dashboard, an IBKR TWS-API client (`ibapi`
crate, unofficial: to be evaluated against the paper account before it can place orders).

## Phases (each ends with its parity test green)

| # | Phase | Parity check |
|---|---|---|
| 1 | tradecore: settings merge + CSV panels | merged settings JSON identical to `load_settings()`; panel values identical |
| 2 | signals: every rule + look-ahead guard | entry/exit flags identical for every ticker x day on all baskets |
| 3 | backtest: sleeve simulator, stats, funnel, history, locks | trade lists + funnel tables identical (results/) |
| 4 | portfolio: whole-account simulator | equity curve identical to `src/portfolio.py` |
| 5 | decide: tonight's plan, risk_check, guards | `plan_*.json` identical on the last 250 days |
| 6 | bots without the broker: data, scanner, review, retire, scout, lab, scheduler | same files written, same summaries |
| 7 | dashboard server | every `/api/*` response identical |
| 8 | broker: IBKR paper client, guard, trader, live executor, watchdog | parity vs the Python broker code on FakeBroker; fills-while-off reconcile test; then switch |

## Status

- 2026-12-12: plan written. **The Python bot keeps running the whole time** (user: "don't let the app shut down");
  Rust replaces each part only after its parity test passes, and the Python code is kept.
- Toolchain: rustup, stable, `x86_64-pc-windows-gnu` (no Visual Studio needed). Avoid crate features that need
  Windows import libraries (`dlltool`), e.g. chrono's `clock`: use `default-features = false`.
- **Phase 1 done:** `rust/crates/tradecore` (config merge + CSV panels) and the `tc` tool. Parity:
  `tests/test_rust_parity.py` (merged settings identical; panels identical value by value, inner/outer, raw/long).
- Build: `cd rust; cargo build --release` (PATH needs `%USERPROFILE%\.cargo\bin`).
- **Phase 2 done (2026-12-14):** `rust/crates/signals` (every rule in src/signals.py incl. `combo` with all triggers
  and exits, `trend_switch`, the look-ahead guard; pandas numerics reproduced in `num.rs`). The `tc` tool moved to
  `rust/crates/parity` (`tc signals | core | guard`). Parity: entry/exit identical for every ticker x day on every
  basket (etf, stocks, nasdaq100, sp500, eu50, crypto, metals), every idea x central + neighbors, combos on 3
  baskets; core target identical for every MA neighbor; guard gives the same verdict on numpy's picks.
- **Phase 3, sleeve part done (2026-12-14):** `rust/crates/backtest` (simulate, stats, window, basket trades, funnel,
  history gate for sleeve rules, run-once locked test that refuses repeats and never writes into results/).
  `tc trades | funnel | lock | history-gate`. Parity: trade lists identical on etf, nasdaq100, metals, eu50 (every
  idea, central + a neighbor); funnel verdicts identical (etf, metals); stats bit-identical on the same tie order;
  history gate identical; locked test into a temp folder runs once, refuses the repeat, `--force` re-runs, real
  results/lock untouched. Pandas details reproduced: object-dtype pools sum left to right, mean stays pairwise, CSV
  dates of object pools carry " 00:00:00". Python's same-day tie order is SIMD-sort noise (see HANDOVER, For the user).
- **Phase 3 done (2026-12-14):** + `backtest::engine` (src/backtest.py `run` / `_trades` / `metrics`; run_core study
  table incl. pandas `to_string` / `to_csv`; the core's run-once locked test). `tc core-run | core-study | core-lock`.
  Parity: daily returns, equity and trades bit-identical for every MA neighbor and buy & hold, on training, locked
  and full windows; study table text identical to `DataFrame.to_string()`; core locked test into a temp folder runs
  once, refuses the repeat, `--force` re-runs, never writes into results/ (real results/lock untouched).
- **Phase 4 done (2026-12-14):** `backtest::account` (src/account.py simulate + metrics, momentum/alphabetical pick;
  the random pick is research only, not ported) and `history.core_test`; `backtest::portfolio` (src/portfolio.py:
  live books, data/long panel, USD valuation via EURUSD, precompute per book on its own basket, realistic fills,
  daily-loss block + drawdown brake, metrics, by_book, run over the 5 periods). `tc account | core-test | portfolio |
  portfolio-run`. Settings now keep file order (toml `preserve_order`), so `books()` priority matches Python.
  Parity: equity curve, gross, slots, trade lists bit-identical (account: 3 windows x 4 variants; portfolio: 6
  window/weight/fill variants incl. 2015 -> today), metrics identical, history core test identical, portfolio.run
  identical per period and per book. Rust is ~5x faster on the full 2015+ live-mix run (2.4 s vs 13.7 s).
- **Phase 5 done (2026-12-14):** `rust/crates/decide` (src/decide.py `decide` + `risk_check`, `bad_bars` data guard,
  drawdown brake, daily-loss block, PAUSE, `golive.sizing_equity`, exposure cap, core top-up, watch-only exits;
  notes reproduce Python's `.1%`, `+.0%`, `,.0f` and list repr). `tc decide` (cases in, plan + risk_check out).
  Parity: whole plans (orders, notes, blocks, pause, gross) and risk_check problems identical for generated states
  on each of the last 250 days (all books, both runs, pending orders, legacy rows, retired books still holding),
  with tight caps (buy cuts, order-limit skips, exposure trims, risk_check failures), and on corrupted bars (zero
  close, high below low, +150% jump) in a temp copy of the prices. serde_json now parses floats exactly
  (`float_roundtrip`): its default parser can be 1 ulp off.
- **Phase 6 in progress (2026-12-14):** `rust/crates/bots`: registry, scheduler decisions (src/tick.py `due`,
  `market_open`, `acts_now`, `downtime` incl. Europe/Amsterdam DST) and the retire bot's read-only verdicts. Parity:
  due/missed lists every 45 min over a week across the spring DST change with random status files, downtime messages
  (weekends, both DST changes, bad input), retire verdicts on the real results and on every verdict branch.
  Remaining: scheduler runner, scanner, review, scout, lab, watchdog, radar, data bot.
- **Phase 6, the trader (2026-12-14, scheduled run):** `bots::bot` = src/bot.py `sync_fills`, `run_evening`,
  `run_morning`, `run_trim`, `write_watchlist`, `needed_keys`, `broker_keys`, `session_day`, `expected_positions`,
  `book_equity`, logs/trades.csv rows; `rust/crates/broker` FakeBroker (= src/broker.py). `tc bot-sim | bot-call |
  watchlist`. Parity: 120 sessions of evening + US evening + morning fill check on a FakeBroker (fills, stop fills,
  stop moves and replacements, dead orders, stale-price stops, core trades): every report, every state.json byte,
  every resting order and logs/trades.csv identical; hand-made accounts for commissions, partial fills, core trim
  / switch / top-up, dry runs; watchlist.json identical for both runs (sort order included). Python's float
  formatting is now reproduced on exact ties too (`tradecore::pyfmt`: `.2f`, round(), repr pick the even digit;
  Rust's formatter rounded 0.125 -> 0.13 and 131.720001220703125 -> ...313). Rust-only addition for the cut-over:
  `missed_fills` (orders that filled while no bot ran and that IBKR no longer lists) with an offline test.
  Still to do in phase 6: the bot program (`tb evening|us-evening|now|morning|trim-core|watch|status|pause|resume`
  with RunLock, runs.jsonl, phone message), scheduler runner, scanner, review, scout, lab, watchdog, radar, data bot.
- **Phase 6, the bot program and the scheduler (2026-12-14, scheduled run):** `bots::cli` + `tb.exe` = `python -m
  src.bot` (evening / us-evening / now / morning / trim-core / watch / status / pause / resume; --dry-run, --offline,
  --asof, --cached; time gates and exit codes 0/2/3, 1 on refusal; RunLock on logs/bot.lock; live_panel / fx_rates
  from data/live; the offline fake account built like `connect()`; bot.log lines, SUMMARY, the runs.jsonl record,
  the phone message; state.json via state.tmp). `tb tick [--list | --run <bot>]` = `python -m src.tick` (downtime
  alert, acts_now, due bots in order with their needs, each bot its own process with its timeout, state.json /
  history.jsonl / running.json, failure alerted once, missed trader/guard alerted once, tick.log). Parity: dry runs
  of both evening runs on the last 3 sessions for an empty and the real state (SUMMARY, runs.jsonl, bot.log,
  state untouched), morning / status / pause / resume / the no-bar wait / refusals in temp copies of the project;
  a simulated Monday of ticks (PC-off gap, failure + recovery, a guard that never finishes, a weekend) with faked
  bot processes: every status file, log line, phone message and printed line identical.
  Not ported yet (by design for now): the Yahoo download (a non-cached run falls back to the saved prices, with
  Python's "download failed" alert) and the IBKR connection (a run without --offline refuses, exit 1, phase 8).
  The Rust scheduler runs the trader / guard / scanner as `tb` and every other bot as `python -m <module>` until each
  is ported. + `tb scanner eu|us` (src/bots/scanner.py): plan_<run>.json, watchlist.json, SUMMARY identical for an
  empty and the real state on the saved prices.
- **Cut-over rules changed (user, 2026-12-14):** the Python bot is stopped ("no need to run the current version. i can
  take that risk now"); the week of shadowing is waived. Switch as soon as phases 1-8 pass parity and the full Python
  suite is green: outside market hours, Rust bot + dashboard started and answering before the Python tasks are
  disabled, Python code kept with a one-step rollback (re-enable the Python tasks), the five live locks untouched.
  The Rust broker's first run must reconcile fills that happened while no bot ran (see rust/HANDOVER.md).
- **Phase 8, the IBKR client (2026-12-14):** `rust/crates/broker`: the TWS API (server versions 226-228, protobuf
  messages, ib_async's startup sequence and order fields; `pb` codec) behind the same Broker trait as FakeBroker:
  account check (exactly one DU... paper account), positions / other positions / open orders (every client's when
  read-only) / executions (last 7 days) / net liquidation / FX, contract qualification, market-rule price rounding,
  limit / stop / bracket / modify / cancel. Live mode is refused (the Rust port never trades live). `tb` connects to
  the paper gateway with the .env values (never printed). Parity: `tests/fake_gateway.py` (a recording fake IB
  Gateway on 127.0.0.1) receives byte-identical requests from ib_async (IBKRBroker) and from Rust (client id aside)
  and both give the same answers; `tb morning` end to end on the fake gateway books orders that filled while no
  bot ran. Real paper gateway, read only (`tb ibkr-snapshot`): positions, other positions and open orders identical
  to IBKRBroker's; executions identical for today, Rust also sees the 6 days before (on purpose, see HANDOVER).
- **Phase 6 + 8, the other bots (2026-12-14):** `tb live [--start]` (always-on executor: one cycle = fill check,
  stops final, gap retry; heartbeat logs/bots/live.json), `tb watchdog [--offline]`, `tb review [--no-send]`,
  `tb data_bot eu|us` with `bots::yahoo` (yfinance 1.8's daily pipeline: exchange time zones with summer time,
  Yahoo's 23:00 stamps, the duplicated live row, auto_adjust, keepna, _clean, pandas' CSV incl. float volume after a
  multi-ticker union). The scheduler now runs these as `tb`. Parity: executor cycles (4 cases), watchdog (5 cases
  incl. IBKR checks on the fake gateway), review (3 cases), Yahoo download on recorded answers (CSV byte-identical),
  data bot over the whole EU / US key list on recorded answers. Live Yahoo answers differ by a float32 ulp from
  request to request (Yahoo's servers), so live downloads match to ~1e-6, Python vs Python as well.
- **Phase 6 complete (2026-12-14):** `tb radar` (US breakout radar, 2 cases), `tb retire [--dry-run]` (writes the
  [[retired]] entry into config/auto_books.toml through the same lock as src/config.py and queues the basket; 2
  cases), `tb scout ops|research` (safe fixes, collecting finished jobs, proposals, adding an approved book; 7 cases),
  `tb lab tick` (5 cases). The research studies themselves stay Python and are started detached exactly as before:
  `python -m src.sleeves` / `src.history --gate --lock` (scout jobs) and `python -m src.bots.lab run` (one lab idea).
  They are research, not the trading loop, and the Python code is kept anyway.
- **Phase 7 done (2026-12-14):** `rust/crates/dashboard`, `tbdash [port]` (and `tbdashw`, no window): serves
  dashboard/bot.html unchanged, /api/status, /api/live, /api/strategies, /api/chart?t=, reports/*.png and
  POST /api/proposal. pandas' rolling variance, span-EWM, Wilder smoothing and CPython 3.12's compensated sum() are
  reproduced; yfinance's fast_info.last_price for EUR/USD. Parity: both servers on temp copies of the project (3
  cases: full logs, paused, no logs): every answer byte-identical (the order of the core price table aside: Python
  takes it from a set), and the proposal writes leave the same file.
- **Switched to Rust 2026-12-14 11:50** (user's call, `-Switch -Force` in market hours). `rust/cutover.ps1`: `-Check` (read-only: `tb tick --list`, the Rust dashboard on port 8767
  answers every /api/*), `-Switch` (refuses 09:00-22:00 on weekdays; runs the checks, disables the Python tasks,
  registers "Trading-new bot tick (Rust)" = `tbw.exe tick` and "Trading-new dashboard (Rust)" = `tbdashw.exe 8766`
  with the Python tasks' triggers and settings, starts the dashboard and checks it on 8766).

## Rollback (one step)

```powershell
powershell -ExecutionPolicy Bypass -File rust\cutover.ps1 -Rollback
```

Disables and stops the two Rust tasks (and any tbw / tbdash process, the live executor included) and re-enables the
Python tasks "Trading-new bot tick" and "Trading-new dashboard". Nothing else changes: both versions read and write
the same logs/state.json, logs/ and config/ files in the same format, so either can take over from the other.
