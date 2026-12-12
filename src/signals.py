"""Strategy rules. The ONLY place rules live: the backtest and the live bot both import from here.

Every signal function takes a price panel ({'open','high','low','close','volume'} -> DataFrame)
and returns target weights (DataFrame, same dates, one column per asset) decided at that day's
close. The backtester fills them at the next day's open.
"""
from __future__ import annotations

import pandas as pd


def _own(c: pd.Series) -> pd.Series:
    """A ticker's own bars. Averages are computed on these, so a day with no bar (missing data,
    or before the ETF existed) never breaks a rolling window."""
    return c.dropna()


def trend_switch(panel: dict[str, pd.DataFrame], risk: str, safe: str, ma_days: int) -> pd.DataFrame:
    """Hold `risk` while its close is above its `ma_days` simple moving average, otherwise hold `safe`.
    Days before the average exists hold nothing. A day with no bar keeps the previous decision."""
    close = panel["close"]
    c = _own(close[risk])
    ma = c.rolling(ma_days, min_periods=ma_days).mean()
    above = (c > ma).astype(float).reindex(close.index).ffill().fillna(0.0) > 0
    ready = ma.notna().astype(float).reindex(close.index).ffill().fillna(0.0) > 0
    w = pd.DataFrame(0.0, index=close.index, columns=close.columns)
    w.loc[ready & above, risk] = 1.0
    w.loc[ready & ~above, safe] = 1.0
    return w


# ---------------------------------------------------------------- sleeves
# A sleeve rule works on one ticker and returns a DataFrame with two columns, decided at the close:
#   entry = 1 -> buy at the next open      exit = 1 -> sell at the next open
# Stop-loss and max holding days are trade management, applied by src/sleeves.py.

def dip_buy(panel: dict[str, pd.DataFrame], ticker: str, drop: float = 0.04, lookback: int = 5,
            trend_ma: int = 200, exit_ma: int = 5) -> pd.DataFrame:
    """Mean reversion: in an uptrend (close above its trend MA), buy when the close has fallen at least
    `drop` over `lookback` days. Sell when the close gets back above its `exit_ma`-day average."""
    idx = panel["close"].index
    c = _own(panel["close"][ticker])
    trend = c.rolling(trend_ma, min_periods=trend_ma).mean()
    fell = c / c.shift(lookback) - 1.0 <= -drop
    entry = (c > trend) & fell
    exit_ = c > c.rolling(exit_ma, min_periods=exit_ma).mean()
    return _on(idx, entry, exit_)


def breakout(panel: dict[str, pd.DataFrame], ticker: str, high_days: int = 50, trend_ma: int = 200,
             exit_ma: int = 20) -> pd.DataFrame:
    """Momentum: buy a close at a new `high_days` high while above the trend MA.
    Sell when the close drops below its `exit_ma`-day average."""
    idx = panel["close"].index
    c = _own(panel["close"][ticker])
    trend = c.rolling(trend_ma, min_periods=trend_ma).mean()
    new_high = c >= c.rolling(high_days, min_periods=high_days).max()
    entry = new_high & (c > trend)
    exit_ = c < c.rolling(exit_ma, min_periods=exit_ma).mean()
    return _on(idx, entry, exit_)


def _rsi(c: pd.Series, n: int) -> pd.Series:
    """Wilder's RSI on a ticker's own closes."""
    d = c.diff()
    up = d.clip(lower=0).ewm(alpha=1 / n, adjust=False, min_periods=n).mean()
    dn = (-d.clip(upper=0)).ewm(alpha=1 / n, adjust=False, min_periods=n).mean()
    return 100 - 100 / (1 + up / dn.replace(0, float("nan")))


def rsi2(panel: dict[str, pd.DataFrame], ticker: str, buy_below: float = 10, rsi_days: int = 2,
         trend_ma: int = 200, exit_ma: int = 5) -> pd.DataFrame:
    """Short swing (fixed 2026-12-11, before any test): in an uptrend (close above its 200-day average) buy when
    the 2-day RSI closes below `buy_below` (a sharp, short dip). Sell when the close gets back above its
    `exit_ma`-day average. Typical hold: 2-5 days."""
    idx = panel["close"].index
    c = _own(panel["close"][ticker])
    trend = c.rolling(trend_ma, min_periods=trend_ma).mean()
    entry = (c > trend) & (_rsi(c, rsi_days) < buy_below)
    exit_ = c > c.rolling(exit_ma, min_periods=exit_ma).mean()
    return _on(idx, entry, exit_)


