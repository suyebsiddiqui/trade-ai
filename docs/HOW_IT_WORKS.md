# How the trading bot works

A plain-language tour. The bot trades an **IBKR paper account** (no real money) from this PC.
Dashboard: <http://127.0.0.1:8766>. All times are Netherlands time.

## 1. The money and the "books"

The paper account holds about 1 million; the bot manages its own **100,000 USD slice** of it
(`project.starting_cash`). What it owns is split into books:

| Book | What it holds | Rule (in `src/signals.py`) |
|---|---|---|
| **Core** (40%) | Nasdaq-100 ETF (CNDX) while it is above its 200-day average, gold (IGLN) otherwise | trend switch |
| **ETF sleeve** (2 x 10%) | up to 2 UCITS ETFs | breakout: new 50-day high in an uptrend; out below the 20-day average, 10% stop, 60 days max |
| **US relative strength** (5 x 6%) | up to 5 Nasdaq-100 stocks | the strongest 10% by 6-month return in a clean uptrend; out when it leaves the top 30% or falls below its 50-day average; 12% stop, 90 days max (added 11 Dec) |
| **US breakout** (4 x 6%) | up to 4 Nasdaq-100 stocks | same breakout rule as the ETF sleeve |
| **EU stocks** | watched only since 11 Dec (locked test about break-even) | dip-buy: 4% fall in 5 days in an uptrend |
| S&P 500 | **watched only**, never traded (failed the training test) | breakout signals shown on the dashboard |

Every rule was chosen on 2022–2024 data and then checked **once** on 2025+ data it had never seen.

## 2. The bots

Each bot is a small program with one job (`src/bots/`). The **scheduler** (`src/tick.py`), started by Windows
Task Scheduler every 15 minutes, runs the ones that are due (every 15 min while EU/UK or US
is open, 09:00-22:00 NL on weekdays; only on :00 and :30 otherwise), one after another.

```
 09:15  Guard (EU/UK)   records fills from the 09:00 open, places stop-losses at IBKR
 15:45  Guard (US)      same after the 15:30 US open
 18:15  Data bot  ->  Scanner  ->  Trader      (EU/UK, after the 17:30 close)
 22:15  Data bot  ->  Scanner  ->  Trader      (US, after the 22:00 close)
 08:45-23:45 every 15 min in market hours (30 otherwise): Watchdog (read-only health checks)
```

| Bot | Program | Touches IBKR? |
|---|---|---|
| Data bot | `python -m src.bots.data_bot eu\|us`: downloads prices in batches (about 25 s for 550 tickers) | no |
| Scanner | `python -m src.bots.scanner eu\|us`: watchlist + **tonight's plan** (a dry run of the trader) | no |
| Trader | `python -m src.bot evening\|us-evening --cached`: checks IBKR matches the books, decides, sends orders | yes |
| Guard | `python -m src.bot morning`: records fills, places / repairs stop-losses | yes |
| Live executor | `python -m src.bots.live`: always on 09:00-22:00 NL; every 60 s records fills, sets each new stop under its real fill price, retries a buy that missed the open by a gap (once, max 2% chase, 1% rule) | yes, only when something can happen |
| Watchdog | `python -m src.bots.watchdog`: positions match, stops in place, data arrived, no bot failed | read-only |

Useful commands (from the project folder, with the venv's python):

```
python -m src.tick --list            every bot, its window and today's result
python -m src.tick --run watchdog    run one bot now
python -m src.bot pause | resume     stop / allow new sleeve buys
```

Bot results: `logs/bots/state.json` (latest) and `logs/bots/history.jsonl` (every run).

## 3. Safety rules (they can only make the bot do less)

* Paper only: refuses to run unless `broker.mode = "paper"` and the account id starts with `DU`.
* **No single buy above 75% of the bot's money** (`risk.max_order_weight`): a backstop against a runaway order.
  Normal buys follow the tested sizing (core 70%, ETF slots 10%, stock slots 5%). The 1% rule of 9 Dec was dropped
  on 11 Dec: it kept ~95% of the money in cash.
* Never more than 100% invested (no borrowing); stocks only use idle cash.
* Account down 3% in a day: no new sleeve buys that night. Down 5%: the `PAUSE` file is created.
* Limit orders at most 0.5% from the last price (`bot.limit_collar`).
* IBKR's positions must equal the books before any order; any difference stops the trader.
* No bar for today = no trading (never on old prices).
* Every sleeve buy goes to IBKR together with its stop-loss (a bracket order): the stop is live the moment the
  buy fills, and the guard then moves it to exactly 10% (EU stocks 8%) under the real fill price.

## 4. When something goes wrong

* The **Health** panel and the phone (once Telegram is set up in `.env`) say what is wrong.
* "Positions don't match": compare the dashboard's Positions with the IBKR app; trades made by hand in the
  paper account must be undone or recorded before the trader will run again.
* A bot shows **FAILED**: the "What it reported" column has its last line; `logs/bot.log` has the details.
  The scheduler retries on the next tick.
