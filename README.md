# trade-ai

A daily-bar algorithmic trading system for an **Interactive Brokers paper account**, built for an EU (Dutch)
retail investor. It researches trading rules honestly, trades the ones that survive, and runs itself on a
schedule. A local dashboard shows what it's doing.

> **Not financial advice.** This is a personal research and engineering project. It trades a **paper** (simulated)
> account by default. Backtests are not guarantees: the stock baskets use today's index members (survivorship
> bias), so the results lean optimistic.

## What it does

- **Decides once a day, after the close.** Signals come from the day's closing prices; orders fill at the next open.
  The EU/UK run is at 18:15 and the US run at 22:15 (Netherlands time).
- **Splits its money into books**, each running one rule:

  | Book | What it holds | Rule |
  |---|---|---|
  | Core (40%) | Nasdaq-100 UCITS ETF, or gold when the Nasdaq-100 is below its 200-day average | trend switch |
  | ETF sleeve | up to 2 UCITS ETFs | breakout (new 50-day high in an uptrend) |
  | US relative strength | up to 5 Nasdaq-100 stocks | strongest 10% by 6-month return, in a clean uptrend |
  | S&P 500 relative strength | up to 4 S&P 500 stocks | same rule on the S&P 500 |
  | EU relative strength | up to 3 large EU stocks | same rule on EU large caps |

- **Every buy carries its stop-loss** at the broker (a bracket order).
- **Retires rules that stop working, and searches for replacements.** A retire bot re-checks every rule nightly. An
  algo lab tests new rule ideas built from fixed building blocks every 30 minutes, and a scout proposes rules for
  your approval.

## How a rule earns its place

Every rule, whether written by hand, proposed by the scout or found by the algo lab, has to pass all of these.
Nothing is tuned to pass.

| Step | Data | Guards against |
|---|---|---|
| Training | 2022–2024 | the rule simply doesn't work |
| Neighbours | 2022–2024, one setting moved at a time | a lucky exact setting |
| Luck check (algo lab) | t-statistic vs 2 + √(2 ln N), N = ideas tried | passing only because many ideas were tried |
| History test | 2015–2021, year by year | a rule made for recent markets, or carried by one lucky year |
| Locked test | 2025 onward, **run once** | everything above failing on unseen, recent data |

A **whole-account backtest** (`src/portfolio.py`) then simulates the live mix together: shared cash, priorities,
realistic fills (gaps the bot wouldn't chase are skipped), costs, stops, the daily-loss block and the drawdown
brake. Allocations are only ever chosen on 2015–2024; 2025 onward is for information.

## Safety

- **Paper by default.** In paper mode, orders can only go to a `DU…` paper account.
- **Live trading is off.** It needs five locks, all opened by the account owner: `[broker] mode = "live"`, the live
  connection in `.env`, a `LIVE_ARMED` file with the live account id, a passed paper "Ready for real money?"
  scorecard, and a capital cap (`[live] max_capital_usd`). `python -m src.golive status` lists the closed locks.
- Risk limits only ever make the bot do less:
  - IBKR positions must match the books before any order.
  - No trading on old prices, and none on a ticker whose latest bar looks broken.
  - A daily-loss stop, and a drawdown brake (no new buys 15% or more below the peak).
  - A per-order backstop.
  - EU retail rules respected: UCITS ETFs only, no US-listed ETFs.

## Project layout

```
config/settings.toml     your settings: windows, costs, rules, books, risk, broker, bot times
config/universe.toml     every ticker (Yahoo symbol + IBKR contract) and the research basket lists
config/auto_books.toml   books added or retired by the bots (written only through src/config.py)
src/signals.py           every trading rule (the only place rules live; backtest and bot share it)
src/backtest.py          engine: next-open fills, costs, look-ahead guard
src/sleeves.py           rule funnel per basket + one-time locked test
src/history.py           2015-2021 history test
src/portfolio.py         whole-account backtest of the live mix
src/decide.py            tonight's orders (same rules and order as the backtests)
src/bot.py, broker.py    trader / guard, IBKR connection (paper) and a fake broker for tests
src/golive.py            the five live-trading locks
src/bots/                Python research jobs the Rust bots start (algo lab run, retire verdicts)
rust/                    the running app: scheduler and every bot (tb.exe), dashboard server (tbdash.exe)
dashboard/bot.html       the dashboard page, served by tbdash on http://127.0.0.1:8766
docs/                    HOW_IT_WORKS.md (plain language), ARCHITECTURE.md (processes, writers, safety layers)
tests/                   backtester, rules, bots, guards, live locks
```

## Setup

Requirements: Python 3.12, an Interactive Brokers **paper** account with IB Gateway (or TWS), Windows for the
scheduler.

```powershell
python -m venv "$env:USERPROFILE\.venvs\trading-new"
& "$env:USERPROFILE\.venvs\trading-new\Scripts\python.exe" -m pip install -r requirements.txt
Copy-Item .env.example .env        # then fill in .env by hand; never commit it
```

`.env` holds the IB Gateway host/port/client id and, optionally, a Telegram bot token for phone alerts.
It is in `.gitignore` and must never be shared.

## Running it

```powershell
$py = "$env:USERPROFILE\.venvs\trading-new\Scripts\python.exe"
& $py -m pytest -q                              # tests first: planted edge, pure noise, look-ahead guard
& $py -m src.sleeves --basket nasdaq100 --brief # train every rule on a basket (2022-2024)
& $py -m src.history --download                 # long price history for the history test
& $py -m src.history                            # 2015-2021 history test, every strategy
& $py -m src.portfolio --compare                # whole-account backtest of the live mix
rust\target\release\tb.exe tick --list          # every scheduled bot, its window and today's result
rust\target\release\tbdash.exe 8766             # the dashboard (normally its own Windows task)
& $py -m src.golive status                      # live-trading locks (off by default)
```

Price data, results, logs and reports are generated locally and are not part of the repository.

## License

No license has been chosen yet: all rights reserved by the author.