_RANK_CACHE: dict = {}


def _mom_rank(panel: dict[str, pd.DataFrame], days: int) -> pd.DataFrame:
    """Percentile rank (0..1, 1 = strongest) of each ticker's `days`-day return among the panel's tickers that
    have a price that day. Computed once per panel."""
    close = panel["close"]
    hit = _RANK_CACHE.get(days)
    if hit is None or hit[0] is not close:      # keyed on the object itself (an id() could be reused)
        ret = pd.DataFrame({t: (c := _own(close[t])) / c.shift(days) - 1.0 for t in close.columns}).reindex(close.index)
        _RANK_CACHE.clear()
        _RANK_CACHE[days] = (close, ret.rank(axis=1, pct=True))
    return _RANK_CACHE[days][1]


def rs_leader(panel: dict[str, pd.DataFrame], ticker: str, mom_days: int = 126, top: float = 0.10,
              keep: float = 0.30, fast_ma: int = 50, trend_ma: int = 200) -> pd.DataFrame:
    """Relative strength (fixed 2026-12-11, before any test): buy a stock whose `mom_days`-day return is in the
    top `top` of its basket while it is in a clean uptrend (close above the 50-day, 50-day above the 200-day).
    Sell when it drops out of the top `keep` of the basket or closes below its 50-day average.
    Needs the whole basket in the panel (the rank is across the basket)."""
    idx = panel["close"].index
    c = _own(panel["close"][ticker])
    fast = c.rolling(fast_ma, min_periods=fast_ma).mean()
    slow = c.rolling(trend_ma, min_periods=trend_ma).mean()
    rank = _mom_rank(panel, mom_days)[ticker].reindex(c.index)
    entry = (rank >= 1 - top) & (c > fast) & (fast > slow)
    exit_ = (rank < 1 - keep) | (c < fast)
    return _on(idx, entry, exit_)


def trend_hold(panel: dict[str, pd.DataFrame], ticker: str, slow: int = 200, fast: int = 50) -> pd.DataFrame:
    """Slow trend-following (fixed 2026-12-12, before any test; meant for metals): hold while the close is above its
    `slow`-day average and the `fast`-day average is above the `slow`-day one. Sell when the close drops below the
    `slow`-day average. Typical hold: months."""
    idx = panel["close"].index
    c = _own(panel["close"][ticker])
    s_ma = c.rolling(slow, min_periods=slow).mean()
    f_ma = c.rolling(fast, min_periods=fast).mean()
    return _on(idx, (c > s_ma) & (f_ma > s_ma), c < s_ma)


def _on(idx, entry: pd.Series, exit_: pd.Series) -> pd.DataFrame:
    """Put a ticker's signals back on the shared calendar; no bar that day = no signal."""
    return pd.DataFrame({"entry": entry.astype(float).reindex(idx).fillna(0.0),
                         "exit": exit_.astype(float).reindex(idx).fillna(0.0)}, index=idx)


# name -> (rule, central settings, neighbors (one setting moved at a time), stop, max days held)
SLEEVE_IDEAS = {
    "dip_buy": (dip_buy, {"drop": 0.04, "lookback": 5, "exit_ma": 5},
                [{"drop": 0.03}, {"drop": 0.05}, {"lookback": 3}, {"lookback": 7}], 0.08, 10),
    "breakout": (breakout, {"high_days": 50, "exit_ma": 20},
                 [{"high_days": 40}, {"high_days": 60}, {"exit_ma": 15}, {"exit_ma": 25}], 0.10, 60),
    # added 2026-12-11 for the US sleeves, settings fixed before the first test (rule 6)
    "rsi2": (rsi2, {"buy_below": 10, "exit_ma": 5},
             [{"buy_below": 5}, {"buy_below": 15}, {"exit_ma": 3}, {"exit_ma": 10}], 0.08, 10),
    "rs_leader": (rs_leader, {"mom_days": 126, "top": 0.10, "keep": 0.30},
                  [{"mom_days": 90}, {"mom_days": 180}, {"top": 0.15}, {"keep": 0.40}], 0.12, 90),
    # added 2026-12-12 for precious metals, settings fixed before the first test
    "trend_hold": (trend_hold, {"slow": 200, "fast": 50},
                   [{"slow": 150}, {"slow": 250}, {"fast": 30}, {"fast": 100}], 0.15, 250),
}


