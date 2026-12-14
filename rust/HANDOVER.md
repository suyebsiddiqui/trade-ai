# Rust port: hand-over log (read first, update before you stop)

Each work session (interactive or the scheduled "rust-port-continue" task) reads this file first, carries on with
the next unchecked step, and appends what it did + what is next before it ends. Plan and status: `docs/RUST_PORT.md`.

## Where things stand
- Phases 1-5 done and committed (see Log): tradecore, signals, backtest (sleeves, core engine, run_core lock,
  account, portfolio, history core test), decide.
- Phase 6 in progress: registry, scheduler decisions, retire verdicts (committed d81923a); the trader
  `bots::bot` (sync_fills, run_evening, run_morning, run_trim, write_watchlist, needed/broker keys, session_day,
  + Rust-only `missed_fills`) with parity tests `test_phase6_trader_*` and `test_phase6_watchlist_identical`
  (committed dfb89b9, 2026-12-14 scheduled run). `rust/crates/broker` (FakeBroker, protobuf codec, untested IBKR client)
  is committed too; only FakeBroker is used so far.
- Done in phase 6 since (scheduled run 2026-12-14 ~08:20): `tb` program (`bots::cli`, = python -m src.bot),
  `tb tick` (scheduler runner, = python -m src.tick), `tb scanner eu|us`. Parity tests `test_phase6_bot_program_*`,
  `test_phase6_scheduler_runner_identical`, `test_phase6_scanner_identical`.
