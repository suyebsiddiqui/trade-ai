# Rust port: hand-over log (read first, update before you stop)

Each work session (interactive or the scheduled "rust-port-continue" task) reads this file first, carries on with
the next unchecked step, and appends what it did + what is next before it ends. Plan and status: `docs/RUST_PORT.md`.

## Where things stand
- Phase 1 done (50007dc). Phase 2 done. Phase 3 sleeve part done (simulate/stats/funnel/history gate/locked test).
  Both committed 2026-12-14 in 25b450a.
- Next: rest of phase 3 = `src/backtest.py run()` (core engine: weights -> equity, `_trades`, `metrics`) and
  `src/run_core.py` core locked test (results/lock/core_trend_MA200.json format; refuses repeats; temp folder only).
  Then phase 4 (`src/portfolio.py`, and `src/account.py` which the history core test uses).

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
- toml crate sorts keys unless the `preserve_order` feature is on; `books()` order is priority, so enable it
  before phase 5 (phase 1 parity compares sorted JSON, so it is unaffected).
- Look-ahead guard: Python picks days with numpy `default_rng(7).choice`. Rust takes explicit picks (the parity test
  passes numpy's picks) and otherwise uses its own deterministic picks; the guard's verdict is what must match.
- `config/lab_ideas.json` does not exist yet (LAB_IDEAS empty), but port `combo` fully: the lab may create it.

## Log
- 2026-12-12: phase 2 started (num.rs). Scheduled task created to keep the port going across usage-limit resets.
- 2026-12-14: phase 2 finished (lib.rs, tc moved to crates/parity, `tc signals|core|guard`, 13 parity tests).
  Phase 3 sleeve part: crates/backtest + `tc trades|funnel|lock|history-gate`, 11 parity tests. All 28 parity tests
  and the full Python suite pass. Committed 25b450a. Next step: `src/backtest.py run()` + run_core locked test in Rust.