# ---------------------------------------------------------------- algo lab (src/bots/lab.py)
# One rule family built from fixed building blocks. The lab picks a combination, tests it with the same funnel
# and gates, and only a combination that passes training AND its single locked test is stored in
# config/lab_ideas.json, which is loaded into LAB_IDEAS below. The logic itself lives only here (rule 3).

def combo(panel: dict[str, pd.DataFrame], ticker: str, trend_ma: int = 200, trig: str = "high", n: int = 50,
          drop: float = 0.05, look: int = 5, rsi_n: int = 2, rsi_below: float = 10, mom_days: int = 126,
          top: float = 0.1, fast: int = 50, slow: int = 200, exit: str = "below_ma", exit_ma: int = 20,
          keep: float = 0.3, near: float = 0.03, sq_days: int = 20, pb_ma: int = 20) -> pd.DataFrame:
    """Building blocks: [trend filter] + [entry trigger] -> [exit].
    trend_ma: hold only above this moving average (0 = no filter).
    trig: 'high' new n-day high · 'dip' fell `drop` in `look` days · 'rsi' rsi_n-day RSI below rsi_below ·
          'rank' mom_days return in the top `top` of the basket · 'cross' fast MA crosses above slow MA ·
          'near_high' within `near` of its 252-day high · 'squeeze' its sq_days-day range is the narrowest 20% of the
          past year and it closes at a new sq_days-day high · 'pullback' closes back above its pb_ma-day average after
          being below it in the last 5 days.
    exit: 'below_ma' close under the exit_ma average · 'above_ma' close over it (for dips) ·
          'rank_out' leaves the top `keep` of the basket (or closes under its 50-day average)."""
    idx = panel["close"].index
    c = _own(panel["close"][ticker])
    ok = c > c.rolling(trend_ma, min_periods=trend_ma).mean() if trend_ma else pd.Series(True, index=c.index)
    if trig == "high":
        t = c >= c.rolling(n, min_periods=n).max()
    elif trig == "dip":
        t = c / c.shift(look) - 1.0 <= -drop
    elif trig == "rsi":
        t = _rsi(c, rsi_n) < rsi_below
    elif trig == "rank":
        t = _mom_rank(panel, mom_days)[ticker].reindex(c.index) >= 1 - top
    elif trig == "cross":
        f, sl_ = c.rolling(fast, min_periods=fast).mean(), c.rolling(slow, min_periods=slow).mean()
        t = (f > sl_) & (f.shift(1) <= sl_.shift(1))
    elif trig == "near_high":
        t = c >= (1 - near) * c.rolling(252, min_periods=252).max()
    elif trig == "squeeze":
        rng = c.rolling(sq_days, min_periods=sq_days).max() / c.rolling(sq_days, min_periods=sq_days).min() - 1
        narrow = rng <= rng.rolling(252, min_periods=252).quantile(0.2)
        t = narrow.shift(1, fill_value=False) & (c >= c.rolling(sq_days, min_periods=sq_days).max())
    elif trig == "pullback":
        m = c.rolling(pb_ma, min_periods=pb_ma).mean()
        t = (c > m) & (c.shift(1) <= m.shift(1)) & ((c < m).rolling(5, min_periods=1).sum() > 0)
    else:
        raise ValueError(f"unknown trigger {trig}")
    ma = c.rolling(exit_ma, min_periods=exit_ma).mean()
    if exit == "below_ma":
        x = c < ma
    elif exit == "above_ma":
        x = c > ma
    elif exit == "rank_out":
        x = (_mom_rank(panel, mom_days)[ticker].reindex(c.index) < 1 - keep) | (c < c.rolling(50, min_periods=50).mean())
    else:
        raise ValueError(f"unknown exit {exit}")
    return _on(idx, ok & t, x)