- Next in phase 6: watchdog (needs src/bots/live.py's HEART / alive / markets_open first, and an IBKR read-only
  connection: until phase 8, port it with the `--offline` path tested and the IBKR checks behind the Broker trait),
  review, radar, scout/lab, retire bot main, data bot (Yahoo via curl.exe; plug it into `cli::download`, which
  now always "fails" so non-cached runs fall back to the saved prices with Python's ALERT line), live executor.
  Bots write logs/ and config/auto_books.toml: tests use temp homes (`TB_ROOT`), never the real logs/ or config/.
- Test hooks in the Rust code (env vars, all off by default): `TB_ROOT` (project folder), `TB_NOW` (clock),
  `TB_NO_SEND` / `TB_NOTIFY_LOG=<file>` (phone messages off / written to a file), `TB_TICK_FAKE=<dir>` (the
  scheduler fakes bot processes), `TB_PYTHON` (python for bots not ported yet).

## Cut-over (user decisions 2026-12-14, relayed by session local_ba434ad5)
- First: "when the rust version is ready. shut down this current version and start the new rust version."
- Then: "no need to run the current version. i can take that risk now." -> the Python bot is STOPPED (task
  "Trading-new bot tick" disabled); the Python dashboard task still runs read-only until the Rust one replaces it.
  The week of shadowing is waived.
Switch as soon as: phases 1-8 pass parity AND the full Python suite is green. Then, with no downtime:
0. FIRST send session local_ba434ad5 (SendMessage) a one-line summary of what will change and wait for its
   confirmation of the timing. Never switch without it. The scheduled "rust-port-continue" task never switches:
   the cut-over is done in an interactive session.
1. Outside market hours only (never 09:00-22:00 NL on a weekday).
2. Start the Rust bot + Rust dashboard first; check they answer (every dashboard `/api/*`, `tick --list`).
3. Then disable the Python tasks; repoint "Trading-new bot tick" and "Trading-new dashboard" to the Rust binaries
   (or create Rust tasks and disable the Python ones).
4. Keep all Python code; a one-step rollback (re-enable the Python tasks) goes into docs/RUST_PORT.md.
5. The five live locks stay exactly as they are (paper only).
Phase 7 must serve `dashboard/bot.html` unchanged (rebuilt in its own session) with identical `/api/*`.
**Phase 8 must handle "fills happened while the bot was off":** orders sent on Fri 2026-12-11 evening (11 of them)
filled at the Mon 2026-12-14 09:00 / 15:30 opens with no bot running, so logs/state.json still lists them as pending.
On its first run the Rust guard/trader must pick those executions up from IBKR; IBKR may only report today's
executions, so fall back to reconciling pending orders from IBKR positions (position delta = filled qty), else the
positions check blocks every run. Needs an offline test (FakeBroker) for this case.

## For the user (Python quirks found; not fixed, Rust copies them for parity)
- `src/signals.py` defines `_rsi` twice; the later intraday one (no `min_periods`) wins, so `rsi2` and
  `combo(trig="rsi")` give an RSI from the first bars on instead of waiting `n` bars. Fixing it is a rule change.
- Pooled basket trades are sorted with pandas' default sort, which on this PC is numpy's AVX2 SIMD quicksort: trades
  entered on the same day come out in an arbitrary order. Gates (trades, avg trade, profit factor) are not affected
  beyond ~1e-15, but the funnel's `total` and `max_dd` columns (information only) depend on that order. A
  `kind="stable"` sort would make them reproducible.
- When any ticker of a basket has no trades, `pd.concat` makes the pooled columns dtype object: sums then run left to
  right, and the lock trade CSVs write dates as `2025-01-15 00:00:00` instead of `2025-01-15`. Harmless, but the CSV
  format depends on whether some ticker never traded.

- Two report texts are built from a Python set, so their order changes from run to run (string hashing is
  randomised): "positions don't match (bot, broker): {...}" and "no fresh price today for held [...]". Rust writes
  them in a fixed order (bot's tickers first); the parity test compares them as sets.
- The watchlist sorts with `-(mom or -9)`: a momentum of exactly 0.0 counts as -9 (0.0 is falsy). Rust copies it.
- A core sale writes its logs/trades.csv row with fx 1.0 in and out (currency "USD", P&L in the ticker's own
  currency) even if the core asset were not USD. The cash booking itself uses the real rate. Rust copies it.

## Facts found (don't re-derive)
- Python float formatting picks the even digit on exact ties (`.2f`, round(), repr): `tradecore::pyfmt` does it;
  Rust's own `{:.2}` / `{:e}` round ties away from zero (0.125 -> 0.13). Always format through pyfmt / pyjson /
  backtest::py_repr, never `format!("{:.N}")` directly.
- numpy here: CPU AVX2 (X86_V3 dispatch). Float64 Series.sum() = pairwise (num::np_sum); object-dtype sum = left to
  right from a[0]; Series.mean() on object converts to float64 first (pairwise).
- Lock JSON: Python json.dumps writes bare NaN/Infinity; `backtest::py_json` reproduces that. CSV floats = Python
  repr (`backtest::py_repr`).
- pandas 3.1.2, numpy 2.5.5, no bottleneck/numexpr/numba: reductions are plain numpy.
- `Series.sum()` == numpy pairwise sum (verified on 3000 random arrays); `num::np_sum` reproduces it.
  mean = sum/n; std = pandas nanvar (avg = sum/n; sum((avg-x)^2)/(n-1); sqrt).
- Rolling mean = pandas `roll_mean`: Kahan add/remove with separate compensations, GH#42064 same-value rule,
  neg_ct sign fix; inf -> NaN first. Fixed window: start = max(0, i+1-w), end = i+1. Done in num.rs.
- EWM: pandas turns alpha into com = (1-alpha)/alpha, then alpha = 1/(1+com); adjust=False; min_periods = max(mp,1).
- Rank (axis=1, pct=True, average): rank = sum_ranks/dups, then / count of non-NaN. Done in num.rs.
- Rolling quantile: linear, idx = q*(nobs-1); exact index -> value, else lo + (hi-lo)*(f-idx).
- **Python quirk to replicate (and report, not fix silently):** `src/signals.py` defines `_rsi` twice; the second
  (intraday) definition, without `min_periods`, overrides the first, so `rsi2` and `combo(trig="rsi")` use EWM with
  min_periods=1. Rust must match the active definition. Tell the user; fixing it is a rule change (their call).
- toml `preserve_order` is on (books() order = priority). serde_json `float_roundtrip` is on: without it, JSON
  floats can parse 1 ulp off (seen on an fx rate).
- Look-ahead guard: Python picks days with numpy `default_rng(7).choice`. Rust takes explicit picks (the parity test
  passes numpy's picks) and otherwise uses its own deterministic picks; the guard's verdict is what must match.
- `config/lab_ideas.json` does not exist yet (LAB_IDEAS empty), but port `combo` fully: the lab may create it.

## Log
- 2026-12-12: phase 2 started (num.rs). Scheduled task created to keep the port going across usage-limit resets.
- 2026-12-14: phase 2 finished (lib.rs, tc moved to crates/parity, `tc signals|core|guard`, 13 parity tests).
  Phase 3 sleeve part: crates/backtest + `tc trades|funnel|lock|history-gate`, 11 parity tests. All 28 parity tests
  and the full Python suite pass. Committed 25b450a. Next step: `src/backtest.py run()` + run_core locked test in Rust.
- 2026-12-14 (interactive): phase 3 finished (backtest::engine: run, metrics, run_core study/table/lock; 9 tests),
  phase 4 (backtest::account incl. history core_test, backtest::portfolio; 20 tests), phase 5 (crates/decide; 3
  tests: 250 days of plans, tight caps, bad-data guard). toml keeps file order now; serde_json float_roundtrip on.
- 2026-12-14 ~02:30 (interactive, session started by local_ba434ad5; stopped at a usage limit). NOT committed, work in progress:
  * new crate `rust/crates/broker`: `lib.rs` (Broker trait, OpenOrder/Execution, FakeBroker = src/broker.py incl.
    market_open/end_of_day/bracket parent), `pb.rs` (protobuf codec, unit test vs ib_async bytes passes), `ibkr.rs`
    (TWS API client, server versions 226-228, all protobuf: handshake, startApi, positions, account values, open orders,
    order status, executions with lastNDays=7 (fills while no bot ran), commissions, contract qualify, market rules,
    place limit/stop/bracket with the same Order fields ib_async sends, modify, cancel, error->status like ib_async).
    Untested against a gateway. Next: a recording fake gateway in Python (pb2 classes in ib_async/_pb) that both
    IBKRBroker and the Rust client connect to; compare decoded requests (MessageToDict).
  * `crates/bots/src/pyjson.rs` (Python json.dumps byte-exact) + `common.rs` (root, NL clock with DST, files,
    BotLock, pid_alive, spawn_detached, .env reader that never prints, curl.exe HTTP, Telegram). Unit test
    `pyjson::like_python` FAILS on `round(0.125, 2)`: Rust's `{:.2}` is not half-even on exact ties; fix `round()`.
  * bots/Cargo.toml now depends on broker/backtest/decide/signals; workspace builds.
  Next steps, in order: bot.rs (sync_fills, run_evening, run_morning, needed_keys, session_day, write_watchlist,
  connect + golive locks, fills-while-off fallback: pending order with no execution but broker position delta =
  filled qty), then data bot (Yahoo v8 chart via curl, auto_adjust like yfinance 1.8), scanner, watchdog, review,
  radar, scout/lab (+ `tb sleeves`/`tb history --gate` text output identical to Python's for the scout parser), live
  executor, tick runner, `tb` binary, dashboard (std TcpListener; /api/* via pyjson), parity tests, cut-over.
  Design facts: no TLS crates (windows-gnu, no C toolchain): HTTP = C:\Windows\System32\curl.exe with config on stdin.
  IBKR client id = the same .env IBKR_CLIENT_ID, so Rust can modify/cancel the Python bot's resting orders.
- 2026-12-14 ~06:20-08:00 (scheduled run): finished and committed the interrupted WIP (dfb89b9): pyjson round
  fixed (and its wrong test expectation: Python escapes "é"), all Python-style formatting moved to
  `tradecore::pyfmt` (half-even on exact ties; Rust's own formatter broke ties the other way, seen on a repr of
  131.720001220703125 and on `.2f` of 88.125). New `bots::bot` (trader, fill check, trim, watchlist, needed/broker
  keys, session_day, missed_fills) + `tc bot-sim | bot-call | watchlist`; 3 new parity tests. 77 parity tests and
  the full Python suite (188 passed, 4 skipped) green.
  Exact next step: `tb` binary in crates/bots (src/bot.py main(): cmd parsing, time gates with EXIT_NOT_YET,
  RunLock on logs/bot.lock (1 h stale, 180 s wait), live_panel / fx_rates(cached) from data/live, connect():
  offline FakeBroker built from state exactly like Python + paper/live gate (live -> refuse; Rust never opens
  live), runs.jsonl line, phone message texts, save_state via .tmp). Parity: run `python -m src.bot <cmd>
  --dry-run --offline --cached --asof <day>` vs `tb` the same way in a temp copy of the project root (config +
  data/live copied; never the real logs/), compare SUMMARY line and runs.jsonl (minus "at"). Call missed_fills
  only with the IBKR broker (phase 8), never offline.
- 2026-12-14 ~08:20-09:20 (scheduled run): phase 6 continued. New `bots::cli` + `src/bin/tb.rs` (the bot program,
  = python -m src.bot, all 9 commands, offline fake account like connect(), IBKR / live refused for now),
  `tick::tick_main` (`tb tick`, = python -m src.tick: runner, timeouts, status files, alerts) and `bots::scanner`
  (`tb scanner eu|us`). common::notify gained `TB_NOTIFY_LOG`. 6 new parity tests (bot program dry runs x2, other
  commands, scheduler runner over a simulated Monday, scanner x2), all green; full Python suite green.
  Known gap, not covered by a test: Python's run_evening gets the whole panel, Rust's the panel cut at the session
  day. They differ only when the panel has rows after the session day (us_evening with `now` / `--asof` / the
  scanner on a US holiday while an Amsterdam-listed US-book ticker such as ASML traded): Python would then call a
  held ASML "stale" and stop; Rust would trade. Decide at the cut-over whether to mirror Python (pass the full panel
  for the stale check) — mirroring is the parity default.
  Exact next step: port src/bots/live.py's `HEART`, `alive`, `markets_open` (read-only helpers), then the watchdog
  (`tb watchdog [--offline]`, parity on the --offline path in temp homes with made-up data_status.json /
  bots/state.json / lock files / PAUSE, TB_NOW fixed — Python side in-process with now_nl monkeypatched like
  `_tick_py`), then review.
- 2026-12-14 ~09:50-10:30 (side session): phase 8, the IBKR client. `crates/broker` (Broker trait, FakeBroker,
  `pb` protobuf codec, `ibkr` = TWS API client at server versions 226-228, ib_async's startup and order fields),
  `tests/fake_gateway.py` (recording fake IB Gateway on 127.0.0.1, pb2 classes from ib_async), `tc ibkr`, and
  `cli::connect_with` (paper via .env, never printed; live still refused). The guard reconciles fills that happened
  while no bot ran (`bot::missed_fills`, IBKR only). Tests: phase-8 client parity (every request byte-identical to
  ib_async's, client id aside), read-only view, and `tb morning` end to end on the fake gateway (fills-while-off,
  ended order, stop moved under the fill).
  Real paper gateway, READ-ONLY (`tb ibkr-snapshot 6` vs IBKRBroker(readonly, +7), no orders): positions (4), other
  positions (0), open orders (17) identical. Executions: Rust asks for 7 days (`EXEC_DAYS`), ib_async for today
  only; today's 6 match exactly, Rust also sees 5 older ones. Kept on purpose: sync_fills books total - filled, so
  the wider view is safe, and it books fills of a day no bot ran at their real price. FOR THE USER: Python's
  today-only view means a day with no bot run loses those executions (they become "ended 0/N"); the Friday
  2026-12-11 orders DID fill at the 2026-12-14 09:00 open (IGLN 529, SAN 46, WKL 48, RAND 109) with no bot on.
  Exact next step: live executor (`tb live`), then the remaining phase-6 bots, then the dashboard (phase 7).
- 2026-12-14 ~10:30-11:30 (side session): `bots::live` (tb live [--start | --cycle-offline]; TB_LIVE_OPENS test hook
  for the 1-minute opens), `bots::watchdog`, `bots::review`, `bots::yahoo` + `bots::data_bot` (TB_YAHOO_DIR test
  hook = recorded chart answers; `tb yahoo <folder> <start> key=symbol...` for tests), `cli::download` now real
  (Yahoo). tick::command runs src.bots.live / watchdog / review / data_bot as tb. Parity tests for each (see
  docs/RUST_PORT.md Status). FOR THE USER (Python bugs, replicated): live.py `open_time()` only treats the book named
  "us" as a 15:30 market, so us_rs / sp_rs orders count as 09:00 orders: the executor connects for them all morning
  and their gap retry runs 09:05-10:00, before the US open, and ends "skipped" (no retry ever happens for them).
  Flaky (Python side only): yfinance's threaded batch once dropped a ticker (CSX) while the machine was busy running
  the full parity file; reruns pass.
  Exact next step: radar (`tb radar`, src/bots/radar.py), retire runner, scout, lab, then the dashboard (phase 7).
- 2026-12-14 ~11:30-13:00 (side session): phase 6 finished and phase 7 done. `bots::radar`, `bots::retire::main`
  (+ AutoLock / write_auto / retire_book: the src/config.py write path), `bots::scout` (+ add_auto_book),
  `bots::lab` (tick only), `common::csv_dicts` (csv.DictReader), `yahoo::last_price` (fast_info.last_price).
  tick::command runs every bot as tb now; the research jobs those bots start (src.sleeves, src.history --gate --lock,
  src.bots.lab run) stay Python on purpose (studies, not the trading loop). `crates/dashboard`: `tbdash [port]`
  (+ windowless `tbdashw`), `tbw` = windowless tb for Task Scheduler. Parity tests: radar 2, retire runner 2,
  scout 7, lab tick 5, dashboard 3 (every endpoint + POST writes, byte-identical). Python's positions diff comes
  from a set (order random per process): Rust sorts it; the watchdog test compares the dict items sorted
  (that was the "flaky" watchdog failure). pandas rolling var / ewm(span) / CPython 3.12 sum() checked bit for bit.
  Full suite run (before the dashboard): all green except 2 load flakes (tc.exe locked by a concurrent cargo build;
  yfinance's threaded batch dropping SGO on the Python side); both pass on rerun.
  `rust/cutover.ps1 -Check | -Switch | -Rollback` written (see docs/RUST_PORT.md "Rollback").
  Exact next step: the cut-over, after 22:00 NL (or a weekend), in an interactive session, AFTER session
  local_ba434ad5 confirms the timing (step 0 above): `powershell -ExecutionPolicy Bypass -File rust\cutover.ps1
  -Switch`. Note the Python tick task is already disabled (user's choice): switching turns the bot ON again, in
  Rust. Its first guard run books the Friday fills from IBKR's executions (7-day window).
- 2026-12-14 11:50 SWITCHED TO RUST (user: "do the switch right now", during market hours: `cutover.ps1 -Switch
  -Force`). Tasks "Trading-new bot tick (Rust)" (tbw tick) and "Trading-new dashboard (Rust)" (tbdashw 8766) on;
  the Python tasks disabled (kept). Bug found on the first real tick: the detached live executor inherited the tick's
  capture pipes, so the tick hung (Python avoids it with close_fds=True). Fixed in `common::spawn_detached`
  (clears the inherit flag of the std handles) + test_detached_job_does_not_hold_the_schedulers_pipes. After the fix:
  tick in 5 s, all bots exit 0, watchdog "10 ok"; Friday's 4 EU fills booked at the 09:00 prices; 7 US orders open
  for the 15:30 open. Rollback: `powershell -ExecutionPolicy Bypass -File rust\cutover.ps1 -Rollback`.
