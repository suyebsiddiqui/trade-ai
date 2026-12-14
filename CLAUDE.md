# Trading-new: house rules

Daily-bar algo trading system for an **IBKR paper account**, built from Netherlands (EU retail).
Structure follows the "Alpha" framework: Architecture → Logic → Proof → Harness → Adapt.

## Settings
All tunable values live in `config/settings.toml`; tickers (Yahoo + IBKR contract) and research lists in `config/universe.toml`; books the scout/lab add in `config/auto_books.toml` (written only via `src/config.py`). `load_settings()` merges the three (a key in two files is an error). Code reads them from there; never hard-code a ticker, date or cost. See `docs/ARCHITECTURE.md` for processes, writers and safety layers.
All bot times are **Netherlands time** (`bot.timezone = "Europe/Amsterdam"`): market 09:00–17:30, morning check 09:15, evening run 18:15.
US stocks trade 15:30–22:00 NL: afternoon fill/stop check 15:45, US evening run 22:15.
Books in `logs/state.json`: `core` (40%), `sleeve` (ETF breakout, 2 x 10%), `us_rs` (Nasdaq-100 relative strength, 5 x 6%), `eu_rs` (EU large caps relative strength, 3 x 5%), `sp_rs` (S&P 500 relative strength, 4 x 5%). Retired 2026-12-12 (`[[retired]]` in auto_books.toml, exits still run): `us` breakout (adds nothing in the whole-account test), `eu` dip-buy, `sp500` breakout, `crypto`. `src/bots/retire.py` re-judges every book nightly ([retire]); a failure retires it and queues research for its basket. `src/portfolio.py` = whole-account backtest of the live mix (realistic fills); allocations are chosen on 2015-2024 only.
**Focus is the US market (user, 2026-12-11).** Rules tried for it: `rs_leader` passed training + lock (traded); `rsi2` failed training (dropped).
**Sizing (user decision 2026-12-11): the tested sizing** (core 70%, ETF slots 10%, stock slots 5%). The 1% per-buy rule of 2026-12-09 was dropped: it kept ~95% in cash (0.4%/yr vs 13.9%/yr, 2022-24 training). `risk.max_order_weight` (75%) stays as a backstop against a runaway order, enforced in decide.py and as a hard gate in risk_check.
**Evening review** (`rust/crates/bots/src/review.rs`, 23:30 weekdays): read-only daily digest to the phone + `reports/review/<day>.md`.
`[equity.sp500]` is watch only (`trade = false`): it failed the training funnel.
Stock sleeves (`[equity.*]`) only use idle cash: `bot.max_gross` caps the whole account; core and ETF sleeve go first.

## Rules for every change
1. **Never open, print, log or edit `.env`.** It holds IBKR connection details and Telegram tokens. Use `.env.example` for the shape.
2. **Paper by default; live only when the user opens all five locks** (user decision 2026-12-12, `src/golive.py`):
   `[broker] mode = "live"`, `.env` IBKR_LIVE_PORT + IBKR_LIVE_ACCOUNT (never DU...), a `LIVE_ARMED` file with that account id,
   the paper readiness scorecard passed, and sizing capped at `[live] max_capital_usd` (1,000 USD). In paper mode no order
   may go anywhere but a `DU...` account. Claude never opens these locks, never switches to live and never runs live trades.
3. **One source of signals.** Strategy rules live in `src/signals.py` only. The backtest and the live bot both import from it.
4. **Signal at close, trade at next open.** A signal computed from day *t* data fills at day *t+1* open. No exceptions.
5. **Costs always on.** Use `costs.cost_per_side` from settings in every backtest.
6. **Train vs locked test.** Choose assets, rules and settings using the training window only. The locked window (`windows.lock_start` onward) runs once per strategy. Its result is written to `results/lock/` and the run refuses to repeat unless `--force` is passed. A failed locked test removes the strategy; it is never tuned to pass.
7. **Seven checks before a strategy is accepted:** costs, next-open fills, recent data (2022+), locked test, return per drawdown, enough trades, neighbors also work.
8. **Test the tester.** `pytest` must pass (planted edge, pure noise, look-ahead guard) before trusting any backtest.
9. **No rule changes because of one bad week.**
10. **EU retail constraint:** US-listed ETFs (SPY, QQQ, GLD…) can't be bought; use UCITS equivalents (CSPX, CNDX, IGLN…).

## Layout
```
config/settings.toml   your settings: windows, costs, rules, books, risk, broker, bot times (only you edit it)
config/universe.toml   every ticker (Yahoo symbol + IBKR contract) and the research basket lists
config/auto_books.toml books added by the scout (after your Approve) and the algo lab
src/baskets.py         every basket (list, price folder, result suffix, run) in one place
src/data.py            download + cache daily bars (data/raw/*.csv)
src/signals.py         strategy rules (shared by backtest and bot)
src/backtest.py        engine: next-open fills, costs, metrics, look-ahead guard
src/run_core.py        core strategy study: train, neighbors, locked test
src/sleeves.py         sleeve funnel (basket per idea) + locked test
src/history.py         history test: every strategy on 2015-2021 (never used to choose anything), year by year;
                       prices in data/long/ (2013+); also the gate the scout and the algo lab apply before a locked test
src/account.py         whole account backtest: core 70% + 3 breakout slots
src/decide.py          tonight's decisions for the live bot (same rules/order as account.py)
src/broker.py          IBKRBroker (paper) + FakeBroker (tests, offline dry runs)
src/bot.py             Python trader/guard, kept only because the research code imports it (Rust runs the trader)
src/bots/              Python research jobs Rust starts: lab.py (algo lab run) + retire.py (its verdicts)
rust/                  the running app since 2026-12-14: crates/bots (tb.exe: scheduler, data bot, scanner, trader,
                       guard, live executor, watchdog, review, radar, scout, lab tick, retire), crates/dashboard (tbdash.exe);
                       Rust ports of signals/backtest/decide must stay identical to the Python ones (tests/test_rust_parity.py)
docs/HOW_IT_WORKS.md   plain-language overview of the bots, books and safety rules
docs/ARCHITECTURE.md   layers, processes, who writes which file, safety layers, how to add a rule/basket/bot
src/company.py         company profiles for the dashboard's stock page (Yahoo, cached 30 days in data/company/; display only)
src/notify.py          Telegram phone alerts (token + chat id in .env)
rust\cutover.ps1       switched the Windows tasks to Rust ("Trading-new bot tick (Rust)" every 15 min, "Trading-new dashboard (Rust)");
                       rollback: git checkout a4c3e5d -- src dashboard tests, then rust\cutover.ps1 -Rollback
tests/                 backtester, sleeve, account and bot checks
logs/state.json        what the bot thinks it owns (bot book: cash, core, sleeves, pending orders)
PAUSE                  if this file exists: no new sleeve trades (core + exits still run)
results/ reports/ logs/
```

## Environment
Python venv lives outside OneDrive to avoid syncing thousands of files:
`%USERPROFILE%\.venvs\trading-new\Scripts\python.exe`
Run: `& "$env:USERPROFILE\.venvs\trading-new\Scripts\python.exe" -m pytest` (from the project folder; quiet output via `pytest.ini`).
Study scripts (`src.run_core`, `src.sleeves`, `src.account`) take `--brief`: prefer it; full tables are still saved to `results/`.