def _load_lab() -> dict:
    import json
    from pathlib import Path
    f = Path(__file__).resolve().parent.parent / "config" / "lab_ideas.json"
    try:
        raw = json.loads(f.read_text(encoding="utf-8"))
    except (FileNotFoundError, json.JSONDecodeError):
        return {}
    return {k: (combo, v["params"], v["neighbors"], v["stop"], v["max_days"]) for k, v in raw.items()}


LAB_IDEAS = _load_lab()                       # rules the lab found and that passed training + their locked test
IDEAS = {**SLEEVE_IDEAS, **LAB_IDEAS}         # every rule a book may trade (lookups); SLEEVE_IDEAS = the curated list


def buy_and_hold(panel: dict[str, pd.DataFrame], asset: str) -> pd.DataFrame:
    close = panel["close"]
    w = pd.DataFrame(0.0, index=close.index, columns=close.columns)
    w[asset] = 1.0
    return w


# ---------------------------------------------------------------- intraday (hourly bars, one ticker)
# Rules fixed on 2026-12-09 BEFORE any intraday test was run. Input: one ticker's hourly bars (exchange time,
# columns Open/High/Low/Close, a bar is labelled by its start: 09:30 ... 15:30 New York). Output per bar,
# decided at that bar's CLOSE (filled at the next bar's open by src/intraday.py):
#   entry = 1 buy at the next bar's open      exit = 1 sell at the next bar's open
#   stop  = stop-loss price for a trade entered on this signal (NaN: use the idea's percentage stop)
# Every position is closed at the open of the day's last bar (never held overnight).

def _daily_trend(bars: pd.DataFrame, trend_ma: int) -> pd.Series:
    """Per bar: was YESTERDAY's daily close above its `trend_ma`-day average? (only finished days: no look-ahead)"""
    day = bars.index.normalize()
    close_d = bars["Close"].groupby(day).last()
    ok_d = (close_d > close_d.rolling(trend_ma, min_periods=trend_ma).mean()).shift(1, fill_value=False)
    return pd.Series(ok_d.reindex(day).to_numpy(), index=bars.index).astype(bool)


LAST_SIGNAL_BAR = "13:30"   # latest bar (New York start time) whose close may open a trade: the fill bar is then
                            # 14:30 and there is time before the forced exit at the 15:30 bar. Uses the clock, not
                            # "bars left today" (that would peek at bars that haven't happened yet).


def _bar_no(bars: pd.DataFrame) -> tuple[pd.Series, pd.Series]:
    """(number of the bar within its day so far: 0, 1, ...; may this bar's close still open a trade?)."""
    day = bars.index.normalize()
    n = pd.Series(1, index=bars.index).groupby(day).cumsum() - 1
    early = pd.Series(bars.index.strftime("%H:%M") <= LAST_SIGNAL_BAR, index=bars.index)
    return n, early


def orb(bars: pd.DataFrame, or_bars: int = 1, trend_ma: int = 50) -> pd.DataFrame:
    """Opening-range breakout: in a daily uptrend, buy when an hourly bar closes above the high of the first
    `or_bars` bars of the day. Stop = low of that opening range. One entry per day; flat before the close."""
    day = bars.index.normalize()
    n, early = _bar_no(bars)
    in_or = n < or_bars
    or_high = bars["High"].where(in_or).groupby(day).transform("max")
    or_low = bars["Low"].where(in_or).groupby(day).transform("min")
    brk = (~in_or) & (bars["Close"] > or_high) & _daily_trend(bars, trend_ma) & early
    first = brk & (brk.astype(int).groupby(day).cumsum() == 1)          # the day's first breakout only
    return pd.DataFrame({"entry": first.astype(float), "exit": 0.0,
                         "stop": or_low.where(first)}, index=bars.index)


def _rsi(c: pd.Series, n: int) -> pd.Series:
    d = c.diff()
    up = d.clip(lower=0).ewm(alpha=1 / n, adjust=False).mean()
    dn = (-d.clip(upper=0)).ewm(alpha=1 / n, adjust=False).mean()
    return 100 - 100 / (1 + up / dn.replace(0, float("nan")))


