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
| 8 | broker: IBKR paper client, guard, trader, live executor, watchdog | one week shadowing the Python bot on paper; then switch |

## Status

- 2026-12-12: plan written. **The Python bot keeps running the whole time** (user: "don't let the app shut down");
  Rust replaces each part only after its parity test passes, and the Python code is kept.
- Toolchain: rustup, stable, `x86_64-pc-windows-gnu` (no Visual Studio needed). Avoid crate features that need
  Windows import libraries (`dlltool`), e.g. chrono's `clock`: use `default-features = false`.
- **Phase 1 done:** `rust/crates/tradecore` (config merge + CSV panels) and the `tc` tool. Parity:
  `tests/test_rust_parity.py` (merged settings identical; panels identical value by value, inner/outer, raw/long).
- Build: `cd rust; cargo build --release` (PATH needs `%USERPROFILE%\.cargo\bin`). Next: phase 2 (signals).
