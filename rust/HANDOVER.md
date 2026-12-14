# Rust port: hand-over log (read first, update before you stop)

Each work session (interactive or the scheduled "rust-port-continue" task) reads this file first, carries on with
the next unchecked step, and appends what it did + what is next before it ends. Plan and status: `docs/RUST_PORT.md`.

## Where things stand
- Phases 1-5 done and committed (see Log): tradecore, signals, backtest (sleeves, core engine, run_core lock,
  account, portfolio, history core test), decide.
- Phase 6 started (committed): `rust/crates/bots` = registry, scheduler decisions (`tick::due`, `market_open`,
  `acts_now`, `downtime` with Amsterdam DST), retire `results_for` / `verdict` / dry-run lines; `tc tick | retire`;
  14 parity tests green. Still to do in phase 6: the scheduler's runner loop (status files, timeouts, alerts), the
  scanner's watchlist,
  review digest, scout/lab (these write logs/ and config/auto_books.toml: Rust must write to a temp root in tests,
  never the real logs/ or config/ while the Python bot runs). The data bot downloads from Yahoo: port last in phase 6.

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

## Facts found (don't re-derive)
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