def rsi_dip(bars: pd.DataFrame, rsi_days: int = 2, buy_below: float = 10, sell_above: float = 70,
            trend_ma: int = 50) -> pd.DataFrame:
    """Intraday mean reversion: in a daily uptrend, buy when the hourly RSI(`rsi_days`) closes below `buy_below`;
    sell when it closes above `sell_above`. Percentage stop; flat before the close."""
    _, early = _bar_no(bars)
    r = _rsi(bars["Close"], rsi_days)
    entry = (r < buy_below) & _daily_trend(bars, trend_ma) & early
    return pd.DataFrame({"entry": entry.astype(float), "exit": (r > sell_above).astype(float),
                         "stop": float("nan")}, index=bars.index)


def gap_reversal(bars: pd.DataFrame, gap: float = 0.015, trend_ma: int = 50) -> pd.DataFrame:
    """Gap-down reversal (fixed 2026-12-09, before testing; the user's one extra intraday idea).
    In a daily uptrend, the day opens at least `gap` below yesterday's close and the first hourly bar closes above
    its own open (buyers stepped in): buy at the second bar's open. Stop = the first bar's low. Sell when a bar
    closes back at or above yesterday's close (the gap filled); otherwise flat before the close."""
    day = bars.index.normalize()
    n, _ = _bar_no(bars)
    close_d = bars["Close"].groupby(day).last()
    prev_close = pd.Series(close_d.shift(1).reindex(day).to_numpy(), index=bars.index)   # finished days only
    day_open = bars["Open"].groupby(day).transform("first")
    first = n == 0
    gapped = day_open <= prev_close * (1 - gap)
    entry = first & gapped & (bars["Close"] > bars["Open"]) & _daily_trend(bars, trend_ma)
    filled = (~first) & (bars["Close"] >= prev_close)
    return pd.DataFrame({"entry": entry.astype(float), "exit": filled.astype(float),
                         "stop": bars["Low"].where(entry)}, index=bars.index)


# name -> (rule, central settings, neighbours (one setting moved at a time), % stop (None: rule's own stop))
INTRADAY_IDEAS = {
    "orb": (orb, {"or_bars": 1, "trend_ma": 50},
            [{"or_bars": 2}, {"trend_ma": 20}, {"trend_ma": 100}], None),
    "rsi_dip": (rsi_dip, {"rsi_days": 2, "buy_below": 10, "sell_above": 70, "trend_ma": 50},
                [{"buy_below": 5}, {"buy_below": 15}, {"sell_above": 60}, {"sell_above": 80}, {"trend_ma": 100}], 0.02),
    "gap_reversal": (gap_reversal, {"gap": 0.015, "trend_ma": 50},
                     [{"gap": 0.01}, {"gap": 0.02}, {"trend_ma": 20}, {"trend_ma": 100}], None),
}


# ---------------------------------------------------------------- all-time-high breakout (the user's rule)
def ath_breakout(panel: dict[str, pd.DataFrame], ticker: str, margin: float = 0.01) -> pd.DataFrame:
    """The user's rule, fixed 2026-12-09 before testing: buy when the daily close is at least `margin` above the
    stock's ALL-TIME high (the highest close before that day, over the full price history), on the day it first
    gets there. Exits are trade management (src/ath.py): +15% take profit, 5% trailing stop, no time limit."""
    idx = panel["close"].index
    c = _own(panel["close"][ticker])
    ath = c.cummax().shift(1)                                 # highest close BEFORE today
    above = c >= ath * (1 + margin)
    entry = above & ~above.shift(1, fill_value=False)        # the crossing day only
    return _on(idx, entry, pd.Series(False, index=c.index))


# central settings and neighbours (one setting moved at a time); target / trail are applied by src/ath.py
ATH_IDEA = (ath_breakout, {"margin": 0.01, "target": 0.15, "trail": 0.05},
            [{"margin": 0.005}, {"margin": 0.02}, {"target": 0.10}, {"target": 0.20}, {"trail": 0.04}, {"trail": 0.07}])
