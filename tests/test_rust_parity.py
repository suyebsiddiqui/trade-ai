"""Rust port parity (docs/RUST_PORT.md): the Rust code must give exactly what the Python code gives.
Skipped when the Rust tool isn't built (cd rust; cargo build --release)."""
import json
import math
import subprocess
import tempfile
from functools import partial

import numpy as np
import pandas as pd
import pytest

from src import backtest, signals
from src.baskets import BASKETS, tickers
from src.config import ROOT, load_settings
from src.data import load_panel

TC = ROOT / "rust" / "target" / "release" / "tc.exe"
pytestmark = pytest.mark.skipif(not TC.exists(), reason="Rust tool not built (cd rust; cargo build --release)")


def tc(*args) -> dict:
    out = subprocess.run([str(TC), *args], capture_output=True, text=True, timeout=120, check=True).stdout
    return json.loads(out)


def test_phase1_settings_identical_to_python():
    py = json.loads(json.dumps(load_settings(), sort_keys=True))
    rs = tc("settings", str(ROOT))
    assert rs == py


@pytest.mark.parametrize("folder,how,keys", [
    ("raw", "outer", ["CNDX", "IGLN", "CSPX", "SEMI"]),        # SEMI starts later: outer join leaves gaps
    ("raw", "inner", ["CNDX", "IGLN", "SEMI"]),
    ("long", "outer", ["IGLN", "ISLN", "IPLT", "IPDM"]),
])
def test_phase1_panels_identical_to_python(folder, how, keys):
    py = load_panel(keys, how=how, folder=folder)
    rs = tc("panel", str(ROOT), folder, how, ",".join(keys))
    assert rs["dates"] == [d.strftime("%Y-%m-%d") for d in py["close"].index]
    for field in ("close", "open"):
        for j, k in enumerate(keys):
            col = py[field][k].tolist()
            got = rs[field][j]
            assert len(got) == len(col)
            for a, b in zip(got, col):
                assert (a is None and math.isnan(b)) or (a is not None and a == b), (field, k)


# ---------------------------------------------------------------- phase 2: signals

COMBOS = [                                                          # every combo trigger and exit at least once
    {"trig": "high"}, {"trig": "dip", "exit": "above_ma", "exit_ma": 5}, {"trig": "rsi", "exit": "above_ma"},
    {"trig": "rank", "exit": "rank_out"}, {"trig": "cross", "trend_ma": 0}, {"trig": "near_high"},
    {"trig": "squeeze"}, {"trig": "pullback", "trend_ma": 0, "exit_ma": 10},
]


def _basket_panel(name: str, limit: int | None = None):
    s = load_settings()
    folder = BASKETS[name].folder
    have = [t for t in tickers(s, name) if (ROOT / "data" / folder / f"{t}.csv").exists()]
    if limit:
        have = have[:limit]
    return folder, have, load_panel(have, how="outer", folder=folder)


def _specs(with_combos: bool) -> list[dict]:
    out = []
    for idea, (_, central, nbs, _, _) in signals.IDEAS.items():
        rule = "combo" if idea in signals.LAB_IDEAS else idea
        for over in [{}, *nbs]:
            out.append({"rule": rule, "params": {**central, **over}})
    if with_combos:
        out += [{"rule": "combo", "params": c} for c in COMBOS]
    return out


def _bits(s: pd.Series) -> str:
    return "".join("1" if v else "0" for v in s.to_numpy(dtype=float) > 0)


def _rust_signals(folder, keys, specs):
    with tempfile.TemporaryDirectory() as d:                        # Rust outputs never go into results/
        f = f"{d}/specs.json"
        with open(f, "w") as fh:
            json.dump(specs, fh)
        return tc("signals", str(ROOT), folder, ",".join(keys), f)


@pytest.mark.parametrize("basket", [b for b in BASKETS])
def test_phase2_signals_identical_to_python(basket):
    folder, keys, panel = _basket_panel(basket)
    if not keys:
        pytest.skip(f"no prices for {basket}")
    specs = _specs(with_combos=basket in ("etf", "nasdaq100", "metals"))
    rs = _rust_signals(folder, keys, specs)
    assert rs["dates"] == [d.strftime("%Y-%m-%d") for d in panel["close"].index]
    for sp, got in zip(specs, rs["out"]):
        fn = signals.combo if sp["rule"] == "combo" else signals.IDEAS[sp["rule"]][0]
        for t in keys:
            py = fn(panel, t, **sp["params"])
            e, x = got[t]
            assert e == _bits(py["entry"]), (basket, sp, t, "entry")
            assert x == _bits(py["exit"]), (basket, sp, t, "exit")


def test_phase2_core_trend_switch_identical_to_python():
    c = load_settings()["core"]
    keys = list(dict.fromkeys([c["risk_asset"], c["safe_asset"], "CSPX"]))
    panel = load_panel(keys)                                        # run_core uses the inner join
    for ma in c["neighbors"]:
        w = signals.trend_switch(panel, c["risk_asset"], c["safe_asset"], ma)
        py = [c["risk_asset"] if w.loc[d, c["risk_asset"]] > 0 else c["safe_asset"] if w.loc[d, c["safe_asset"]] > 0
              else "" for d in w.index]
        rs = tc("core", str(ROOT), "raw", "inner", ",".join(keys), c["risk_asset"], c["safe_asset"], str(ma))
        assert rs["dates"] == [d.strftime("%Y-%m-%d") for d in w.index]
        assert rs["target"] == py, ma


def _numpy_picks(n_dates, n_checks=30, seed=7, min_history=260):
    rng = np.random.default_rng(seed)
    picks = rng.choice(np.arange(min_history, n_dates - 1), size=min(n_checks, n_dates - min_history - 1), replace=False)
    return sorted(int(p) for p in picks)


@pytest.mark.parametrize("basket,idea", [("etf", "breakout"), ("etf", "dip_buy"), ("nasdaq100", "rs_leader"),
                                         ("nasdaq100", "rsi2"), ("metals", "trend_hold")])
def test_phase2_lookahead_guard_same_verdict(basket, idea):
    folder, keys, panel = _basket_panel(basket, limit=20)
    if not keys:
        pytest.skip(f"no prices for {basket}")
    rule, central, *_ = signals.IDEAS[idea]
    t = keys[0]
    backtest.check_no_lookahead(partial(rule, ticker=t, **central), panel)        # raises if Python sees look-ahead
    picks = _numpy_picks(len(panel["close"].index))
    rs = tc("guard", str(ROOT), folder, ",".join(keys), idea, json.dumps(central), t, ",".join(map(str, picks)))
    assert rs["ok"], rs
    assert rs["picks"] == picks


# ---------------------------------------------------------------- phase 3: backtest (sleeves funnel, history, lock)
# Python pools basket trades with pandas' default sort (numpy quicksort = AVX2 SIMD argsort here): trades entered on
# the same day come out in an arbitrary order. Rust sorts stably (basket order). So: trade lists identical, stats
# identical to the bit against Python's stats on the stably sorted pool, and the real Python funnel's verdicts and
# gate numbers identical to ~1e-12 (only the summation order differs). total/max_dd (never gated) are tie-order noise.
from src import history, sleeves                                    # noqa: E402

REL = 1e-12


def _num(a, b) -> bool:
    if a is None or b is None or (isinstance(a, float) and math.isnan(a)) or (isinstance(b, float) and math.isnan(b)):
        return (a is None or math.isnan(a)) and (b is None or math.isnan(b))
    if math.isinf(a) or math.isinf(b):
        return a == b
    return abs(a - b) <= REL * max(1.0, abs(a), abs(b))


def _trade_rows(t: pd.DataFrame) -> list[dict]:
    return [{"ticker": r.ticker, "entry": r.entry.strftime("%Y-%m-%d"), "exit": r.exit.strftime("%Y-%m-%d"),
             "days": int(r.days), "ret": float(r.ret), "why": r.why} for r in t.itertuples()]


def _stable_pool(panel, idea, tks, over, cost):
    t = pd.concat([sleeves.trades_for(panel, idea, tk, over, cost, False) for tk in tks], ignore_index=True)
    return t.sort_values("entry", kind="stable").reset_index(drop=True)


@pytest.mark.parametrize("basket", ["etf", "nasdaq100", "metals", "eu50"])
def test_phase3_trade_lists_identical(basket):
    folder, keys, panel = _basket_panel(basket)
    cost = load_settings()["costs"]["cost_per_side"]
    for idea, (_, _, nbs, _, _) in signals.SLEEVE_IDEAS.items():
        for over in [{}, nbs[0]]:
            py = _trade_rows(pd.concat([sleeves.trades_for(panel, idea, tk, over, cost, False) for tk in keys],
                                       ignore_index=True))
            rs = tc("trades", str(ROOT), folder, ",".join(keys), idea, json.dumps(over), str(cost))
            assert rs == py, (basket, idea, over)


@pytest.mark.parametrize("basket", ["etf", "metals"])
def test_phase3_funnel_identical(basket):
    s = load_settings()
    folder, keys, panel = _basket_panel(basket)
    assert keys == tickers(s, basket)                               # the funnel loads the whole list
    rs = tc("funnel", str(ROOT), basket)
    py_rows, py_per = sleeves.funnel(s, keys, folder)
    w, cost = s["windows"], s["costs"]["cost_per_side"]
    for r, p in zip(rs["rows"], py_rows.to_dict("records"), strict=True):
        assert r["idea"] == p["idea"] and r["trades"] == p["trades"] and r["pass"] == p["pass"]
        assert r["failed_on"] == p["failed_on"]
        for k in ("win_rate", "avg_trade", "profit_factor", "worst_neighbor_pf", "avg_days"):
            assert _num(r[k], p[k]), (r["idea"], k, r[k], p[k])
        stable = sleeves.stats(sleeves.window(_stable_pool(panel, p["idea"], keys, {}, cost),
                                              w["train_start"], w["train_end"]))
        for k, v in stable.items():                                 # bit-identical on the same tie order
            assert (r[k] == v) or (math.isnan(r[k]) and math.isnan(v)), (r["idea"], k, r[k], v)
    assert len(rs["per_ticker"]) == len(py_per)
    for r, p in zip(rs["per_ticker"], py_per.to_dict("records")):
        for k, v in p.items():
            assert r[k] == v or (isinstance(v, float) and math.isnan(v) and math.isnan(r[k])), (p["idea"], p["ticker"], k)


def test_phase3_locked_test_runs_once_into_temp(tmp_path):
    s = load_settings()
    sfx, basket = "", "etf"
    folder, keys, panel = _basket_panel(basket)
    surv = json.loads((ROOT / "results" / f"sleeves{sfx}_survivors.json").read_text())
    lock_before = {f.name: f.stat().st_mtime_ns for f in (ROOT / "results" / "lock").iterdir()}
    first = tc("lock", str(ROOT), basket, str(tmp_path), "2026-12-14T00:00:00")
    if not surv:
        assert first["message"].startswith("No survivors")
        return
    g, cost = s["sleeves"]["gates_lock"], s["costs"]["cost_per_side"]
    for r, idea in zip(first["rows"], surv, strict=True):
        t = sleeves.window(_stable_pool(panel, idea, keys, {}, cost), s["windows"]["lock_start"], None)
        st = sleeves.stats(t)
        assert r["idea"] == idea and r["pass"] == sleeves.passes(st, g)
        for k in ("trades", "win_rate", "avg_trade", "profit_factor", "avg_days"):
            assert r[k] == st[k] or (math.isnan(r[k]) and math.isnan(st[k])), (idea, k)
        csv = (tmp_path / "lock" / f"sleeve{sfx}_{idea}_trades.csv").read_text()
        assert csv == t.to_csv(index=False, lineterminator="\n"), idea
    doc = json.loads((tmp_path / "lock" / f"sleeves{sfx}.json").read_text())
    assert sorted(doc["runs"]) == sorted(surv) and doc["run_at"] == "2026-12-14T00:00:00"
    again = tc("lock", str(ROOT), basket, str(tmp_path), "2026-12-15T00:00:00")
    assert again["message"].startswith("Locked test already run") and again["rows"] == []      # refuses to repeat
    assert json.loads((tmp_path / "lock" / f"sleeves{sfx}.json").read_text()) == doc
    forced = tc("lock", str(ROOT), basket, str(tmp_path), "2026-12-15T00:00:00", "-", "--force")
    assert len(forced["rows"]) == len(surv)
    with pytest.raises(subprocess.CalledProcessError):             # never into the real results/
        tc("lock", str(ROOT), basket, str(ROOT / "results"), "2026-12-15T00:00:00")
    assert {f.name: f.stat().st_mtime_ns for f in (ROOT / "results" / "lock").iterdir()} == lock_before


def _same(a, b, where=""):
    if isinstance(a, dict):
        assert isinstance(b, dict) and a.keys() == b.keys(), where
        for k in a:
            _same(a[k], b[k], f"{where}.{k}")
    elif isinstance(a, list):
        assert isinstance(b, list) and len(a) == len(b), where
        for i, (x, y) in enumerate(zip(a, b)):
            _same(x, y, f"{where}[{i}]")
    elif isinstance(a, float) or isinstance(b, float):
        assert _num(a, b), (where, a, b)
    else:
        assert a == b, (where, a, b)


@pytest.mark.parametrize("idea,basket", [("breakout", "etf"), ("rs_leader", "nasdaq100"), ("trend_hold", "metals"),
                                         ("dip_buy", "etf")])
def test_phase3_history_gate_identical(idea, basket):
    s = load_settings()
    try:
        py = history.gate(s, idea, basket)
    except FileNotFoundError:
        pytest.skip(f"no long history for {basket}")
    rs = tc("history-gate", str(ROOT), idea, basket)
    _same(rs, json.loads(json.dumps(py)))


# ---------------------------------------------------------------- phase 3: core engine (src/backtest.py run) + run_core
from src import run_core                                            # noqa: E402


def _core_variants(s):
    c = s["core"]
    keys = list(dict.fromkeys([c["risk_asset"], c["safe_asset"], "CSPX"]))
    return c, keys, load_panel(keys)


@pytest.mark.parametrize("variant", ["ma", "hold"])
@pytest.mark.parametrize("window", ["train", "lock", "all"])
def test_phase3_core_run_identical(variant, window):
    s = load_settings()
    c, keys, panel = _core_variants(s)
    w = s["windows"]
    start, end = {"train": (w["train_start"], w["train_end"]), "lock": (w["lock_start"], None), "all": (None, None)}[window]
    cost = s["costs"]["cost_per_side"]
    for v in (c["neighbors"] if variant == "ma" else keys):
        if variant == "ma":
            wts = signals.trend_switch(panel, c["risk_asset"], c["safe_asset"], v)
            arg = str(v)
        else:
            wts, arg = signals.buy_and_hold(panel, v), f"hold:{v}"
        py = backtest.run(panel, wts, cost, start, end)
        rs = tc("core-run", str(ROOT), arg, start or "-", end or "-")
        assert rs["dates"] == [d.strftime("%Y-%m-%d") for d in py.equity.index], v
        assert rs["daily"] == py.daily.tolist(), v                   # bit-identical
        assert rs["equity"] == py.equity.tolist(), v
        assert rs["trades"] == [{"asset": r.asset, "entry": r.entry.strftime("%Y-%m-%d"), "exit": r.exit.strftime("%Y-%m-%d"),
                                 "days": int(r.days), "ret": float(r.ret), "closed": bool(r.closed)}
                                for r in py.trades.itertuples()], v
        for k, x in py.metrics.items():
            y = rs["metrics"][k]
            y = {"NaN": math.nan, "Infinity": math.inf, "-Infinity": -math.inf}.get(y, y) if isinstance(y, str) else y
            assert _num(y, float(x)), (v, k, y, x)


@pytest.mark.parametrize("window", ["train", "lock"])
def test_phase3_core_study_table_identical(window):
    s = load_settings()
    w = s["windows"]
    start, end = (w["train_start"], w["train_end"]) if window == "train" else (w["lock_start"], None)
    table, _ = run_core.study(s, start, end)
    rs = tc("core-study", str(ROOT), start, end or "-")
    assert [r[0] for r in rs["rows"]] == list(table.index)
    assert rs["string"] == table.to_string()                        # what the locked test stores
    assert rs["csv"] == table.to_csv(lineterminator="\n")            # results/core_train.csv


def test_phase3_core_locked_test_runs_once_into_temp(tmp_path):
    s = load_settings()
    w = s["windows"]
    lock_before = {f.name: f.stat().st_mtime_ns for f in (ROOT / "results" / "lock").iterdir()}
    first = tc("core-lock", str(ROOT), str(tmp_path), "2026-12-14T00:00:00")
    table, _ = run_core.study(s, w["lock_start"], None)
    chosen = table.loc[[i for i in table.index if "chosen" in i or "buy & hold" in i]]
    assert first["ran"] and first["table"] == chosen.to_string()
    f = tmp_path / "lock" / f"core_trend_MA{s['core']['ma_days']}.json"
    assert f.read_text() == json.dumps({"run_at": "2026-12-14T00:00:00", "table": chosen.to_string()}, indent=2)
    again = tc("core-lock", str(ROOT), str(tmp_path), "2026-12-15T00:00:00")
    assert not again["ran"] and again["table"] == chosen.to_string()                    # refuses to repeat
    assert json.loads(f.read_text())["run_at"] == "2026-12-14T00:00:00"
    assert tc("core-lock", str(ROOT), str(tmp_path), "2026-12-15T00:00:00", "--force")["ran"]
    with pytest.raises(subprocess.CalledProcessError):             # never into the real results/
        tc("core-lock", str(ROOT), str(ROOT / "results"), "2026-12-15T00:00:00")
    assert {f.name: f.stat().st_mtime_ns for f in (ROOT / "results" / "lock").iterdir()} == lock_before


# ---------------------------------------------------------------- phase 4: whole account (src/account.py, src/portfolio.py)
from src import account, portfolio                                  # noqa: E402


def _unstr(v):
    """tc writes NaN / inf as strings in JSON; turn them back into floats."""
    if isinstance(v, dict):
        return {k: _unstr(x) for k, x in v.items()}
    if isinstance(v, list):
        return [_unstr(x) for x in v]
    return {"NaN": math.nan, "Infinity": math.inf, "-Infinity": -math.inf}.get(v, v) if isinstance(v, str) else v


def _same_metrics(rs: dict, py: dict, where=""):
    rs = _unstr(rs)
    assert rs.keys() == py.keys(), where
    for k, v in py.items():
        a, b = rs[k], float(v)
        assert (a == b) or (math.isnan(a) and math.isnan(b)) or _num(a, b), (where, k, a, b)


@pytest.fixture(scope="module")
def etf_account():
    s = load_settings()
    panel, tks = account.load_account_panel(s, "etf")
    return s, panel, account.precompute(panel, s, tks=tks)


@pytest.mark.parametrize("window", ["train", "lock", "all"])
@pytest.mark.parametrize("variant", [(None, None, "momentum"), (None, None, "alpha"), (1.0, 0, "momentum"), (None, 0, "momentum")])
def test_phase4_account_identical(etf_account, window, variant):
    s, panel, pre = etf_account
    w = s["windows"]
    start, end = {"train": (w["train_start"], w["train_end"]), "lock": (w["lock_start"], None),
                  "all": (w["train_start"], None)}[window]
    cw, slots, pick = variant
    py = account.simulate(panel, s, start, end, core_weight=cw, slots=slots, pick=pick, pre=pre)
    rs = tc("account", str(ROOT), start, end or "-", str(cw) if cw is not None else "-",
            str(slots) if slots is not None else "-", pick)
    assert rs["dates"] == [d.strftime("%Y-%m-%d") for d in py.equity.index]
    assert rs["equity"] == py.equity.tolist()                       # bit-identical, every day
    assert rs["gross"] == py.gross.tolist() and rs["slots_used"] == py.slots_used.tolist()
    assert rs["trades"] == [{"ticker": r.ticker, "entry": r.entry.strftime("%Y-%m-%d"), "exit": r.exit.strftime("%Y-%m-%d"),
                             "days": int(r.days), "ret": float(r.ret), "why": r.why} for r in py.trades.itertuples()]
    _same_metrics(rs["metrics"], py.metrics, (window, variant))


def test_phase4_history_core_test_identical():
    s = load_settings()
    assert tc("core-test", str(ROOT)) == json.loads(json.dumps(history.core_test(s)))


@pytest.fixture(scope="module")
def live_mix():
    s = load_settings()
    live = portfolio.live_books(s)
    panel = portfolio.load(s, live)
    pre = portfolio.precompute(panel, s, live)
    return s, live, panel, pre, portfolio.to_usd(panel, s)


@pytest.mark.parametrize("window,cw,realistic", [("train", None, True), ("full", None, True), ("lock", None, True),
                                                 ("full", None, False), ("full", 0.0, True), ("history", 0.7, True)])
def test_phase4_portfolio_identical(live_mix, window, cw, realistic):
    s, live, panel, pre, usd = live_mix
    a, b = {"train": "training 2022-24", "full": "full 2015+", "lock": "locked 2025+",
            "history": "history 2015-21"}[window], None
    start, end = portfolio.periods(s)[a]
    py = portfolio.simulate(usd, s, pre, start, end, cw, realistic)
    rs = tc("portfolio", str(ROOT), start, end or "-", str(cw) if cw is not None else "-", "1" if realistic else "0")
    assert rs["dates"] == [d.strftime("%Y-%m-%d") for d in py["equity"].index]
    assert rs["equity"] == py["equity"].tolist()                     # the expected path, bit-identical
    assert rs["gross"] == py["gross"].tolist() and rs["skipped"] == py["skipped"]
    assert rs["trades"] == [{"book": r.book, "ticker": r.ticker, "entry": r.entry.strftime("%Y-%m-%d"),
                             "exit": r.exit.strftime("%Y-%m-%d"), "ret": float(r.ret), "weight": float(r.weight), "why": r.why}
                            for r in py["trades"].itertuples()]
    _same_metrics(rs["metrics"], portfolio.metrics(py), window)
    assert rs["by_book"] == json.loads(json.dumps(portfolio.by_book(py)))


def test_phase4_portfolio_run_identical(live_mix):
    s, live, panel, _, _ = live_mix
    res, bb, _ = portfolio.run(s, live, panel=panel)
    rs = tc("portfolio-run", str(ROOT))
    assert rs["books"] == list(live)                                 # same books, same priority order
    for name, m in res.items():
        _same_metrics(rs["live"][name], m, name)
    assert rs["by_book"] == json.loads(json.dumps(bb))


# ---------------------------------------------------------------- phase 5: tonight's plan (src/decide.py)
import copy                                                         # noqa: E402
import dataclasses                                                  # noqa: E402
import random                                                       # noqa: E402

from src import decide as dec                                       # noqa: E402
from src.data import load as load_bars                              # noqa: E402


def _trimmed_settings(n: int = 25) -> dict:
    """The real settings with each book cut to its first n candidates that have data/long prices (speed only;
    the logic under test is the same)."""
    s = copy.deepcopy(load_settings())
    have = lambda k: (ROOT / "data" / "long" / f"{k}.csv").exists()          # noqa: E731
    s["sleeves"]["candidates"] = [k for k in s["sleeves"]["candidates"] if have(k)]
    for e in s.get("equity", {}).values():
        e["candidates"] = [k for k in e["candidates"] if have(k)][:n]
    return s


def _plan_json(p) -> dict:
    d = dataclasses.asdict(p)
    d["date"] = p.date.strftime("%Y-%m-%d")
    d["gross_after"] = float(d["gross_after"])
    for o in d["orders"]:
        o["qty"], o["ref_px"], o["fx"] = int(o["qty"]), float(o["ref_px"]), float(o["fx"])
    return d


def _cases(s, panel, days, seed, tight=False):
    bk = dec.books(s)
    close = panel["close"]
    c = s["core"]
    cases = []
    for n, day in enumerate(days):
        r = random.Random(seed * 100003 + n)
        pos = close.index.get_loc(day)
        live = [t for t in close.columns if close[t].iloc[:pos + 1].notna().sum() > 60]
        sleeves = []
        for b, cfg in bk.items():
            if r.random() < 0.55:
                pool = [t for t in cfg["candidates"] if t in live]
                for t in r.sample(pool, min(len(pool), r.choice([1, 1, 2]))):
                    back = r.choice([1, 3, 9, 30, 70, 120, 260])
                    sleeves.append({"ticker": t, "book": b, "shares": r.choice([1, 5, 12, 40, 150, 900]),
                                    "entry_date": close.index[max(0, pos - back)].strftime("%Y-%m-%d")})
        if sleeves and sleeves[0]["book"] == "sleeve" and r.random() < 0.5:
            sleeves[0].pop("book")                                   # legacy rows without a book = "sleeve"
        pending = []
        if r.random() < 0.35:
            t = r.choice(live)
            p = {"ref": f"R{n}", "ticker": t, "action": r.choice(["BUY", "SELL"]), "qty": r.choice([3, 10, 50]),
                 "filled": r.choice([0, 0, 2])}
            if r.random() < 0.6:
                p["ref_px"], p["fx"] = float(close[t].iloc[:pos + 1].dropna().iloc[-1]), r.choice([1.0, 1.08])
            pending.append(p)
        equity = r.choice([2500.0, 40000.0, 100000.0, 350000.0]) * (0.9 + 0.2 * r.random())
        core_tk = r.choice([c["risk_asset"], c["safe_asset"], ""])
        state = {"cash": equity / 3, "core": {"ticker": core_tk, "shares": r.choice([0, 3, 60, 400]) if core_tk else 0},
                 "sleeves": sleeves, "pending": pending,
                 "peak_equity": r.choice([None, equity * 1.02, equity * 1.25])}
        cases.append({"state": state, "equity": equity,
                      "prev_equity": r.choice([None, equity / 1.001, equity / 0.96, equity / 0.94]),
                      "paused": r.random() < 0.1, "day": day.strftime("%Y-%m-%d"),
                      "run": r.choice(["evening", "evening", "us_evening"]), "fx": {"EUR": 1.02 + 0.12 * r.random()}})
    return cases


def _decide_both(s, folder, keys, panel, cases, root=ROOT):
    with tempfile.TemporaryDirectory() as d:
        f = f"{d}/in.json"
        with open(f, "w") as fh:
            json.dump({"folder": folder, "keys": keys, "settings": s, "cases": cases}, fh, default=str)
        rs = tc("decide", str(root), f)
    for case, got in zip(cases, rs, strict=True):
        try:
            plan = dec.decide(panel, s, case["state"], case["equity"], case["prev_equity"], case["paused"],
                              pd.Timestamp(case["day"]), case["run"], case["fx"])
        except KeyError as e:                                        # an impossible state: both refuse it
            assert "error" in got and str(e).strip("'") in got["error"], (case, got)
            continue
        want = json.loads(json.dumps({"plan": _plan_json(plan), "problems": dec.risk_check(plan, s, case["equity"], case["state"])}))
        if got != want:
            diff = {k: (got.get("plan", got).get(k), v) for k, v in want["plan"].items() if got.get("plan", got).get(k) != v}
            raise AssertionError(f"{case['day']} {case['run']}: {diff or (got, want)}")
    return rs


@pytest.fixture(scope="module")
def decide_panel():
    s = _trimmed_settings()
    keys = list(dict.fromkeys([s["core"]["risk_asset"], s["core"]["safe_asset"]] +
                              [k for b in dec.books(s).values() for k in b["candidates"]]))
    return s, keys, load_panel(keys, how="outer", folder="long")


def test_phase5_plans_identical_last_250_days(decide_panel):
    s, keys, panel = decide_panel
    days = list(panel["close"].index[-250:])
    rs = _decide_both(s, "long", keys, panel, _cases(s, panel, days, seed=1))
    assert sum(len(r["plan"]["orders"]) for r in rs) > 100           # the cases do exercise orders ...
    notes = " ".join(n for r in rs for n in r["plan"]["notes"])
    for bit in ("slots full", "skipped entries", "costs more than a slot"):
        assert bit in notes, bit                                     # ... and the notes' branches
    assert any("below its peak" in r["plan"]["entries_blocked"] for r in rs)
    assert any(r["plan"]["pause_now"] for r in rs)


def test_phase5_tight_limits_identical(decide_panel):
    s, keys, panel = decide_panel
    s = copy.deepcopy(s)
    s["risk"]["max_order_weight"], s["bot"]["max_gross"] = 0.012, 0.45    # caps bite: buy cuts, exposure trims
    days = list(panel["close"].index[-80:])
    rs = _decide_both(s, "long", keys, panel, _cases(s, panel, days, seed=2))
    notes = " ".join(n for r in rs for n in r["plan"]["notes"])
    for bit in ("buy cut from", "no idle cash", "order limit"):
        assert bit in notes, bit
    assert any(r["problems"] for r in rs)                            # risk_check finds problems too


def test_phase5_bad_data_guard_identical(tmp_path):
    """Broken last bars (zero close, high below low, a +150% jump) in a copy of the prices: no decision on them."""
    s = _trimmed_settings(5)
    c = s["core"]
    keys = list(dict.fromkeys([c["risk_asset"], c["safe_asset"]] + s["sleeves"]["candidates"][:6]))
    (tmp_path / "data" / "x").mkdir(parents=True)
    frames = {k: load_bars(k, "long") for k in keys}
    last = max(df.index[-1] for df in frames.values())
    bad = {keys[0]: "zero", keys[2]: "hilo", keys[3]: "jump"}
    for k, df in frames.items():
        df = df.copy()
        if df.index[-1] == last and k in bad:
            if bad[k] == "zero":
                df.iloc[-1, df.columns.get_loc("Close")] = 0.0
            elif bad[k] == "hilo":
                df.iloc[-1, df.columns.get_loc("High")] = df["Low"].iloc[-1] * 0.9
            else:
                df.iloc[-1, df.columns.get_loc("Close")] = df["Close"].iloc[-2] * 2.5
        frames[k] = df
        df.to_csv(tmp_path / "data" / "x" / f"{k}.csv")
    panel = {f.lower(): pd.DataFrame({k: frames[k][f] for k in keys}).sort_index() for f in ("Open", "High", "Low", "Close", "Volume")}
    sl = [{"ticker": keys[2], "book": "sleeve", "shares": 10, "entry_date": "2025-06-02"}]
    cases = [{"state": {"core": {"ticker": c["risk_asset"], "shares": 50}, "sleeves": sl, "pending": [], "peak_equity": None},
              "equity": 100000.0, "prev_equity": None, "paused": False, "day": last.strftime("%Y-%m-%d"), "run": "evening",
              "fx": {"EUR": 1.08}}]
    rs = _decide_both(s, "x", keys, panel, cases, root=tmp_path)
    notes = rs[0]["plan"]["notes"]
    assert sum("data check:" in n for n in notes) >= 2, notes


# ---------------------------------------------------------------- phase 6: bots without the broker (scheduler, retire)
from datetime import datetime as _dt, timedelta as _td               # noqa: E402
from zoneinfo import ZoneInfo                                       # noqa: E402

from src import tick as tick_py                                     # noqa: E402
from src.bots import retire as retire_py                            # noqa: E402
from src.bots.registry import BOTS as PY_BOTS                       # noqa: E402


def _status_variants(day: str) -> list[dict]:
    names = [b.name for b in PY_BOTS]
    out = [{}]
    r = random.Random(day)
    for _ in range(4):
        st = {n: {"date": day if r.random() < 0.6 else "2026-01-01", "done": r.random() < 0.7} for n in names if r.random() < 0.7}
        if r.random() < 0.5:
            st["missed_alerted"] = {n: day for n in names if r.random() < 0.3}
        out.append(st)
    return out


def test_phase6_scheduler_due_identical(tmp_path):
    s = load_settings()
    tz = ZoneInfo(s["bot"]["timezone"])
    t0 = _dt(2026, 3, 27, 0, 0, tzinfo=tz)                          # a week across the spring DST change
    for step in range(0, 7 * 24 * 4, 3):                            # every 45 min for a week
        now = (t0 + _td(minutes=15 * step)).astimezone(tz)
        for k, st in enumerate(_status_variants(now.strftime("%Y-%m-%d"))):
            f = tmp_path / f"st{k}.json"
            f.write_text(json.dumps(st))
            rs = tc("tick", str(ROOT), now.isoformat(), str(f), "-")
            jobs, missed = tick_py.due(now, st, s)
            assert (rs["due"], rs["missed"]) == (jobs, missed), (now, st)
            assert rs["market_open"] == tick_py.market_open(now, s) and rs["acts_now"] == tick_py.acts_now(now, s), now


@pytest.mark.parametrize("last,now", [
    ("2026-12-11T17:00:00+01:00", "2026-12-14T10:00:00+01:00"),     # weekend + Monday morning
    ("2026-12-14T08:00:00+01:00", "2026-12-14T08:30:00+01:00"),     # short gap: nothing
    ("2026-10-23T12:00:00+02:00", "2026-10-27T23:50:00+01:00"),     # across the autumn DST change
    ("2026-03-27T20:00:00+01:00", "2026-03-30T16:00:00+02:00"),     # across the spring DST change
    ("2026-12-14T07:00:00+01:00", "2026-12-15T23:59:00+01:00"),
    ("not a time", "2026-12-14T10:00:00+01:00"),
])
def test_phase6_scheduler_downtime_identical(last, now):
    s = load_settings()
    tz = ZoneInfo(s["bot"]["timezone"])
    n = _dt.fromisoformat(now).astimezone(tz)
    rs = tc("tick", str(ROOT), n.isoformat(), "-", last)
    assert rs["downtime"] == tick_py.downtime(last, n, s)


def test_phase6_retire_verdicts_identical():
    s = load_settings()
    rs = tc("retire", str(ROOT))
    lines = []
    retired_now = {r.get("book") for r in s.get("retired", [])}
    for k, b in dec.books(s).items():
        r = retire_py.results_for(s, k, b)
        keep, why = retire_py.verdict(s, r)
        got = rs["books"][k]
        assert _unstr(got["results"]) == r or json.loads(json.dumps(r)) == got["results"], (k, got["results"], r)
        assert (got["keep"], got["why"]) == (keep, why), k
        if k not in retired_now:
            lines.append(f"{k:12s} {'KEEP' if keep else 'RETIRE' if keep is False else 'WAIT'}: {why}")
    assert rs["lines"] == lines


@pytest.mark.parametrize("r", [
    {"train": None, "history": {"pass": False, "pf": 0.8, "why": "only 3 trades"}, "lock": None},
    {"train": 0.9, "history": None, "lock": None},
    {"train": 1.4, "history": None, "lock": 1.2},
    {"train": 1.4, "history": {"pass": False, "pf": 0.95, "why": ""}, "lock": 0.7},
    {"train": 1.4, "history": {"pass": True, "pf": 1.3, "why": ""}, "lock": 1.6},
    {"train": float("inf"), "history": {"pass": True, "pf": None, "why": ""}, "lock": 1.0},
])
def test_phase6_retire_verdict_branches(r, tmp_path):
    """Every verdict branch, through a temp root whose results/ hold exactly these numbers."""
    s = load_settings()
    keep, why = retire_py.verdict(s, r)
    root = tmp_path
    (root / "config").mkdir()
    for f in ("settings.toml", "universe.toml", "auto_books.toml"):
        if (ROOT / "config" / f).exists():
            (root / "config" / f).write_bytes((ROOT / "config" / f).read_bytes())
    (root / "results" / "lock").mkdir(parents=True)
    (root / "results" / "history").mkdir()
    k, b = next(iter(dec.books(s).items()))                          # the ETF sleeve: results/sleeves.json etc.
    if r["train"] is not None:
        (root / "results" / "sleeves_train.csv").write_text(f"idea,trades,profit_factor\n{b['idea']},40,{r['train']}\n")
    if r["lock"] is not None:
        (root / "results" / "lock" / "sleeves.json").write_text(json.dumps({"rows": [{"idea": b["idea"], "profit_factor": r["lock"]}]}))
    if r["history"] is not None:
        (root / "results" / "history" / "summary.json").write_text(json.dumps({"rows": [{"book": k, **r["history"]}]}))
    got = tc("retire", str(root))["books"][k]
    assert (got["keep"], got["why"]) == (keep, why)


# ---------------------------------------------------------------- phase 6: the trader on a fake account
import ast                                                          # noqa: E402

from src import bot as bot_py                                       # noqa: E402
from src.broker import FakeBroker                                   # noqa: E402


def _norm_rep(rep: dict) -> dict:
    """Python builds two report texts from a set (positions diff, stale tickers): their order is hash noise.
    Compare those parts as sets."""
    rep = dict(rep)
    st = rep.get("stopped") or ""
    if st.startswith("positions don't match (bot, broker): "):
        rep["stopped"] = ("positions", sorted(ast.literal_eval(st.split(": ", 1)[1]).items()))
    elif st.startswith("no fresh price today for held "):
        rep["stopped"] = ("stale", sorted(ast.literal_eval(st[len("no fresh price today for held "):].split("]")[0] + "]")))
    return rep


def _bot_sim_py(s, panel, days, fx, home, monkeypatch):
    (home / "logs").mkdir(parents=True, exist_ok=True)
    monkeypatch.setattr(bot_py, "log", lambda *a, **k: None)         # never the real logs/
    monkeypatch.setattr(bot_py, "PAUSE", home / "PAUSE")
    monkeypatch.setattr(bot_py, "path", lambda *p: home.joinpath(*p))
    state = bot_py.new_state(s)
    b = FakeBroker(cash=state["cash"], fx=dict(fx),
                   ccy={k: v["ibkr"]["currency"] for k, v in s["universe"].items() if v["ibkr"]["currency"] != "USD"})

    def snap(step, day, rep):
        return {"step": step, "day": day, "rep": rep, "state": json.dumps(state, indent=2, default=str),
                "orders": [[o.ref, o.ticker, o.action, o.qty, o.kind, float(o.price), o.parent] for o in b.orders.values()],
                "cash": float(b.cash), "pos": [[t, q] for t, q in b.pos.items()]}
    out = []
    for n, day in enumerate(days):
        ts = pd.Timestamp(day)
        if n:
            b.market_open(panel["open"].loc[ts].dropna().to_dict())
            out.append(snap("morning", day, bot_py.run_morning(s, b, state, day)))
            b.end_of_day()
        b.marks.update(panel["close"].ffill().loc[ts].dropna().to_dict())
        p = {f: df.loc[:ts] for f, df in panel.items()}
        for run in ("evening", "us_evening"):
            try:
                rep = bot_py.run_evening(s, b, p, state, ts, False, run, fx)
            except Exception as e:  # noqa: BLE001
                rep = {"error": repr(e)}
            out.append(snap(run, day, json.loads(json.dumps(rep, default=str))))
    f = home / "logs" / "trades.csv"
    return {"steps": out, "trades": f.read_text() if f.exists() else ""}


def _bot_sim_both(s, keys, panel, days, fx, tmp_path, monkeypatch):
    f = tmp_path / "in.json"
    f.write_text(json.dumps({"folder": "long", "keys": keys, "settings": s, "fx": fx, "days": days}, default=str))
    (tmp_path / "rs").mkdir()
    out = subprocess.run([str(TC), "bot-sim", str(ROOT), str(f), str(tmp_path / "rs")], capture_output=True, text=True,
                         timeout=600, check=True).stdout
    rs = json.loads(out)
    py = _bot_sim_py(s, panel, days, fx, tmp_path / "py", monkeypatch)
    assert len(rs["steps"]) == len(py["steps"])
    for a, b in zip(rs["steps"], py["steps"]):
        where = f"{b['day']} {b['step']}"
        if "error" in b["rep"] or "error" in a["rep"]:
            assert "error" in a["rep"] and "error" in b["rep"], (where, a["rep"], b["rep"])
            continue
        assert _norm_rep(a["rep"]) == _norm_rep(b["rep"]), where
        if a["state"] != b["state"]:
            bad = [(x, y) for x, y in zip(a["state"].splitlines(), b["state"].splitlines()) if x != y]
            raise AssertionError(f"{where} state.json (rust, python): {bad[:5]}")
        assert (a["orders"], a["cash"], a["pos"]) == (b["orders"], b["cash"], b["pos"]), where
    assert rs["trades"] == py["trades"]
    return py


def test_phase6_trader_on_fake_account_identical(decide_panel, tmp_path, monkeypatch):
    """120 sessions of the real trader (evening + US evening + morning fill check) on a FakeBroker: every report,
    every state.json byte, every order at the broker and logs/trades.csv identical."""
    s, keys, panel = decide_panel
    days = [d.strftime("%Y-%m-%d") for d in panel["close"].index[-120:]]
    py = _bot_sim_both(s, keys, panel, days, {"EUR": 1.08}, tmp_path, monkeypatch)
    reps = [st["rep"] for st in py["steps"]]
    assert sum(len(r.get("orders", [])) for r in reps) > 20
    assert any(r.get("fills") for r in reps)
    assert py["trades"].count("\n") > 3
    msgs = " | ".join(m for r in reps for k in ("fills", "stops", "notes") for m in r.get(k, []))
    for bit in ("STOP filled", "ended with", "STOP moved", "STOP SELL", "still open", "(core)"):
        assert bit in msgs, bit                                       # the branches the sessions went through
    assert any((r.get("stopped") or "").startswith("no fresh price") for r in reps)



def _bot_cases(s):
    from src.broker import Execution, OpenOrder                     # noqa: F401  (shape reference)
    c = s["core"]
    core, safe = c["risk_asset"], c["safe_asset"]
    bk = dec.books(s)
    us = next(b for b in bk.values() if b["run"] == "us_evening")["candidates"][:3]
    etf = s["sleeves"]["candidates"][:2]
    ub = next(k for k, b in bk.items() if b["run"] == "us_evening")
    def sl(tk, book, shares, px, ref, **kw):
        return {"ticker": tk, "book": book, "shares": shares, "entry_px": px, "entry_date": "2025-11-03",
                "currency": dec.currency(s, tk), "fx_in": 1.0 if dec.currency(s, tk) == "USD" else 1.07,
                "stop_px": px * 0.9, "stop_ref": f"STP-{tk}-1", "entry_ref": ref, **kw}
    base = lambda **kw: {"cash": 50000.0, "core": {"ticker": "", "shares": 0}, "sleeves": [], "pending": [],     # noqa: E731
                         "last_equity": None, "last_run": None, **kw}
    fx = {"EUR": 1.0712}
    cases = [
        # core buy in two partial fills with commission; a sleeve buy without commission (cost model); a sleeve
        # exit with commission; an order that died unfilled; a partial fill still working; a stop fill with commission
        {"fn": "sync", "fx": fx, "state": base(
            sleeves=[sl(us[1], ub, 20, 80.25, "X1"), sl(us[2], ub, 7, 33.3, "X2")],
            pending=[{"ref": "R1", "ticker": core, "action": "BUY", "qty": 10, "book": "core", "filled": 0},
                     {"ref": "R2", "ticker": us[0], "action": "BUY", "qty": 5, "book": ub, "filled": 0, "stop_ref": "STP-A"},
                     {"ref": "R3", "ticker": us[1], "action": "SELL", "qty": 20, "book": ub, "filled": 0},
                     {"ref": "R4", "ticker": etf[0], "action": "BUY", "qty": 9, "book": "sleeve", "filled": 0},
                     {"ref": "R5", "ticker": etf[1], "action": "BUY", "qty": 10, "book": "sleeve", "filled": 0}]),
         "orders": [["R5", etf[1], "BUY", 7, "LMT", 55.0, ""]],
         "execs": [["R1", core, "BUY", 4, 100.5, 1.2], ["R1", core, "BUY", 6, 101.25, 0.8], ["R2", us[0], "BUY", 5, 50.1, 0.0],
                   ["R3", us[1], "SELL", 20, 88.125, 1.0], ["R5", etf[1], "BUY", 3, 54.9, 0.0],
                   [f"STP-{us[2]}-1", us[2], "SELL", 7, 29.97, 1.0]]},
        # core trim (partial) of a core without entry_px, then a full sale of another
        {"fn": "sync", "fx": fx, "state": base(core={"ticker": core, "shares": 60, "cost": 6000.0},
            pending=[{"ref": "20260102-core-X-TRIM", "ticker": core, "action": "SELL", "qty": 25, "book": "core", "filled": 0}]),
         "execs": [["20260102-core-X-TRIM", core, "SELL", 25, 120.0, 2.0]]},
        {"fn": "sync", "fx": fx, "state": base(core={"ticker": core, "shares": 25, "entry_px": 100.0, "entry_date": "2025-01-02"},
            pending=[{"ref": "S1", "ticker": core, "action": "SELL", "qty": 25, "book": "core", "filled": 0},
                     {"ref": "B1", "ticker": safe, "action": "BUY", "qty": 30, "book": "core", "filled": 0}]),
         "execs": [["S1", core, "SELL", 25, 111.11, 0.0], ["B1", safe, "BUY", 30, 70.07, 0.0]]},
        # top-up of the same core (cost basis adds up, entry date kept); a buy for an unknown book (breakout stop);
        # a sell whose sleeve is gone
        {"fn": "sync", "fx": fx, "state": base(core={"ticker": core, "shares": 10, "cost": 1000.0, "entry_px": 100.0, "entry_date": "2025-01-02"},
            pending=[{"ref": "T1", "ticker": core, "action": "BUY", "qty": 5, "book": "core", "filled": 2},
                     {"ref": "U1", "ticker": us[0], "action": "BUY", "qty": 3, "book": "nobook", "filled": 0},
                     {"ref": "G1", "ticker": us[2], "action": "SELL", "qty": 4, "book": ub, "filled": 0}]),
         "execs": [["T1", core, "BUY", 5, 104.0, 0.5], ["U1", us[0], "BUY", 3, 61.0, 0.0], ["G1", us[2], "SELL", 4, 20.0, 0.0]]},
    ]
    stops = [sl(us[0], ub, 10, 50.0, "M1"), sl(us[1], ub, 8, 80.0, "M2"), sl(etf[0], "sleeve", 12, 40.0, "M3")]
    orders = [[f"STP-{us[0]}-1", us[0], "SELL", 10, "STP", 44.0, ""], [f"STP-{us[1]}-1", us[1], "SELL", 5, "STP", 72.0, ""]]
    pend = [{"ref": "P1", "ticker": us[2], "action": "BUY", "qty": 9, "book": ub, "filled": 4}]
    for dry in (False, True):
        cases.append({"fn": "morning", "fx": fx, "dry_run": dry, "state": base(sleeves=copy.deepcopy(stops), pending=copy.deepcopy(pend)),
                      "orders": orders + [["P1", us[2], "BUY", 5, "LMT", 10.0, ""]]})
    for shares, pos, orders_, dry in ((600, 600, [], False), (600, 600, [], True), (20, 20, [], False), (600, 590, [], False),
                                      (600, 600, [["20260102-core-%s-TRIM" % core, core, "SELL", 5, "LMT", 1.0, ""]], False)):
        cases.append({"fn": "trim", "fx": fx, "price": 101.37, "dry_run": dry, "cash": 1000.0, "pos": {core: pos},
                      "marks": {core: 101.37}, "orders": orders_,
                      "state": base(cash=1000.0, core={"ticker": core, "shares": shares}, sleeves=[sl(us[0], ub, 10, 50.0, "M1")])})
    cases.append({"fn": "trim", "fx": fx, "price": 0.0, "state": base()})
    for c_ in cases:
        c_["today"] = "2026-01-02"
    return cases


def test_phase6_trader_fills_stops_trim_identical(tmp_path, monkeypatch):
    """sync_fills / run_morning / run_trim on hand-made accounts: commissions, partial fills, dead orders, core
    trim and switch, stop moves and replacements, dry runs."""
    s = load_settings()
    cases = _bot_cases(s)
    f = tmp_path / "in.json"
    f.write_text(json.dumps({"settings": s, "cases": cases}))
    rs = json.loads(subprocess.run([str(TC), "bot-call", str(ROOT), str(f), str(tmp_path / "rs")], capture_output=True,
                                   text=True, timeout=120, check=True).stdout)
    monkeypatch.setattr(bot_py, "log", lambda *a, **k: None)
    from src.broker import Execution, OpenOrder
    for i, (c, got) in enumerate(zip(cases, rs, strict=True)):
        home = tmp_path / "py" / str(i)
        (home / "logs").mkdir(parents=True)
        monkeypatch.setattr(bot_py, "path", lambda *p, h=home: h.joinpath(*p))
        b = FakeBroker(cash=c.get("cash", 0.0), pos=dict(c.get("pos", {})), marks=dict(c.get("marks", {})), fx=dict(c["fx"]),
                       ccy={k: v["ibkr"]["currency"] for k, v in s["universe"].items() if v["ibkr"]["currency"] != "USD"})
        for o in c.get("orders", []):
            b.orders[o[0]] = OpenOrder(*o)
        b.execs = [Execution(*e) for e in c.get("execs", [])]
        state = copy.deepcopy(c["state"])
        if c["fn"] == "sync":
            rep = bot_py.sync_fills(b, state, s, c["today"])
        elif c["fn"] == "morning":
            rep = bot_py.run_morning(s, b, state, c["today"], c["dry_run"])
        else:
            rep = bot_py.run_trim(s, b, state, c["price"], c["fx"], c["today"], c.get("dry_run", False))
        tf = home / "logs" / "trades.csv"
        want = {"rep": json.loads(json.dumps(rep)), "state": json.dumps(state, indent=2, default=str),
                "orders": [[o.ref, o.ticker, o.action, o.qty, o.kind, float(o.price), o.parent] for o in b.orders.values()],
                "trades": tf.read_text() if tf.exists() else ""}
        for k in want:
            assert got[k] == want[k], (i, c["fn"], k, got[k], want[k])


def test_phase6_watchlist_identical(decide_panel, tmp_path, monkeypatch):
    """logs/watchlist.json for both runs (written into a temp folder): every row, flag and number identical,
    sort order included; only the `updated` clock differs."""
    s, keys, panel = decide_panel
    bk = dec.books(s)
    sleeves = [{"ticker": b["candidates"][i], "book": k if i % 2 == 0 else "sleeve", "shares": 5}
               for k, b in bk.items() for i in range(2)]
    state = {"cash": 1.0, "core": {"ticker": "", "shares": 0}, "sleeves": sleeves, "pending": []}
    home = tmp_path / "rs"
    f = tmp_path / "in.json"
    f.write_text(json.dumps({"folder": "long", "keys": keys, "settings": s, "state": state, "runs": ["evening", "us_evening"]}))
    rs = tc("watchlist", str(ROOT), str(f), str(home))["text"]
    monkeypatch.setattr(bot_py, "path", lambda *p: (tmp_path / "py").joinpath(*p))
    (tmp_path / "py" / "logs").mkdir(parents=True)
    for run in ("evening", "us_evening"):
        bot_py.write_watchlist(s, panel, state, run)
    py = (tmp_path / "py" / "logs" / "watchlist.json").read_text()
    mask = lambda t: [ln for ln in t.splitlines() if '"updated":' not in ln]       # noqa: E731
    assert mask(rs) == mask(py)
    data = json.loads(py)
    assert set(data) == set(bk) and any(r["entry"] for b in data.values() for r in b["rows"])
    assert any(r["held"] for b in data.values() for r in b["rows"])


# ---------------------------------------------------------------- phase 6: the bot program (tb = python -m src.bot)

TB = ROOT / "rust" / "target" / "release" / "tb.exe"


def _strip_log(text: str) -> list[str]:
    """bot.log lines without their time stamp"""
    return [ln.split(" ", 1)[1] for ln in text.splitlines() if ln.strip()]


def _norm_run(line: dict) -> dict:
    line = dict(line)
    line.pop("at")
    return _norm_rep(line)


@pytest.fixture(scope="module")
def bot_home(tmp_path_factory):
    """A copy of the project for the bot program: src/ + config/ + the data/live files the runs read (the real
    logs/ are never written; logs/state.json is copied read-only as one of the test states)."""
    import shutil
    from src import bot as bot_py
    base = tmp_path_factory.mktemp("bothome")
    shutil.copytree(ROOT / "src", base / "src", ignore=shutil.ignore_patterns("__pycache__"))
    shutil.copytree(ROOT / "config", base / "config")
    s = load_settings()
    states = {"empty": bot_py.new_state(s)}
    if (ROOT / "logs" / "state.json").exists():
        states["real"] = json.loads((ROOT / "logs" / "state.json").read_text())
    keys = {f"FX_{c}USD" for c in {v["ibkr"]["currency"] for v in s["universe"].values()} - {"USD"}}
    for st in states.values():
        for run in ("evening", "us_evening"):
            keys |= set(bot_py.needed_keys(s, st, run))
    (base / "data" / "live").mkdir(parents=True)
    for k in keys:
        if (ROOT / "data" / "live" / f"{k}.csv").exists():
            shutil.copy(ROOT / "data" / "live" / f"{k}.csv", base / "data" / "live" / f"{k}.csv")
    days = [d.strftime("%Y-%m-%d") for d in load_panel([s["core"]["risk_asset"]], folder="live")["close"].index[-3:]]
    return base, states, days


_RUNS = [0]


def _run_both(base, state, args, module="src.bot", sub=()):
    """Run python -m <module> and tb <sub> with the same arguments in two fresh copies of `base`; both results."""
    import os
    import shutil
    out = {}
    _RUNS[0] += 1
    for who in ("py", "rs"):
        home = base.parent / f"{base.name}-{_RUNS[0]}-{who}"
        shutil.copytree(base, home)
        (home / "logs").mkdir()
        if state is not None:
            (home / "logs" / "state.json").write_text(json.dumps(state, indent=2))
        env = dict(os.environ, TB_ROOT=str(home), TB_NO_SEND="1", PYTHONDONTWRITEBYTECODE="1")
        if who == "py":
            import sys
            cmd = [sys.executable, "-m", module, *args]
        else:
            cmd = [str(TB), *sub, *args]
        p = subprocess.run(cmd, cwd=home, env=env, capture_output=True, text=True, encoding="utf-8", timeout=300)
        logs = home / "logs"
        rd = lambda f: (logs / f).read_text(encoding="utf-8") if (logs / f).exists() else ""  # noqa: E731
        out[who] = {"code": p.returncode, "summary": [ln for ln in p.stdout.splitlines() if ln.startswith("SUMMARY")],
                    "runs": [json.loads(ln) for ln in rd("runs.jsonl").splitlines()], "log": _strip_log(rd("bot.log")),
                    "state": rd("state.json"), "stdout": p.stdout, "stderr": p.stderr, "home": home}
    return out["py"], out["rs"]


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
@pytest.mark.parametrize("cmd", ["evening", "us-evening"])
def test_phase6_bot_program_dry_runs_identical(bot_home, cmd):
    """`tb <cmd> --dry-run --offline --cached --asof <day>` = `python -m src.bot` the same way, for the last 3 sessions
    and two states (empty, a copy of the real one): exit code, SUMMARY, the logs/runs.jsonl record, bot.log lines;
    state.json untouched (dry run)."""
    base, states, days = bot_home
    for name, st in states.items():
        for day in days:
            py, rs = _run_both(base, st, [cmd, "--dry-run", "--offline", "--cached", "--asof", day])
            where = (name, day)
            assert py["code"] == rs["code"], (where, py["stderr"][-2000:], rs["stderr"][-2000:])
            assert rs["summary"] == py["summary"], where
            assert [_norm_run(x) for x in rs["runs"]] == [_norm_run(x) for x in py["runs"]], where
            assert len(rs["log"]) == len(py["log"]), (where, rs["log"], py["log"])
            for a, b in zip(rs["log"], py["log"]):
                if "positions don't match" in b or "no fresh price" in b:
                    continue                                    # set order (see _norm_rep)
                assert a == b, where
            assert rs["state"] == py["state"], where


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
def test_phase6_bot_program_other_commands_identical(bot_home):
    """morning (offline dry run), status, pause / resume, the no-bar-today wait, and the refusals."""
    base, states, _ = bot_home
    for st in states.values():
        py, rs = _run_both(base, st, ["morning", "--dry-run", "--offline"])
        assert (rs["code"], rs["summary"], rs["log"]) == (py["code"], py["summary"], py["log"])
        assert [_norm_run(x) for x in rs["runs"]] == [_norm_run(x) for x in py["runs"]]
        py, rs = _run_both(base, st, ["status"])
        assert (rs["code"], rs["stdout"]) == (py["code"], py["stdout"])
    py, rs = _run_both(base, None, ["evening", "--dry-run", "--offline", "--cached"])     # today's bar: real clock
    assert (rs["code"], rs["summary"], rs["log"]) == (py["code"], py["summary"], py["log"])
    py, rs = _run_both(base, None, ["pause"])
    assert (rs["code"], rs["stdout"]) == (py["code"], py["stdout"])
    assert (rs["home"] / "PAUSE").read_text() == (py["home"] / "PAUSE").read_text()
    py, rs = _run_both(base, None, ["resume"])
    assert (rs["code"], rs["stdout"]) == (py["code"], py["stdout"])
    py, rs = _run_both(base, None, ["evening", "--offline"])                              # dry runs only
    assert py["code"] == rs["code"] == 1
    assert rs["stderr"].strip() == py["stderr"].strip().splitlines()[-1]
    py, rs = _run_both(base, None, ["bogus"])
    assert py["code"] == rs["code"] == 2


# ---------------------------------------------------------------- phase 6: the scheduler runner (tb tick = src.tick)

_TICK_FAKE = {
    "data_eu": [[3, "SUMMARY: waiting: no bar yet\n", ""], [0, "loading\nSUMMARY: 40 file(s) saved\n", ""]],
    "trader_eu": [[1, "Traceback (most recent call last):\n  boom\n", "RuntimeError: gateway down " + "x" * 900 + "\n"],
                  [0, "a line\nSUMMARY: 3 order(s) sent, book 97,000 USD\n", ""]],
    "guard_pm": [[3, "SUMMARY: not yet\n", ""]],
    "scan_eu": [[0, "", "no summary here " + "é" * 250 + "\n"]],
    "watchdog": [[2, "SUMMARY: stopped itself\n", ""], [0, "SUMMARY: all fine\n", ""]],
    "review": [[0, "", ""]],
}


def _tick_times():
    from datetime import datetime, timedelta
    from zoneinfo import ZoneInfo
    tz = ZoneInfo("Europe/Amsterdam")
    out, t = [], datetime(2026, 12, 14, 7, 0, tzinfo=tz)
    while t < datetime(2026, 12, 15, 0, 0, tzinfo=tz):
        if not (datetime(2026, 12, 14, 8, 45, tzinfo=tz) <= t < datetime(2026, 12, 14, 17, 0, tzinfo=tz)):   # PC off
            out.append(t)
        t += timedelta(minutes=15)
    out += [datetime(2026, 12, 15, 9, 30, tzinfo=tz), datetime(2026, 12, 19, 12, 0, tzinfo=tz)]       # + a Saturday
    return out


def _tick_py(home, now, args, sent, counts, monkeypatch):
    import sys
    import types
    from src import tick as tick_py
    cur = {}

    def fake_run(cmd, **kw):
        lst = _TICK_FAKE.get(cur["bot"], [[0, "SUMMARY: ok\n", ""]])
        n = counts.get(cur["bot"], 0)
        counts[cur["bot"]] = n + 1
        code, so, se = lst[min(n, len(lst) - 1)]
        return types.SimpleNamespace(returncode=code, stdout=so, stderr=se)
    orig = tick_py.run_bot

    def run_bot(b):
        cur["bot"] = b.name
        return orig(b)
    with monkeypatch.context() as m:
        m.setattr(tick_py, "ROOT", home)
        m.setattr(tick_py, "bots_dir", lambda: (home / "logs" / "bots").mkdir(parents=True, exist_ok=True) or home / "logs" / "bots")
        m.setattr(tick_py, "now_nl", lambda s: now)
        m.setattr(tick_py, "run_bot", run_bot)
        m.setattr(tick_py, "subprocess", types.SimpleNamespace(run=fake_run, TimeoutExpired=subprocess.TimeoutExpired))
        m.setattr(tick_py.notify, "send", lambda text: sent.append(text))
        m.setattr(sys, "argv", ["tick", *args])
        return tick_py.main()


def _tick_files(home):
    import re
    d = home / "logs"
    rd = lambda f: (d / f).read_text(encoding="utf-8") if (d / f).exists() else ""  # noqa: E731
    norm = lambda t: re.sub(r'"secs": [0-9.]+', '"secs": 0', t)  # noqa: E731   wall time of a fake run
    return {"state": norm(rd("bots/state.json")), "history": norm(rd("bots/history.jsonl")),
            "alerts": rd("alerts.log"), "tick": [ln.split(" ", 1)[1] for ln in rd("tick.log").splitlines()],
            "running": (d / "bots" / "running.json").exists()}


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
def test_phase6_scheduler_runner_identical(tmp_path, monkeypatch, capsys):
    """A simulated Monday of scheduler ticks (PC off 08:45-17:00, a bot not ready yet, a failing trader that recovers,
    a guard that never finishes, a bot with no SUMMARY line, a weekend tick), then --run and --list: logs/bots/state.json,
    history.jsonl, alerts.log, tick.log, every phone message and the printed output identical. Bot processes are
    faked the same way on both sides (tick's subprocess.run / $TB_TICK_FAKE)."""
    import os
    import shutil
    py_home, rs_home = tmp_path / "py", tmp_path / "rs"
    for h in (py_home, rs_home):
        (h / "logs").mkdir(parents=True)
    shutil.copytree(ROOT / "config", rs_home / "config")
    fake = tmp_path / "fake"
    fake.mkdir()
    for k, v in _TICK_FAKE.items():
        (fake / f"{k}.json").write_text(json.dumps(v))
    sent, counts = [], {}
    notes = tmp_path / "sent.jsonl"
    steps = [(t, []) for t in _tick_times()] + [(_tick_times()[-3], ["--run", "review"]), (_tick_times()[-3], ["--list"])]
    for now, args in steps:
        capsys.readouterr()
        assert _tick_py(py_home, now, args, sent, counts, monkeypatch) == 0
        py_out = capsys.readouterr().out
        env = dict(os.environ, TB_ROOT=str(rs_home), TB_NOW=now.isoformat(), TB_TICK_FAKE=str(fake), TB_NOTIFY_LOG=str(notes))
        p = subprocess.run([str(TB), "tick", *args], env=env, capture_output=True, text=True, encoding="utf-8", timeout=60)
        assert p.returncode == 0, (now, p.stderr)
        rs_sent = [json.loads(ln) for ln in notes.read_text(encoding="utf-8").splitlines()] if notes.exists() else []
        where = (now.isoformat(), args)
        assert rs_sent == sent, where
        assert p.stdout == py_out, where
        assert _tick_files(rs_home) == _tick_files(py_home), where
    st = json.loads((py_home / "logs" / "bots" / "state.json").read_text())
    assert st["trader_eu"]["done"] and st["trader_eu"]["fail_alerted"] and st["missed_alerted"]["guard_pm"]
    assert any(m.startswith("⏸️") for m in sent) and any(m.startswith("⚠️") for m in sent)


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
@pytest.mark.parametrize("session", ["eu", "us"])
def test_phase6_scanner_identical(bot_home, session):
    """`tb scanner eu|us` = `python -m src.bots.scanner`: logs/plan_<run>.json (minus made_at), logs/watchlist.json,
    SUMMARY and exit code, for an empty and the real state, on the saved prices."""
    base, states, _ = bot_home
    run = {"eu": "evening", "us": "us_evening"}[session]
    for name, st in states.items():
        py, rs = _run_both(base, st, [session], module="src.bots.scanner", sub=("scanner",))
        assert (rs["code"], rs["summary"]) == (py["code"], py["summary"]), (name, py["stderr"][-1500:], rs["stderr"][-1500:])
        plans = [json.loads((x["home"] / "logs" / f"plan_{run}.json").read_text()) for x in (py, rs)]
        for p in plans:
            p.pop("made_at")
        assert _norm_rep(plans[1]) == _norm_rep(plans[0]), name
        import re
        wl = [re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d", "<time>", (x["home"] / "logs" / "watchlist.json").read_text())
              for x in (py, rs)]                                    # written at: wall clock
        assert wl[1] == wl[0], name
        assert rs["log"] == py["log"], name


# ---------------------------------------------------------------- phase 8: the IBKR client on a recording fake gateway

def _gw_account():
    from tests.fake_gateway import Account
    return Account(contracts={"CSPX": {"conId": 1001, "exchange": "LSEETF", "currency": "USD"},
                              "SAP": {"conId": 1002, "exchange": "IBIS", "primaryExch": "IBIS", "currency": "EUR", "rule": 27},
                              "REJECT": {"conId": 1003, "exchange": "NYSE", "currency": "USD"}},
                   positions=[("CSPX", 10, 600.0), ("AAPL", 3, 190.0), ("SAP", 0, 0.0)],
                   orders=[dict(orderId=50, clientId=7, permId=555, symbol="SAP", action="SELL", qty=5, type="STP", lmt=0.0, aux=180.0,
                                tif="GTC", ref="STP-SAP-20261211", status="Submitted"),
                           dict(orderId=51, clientId=7, permId=556, symbol="CSPX", action="BUY", qty=2, type="LMT", lmt=601.0, aux=0.0,
                                tif="DAY", ref="20261211-core-CSPX-BUY", status="PreSubmitted"),
                           dict(orderId=52, clientId=9, permId=557, symbol="CSPX", action="SELL", qty=1, type="LMT", lmt=650.0, aux=0.0,
                                tif="DAY", ref="other-client", status="Submitted")],
                   execs=[dict(execId="e1", orderId=40, clientId=7, permId=444, symbol="CSPX", side="BOT", shares=4, price=610.5,
                               ref="20261211-core-CSPX-BUY", comm=1.25, ccy="USD"),
                          dict(execId="e2", orderId=41, clientId=7, permId=445, symbol="SAP", side="SLD", shares=2, price=190.25,
                               ref="20261211-eu_rs-SAP-SELL", comm=2.0, ccy="EUR")])


_GW_SPECS = {"CSPX": {"symbol": "CSPX", "exchange": "LSEETF", "currency": "USD", "secType": "STK"},
             "SAP": {"symbol": "SAP", "exchange": "IBIS", "currency": "EUR", "secType": "STK"},
             "REJECT": {"symbol": "REJECT", "exchange": "NYSE", "currency": "USD", "secType": "STK"}}
_GW_OPS = [["account_id"], ["net_liq_usd"], ["usd_per", "EUR"], ["usd_per", "USD"], ["positions"], ["other_positions"],
           ["open_orders"], ["executions"], ["round_price", "SAP", 123.456, "BUY"], ["round_price", "SAP", 123.456, "SELL"],
           ["round_price", "SAP", 9.9971, "SELL"], ["round_price", "CSPX", 612.347, "BUY"],
           ["place_limit", "CSPX", "BUY", 3, 612.34, "R1"], ["place_stop", "SAP", 5, 170.5, "S1"],
           ["place_bracket", "SAP", 4, 200.25, 180.0, "R2", "S2"], ["modify_stop", "STP-SAP-20261211", 175.0],
           ["modify_limit", "R1", 611.0], ["modify_stop", "nope", 1.0], ["cancel", "R2"], ["place_limit", "REJECT", "BUY", 1, 10.0, "R3"],
           ["open_orders"], ["positions"]]


def _gw_python(readonly=False):
    import os
    from tests.fake_gateway import FakeGateway
    import src.broker as B
    gw = FakeGateway(_gw_account())
    old = {k: os.environ.get(k) for k in ("IBKR_HOST", "IBKR_PORT", "IBKR_CLIENT_ID")}
    os.environ.update(IBKR_HOST="127.0.0.1", IBKR_PORT=str(gw.port), IBKR_CLIENT_ID="7")
    ld, B.load_dotenv = B.load_dotenv, (lambda *a, **k: None)
    try:
        b = B.IBKRBroker({"universe": {k: {"ibkr": v} for k, v in _GW_SPECS.items()}, "broker": {"mode": "paper"}},
                         keys=list(_GW_SPECS), readonly=readonly)
        res = []
        for op in ([] if readonly else _GW_OPS) + ([["open_orders"], ["executions"], ["positions"]] if readonly else []):
            try:
                r = getattr(b, op[0])(*op[1:])
            except Exception as e:  # noqa: BLE001
                r = {"Err": str(e)}
            if op[0] == "open_orders":
                r = [[o.ref, o.ticker, o.action, int(o.qty), o.kind, float(o.price)] for o in r]
            elif op[0] == "executions":
                r = [[o.ref, o.ticker, o.action, o.qty, o.price, o.commission] for o in r]
            elif op[0] == "positions":
                r = sorted([k, v] for k, v in r.items())
            elif isinstance(r, float) and op[0] in ("net_liq_usd", "usd_per"):
                r = {"Ok": r}
            elif r is None:
                r = None
            res.append(r)
        b.close()
    finally:
        B.load_dotenv = ld
        for k, v in old.items():
            os.environ.pop(k) if v is None else os.environ.__setitem__(k, v)
    return res, gw


def _gw_rust(tmp_path, readonly=False):
    from tests.fake_gateway import FakeGateway
    gw = FakeGateway(_gw_account())
    ops = ([] if readonly else _GW_OPS) + ([["open_orders"], ["executions"], ["positions"]] if readonly else [])
    sc = tmp_path / f"gw{int(readonly)}.json"
    sc.write_text(json.dumps({"client_id": 7, "readonly": readonly, "specs": [[k, v] for k, v in _GW_SPECS.items()], "ops": ops}))
    p = subprocess.run([str(TC), "ibkr", str(gw.port), str(sc)], capture_output=True, text=True, timeout=120)
    assert p.returncode == 0, p.stderr
    res = json.loads(p.stdout)
    for op, r in zip(ops, res):
        if op[0] == "positions":
            r[:] = sorted(r)
    return [({"Err": r} if isinstance(r, str) and op[0] in ("place_limit", "place_stop", "place_bracket", "modify_stop",
                                                              "modify_limit", "cancel") else r) for op, r in zip(ops, res)], gw


def _orders_sent(gw):
    """PLACE_ORDER and CANCEL_ORDER requests, with order ids renumbered by first appearance."""
    ids, out = {}, []
    num = lambda i: ids.setdefault(i, len(ids))  # noqa: E731
    for mid, d in gw.sessions[0]:
        if mid == 3:
            d = json.loads(json.dumps(d))
            d["orderId"] = num(d["orderId"])
            if d["order"].get("parentId"):
                d["order"]["parentId"] = num(d["order"]["parentId"])
            d["order"].pop("clientId", None)         # 0 on new orders in both; the server's id on a modification
            out.append((mid, d))
        elif mid == 4:
            out.append((mid, {**d, "orderId": num(d["orderId"])}))
    return out


@pytest.mark.skipif(not TC.exists(), reason="tc not built")
def test_phase8_ibkr_client_identical_on_fake_gateway(tmp_path):
    """The Rust IBKR client and src/broker.py IBKRBroker (ib_async) against the same scripted paper account on a
    recording fake gateway: every Broker call returns the same (account, net value in USD, FX, positions, other
    positions, open orders, executions with USD commission only, tick rounding both ways, a rejected order, a missing
    stop), and every order / cancel request carries the same fields (limit, stop, bracket parent + child, modified
    stop and limit, cancel)."""
    py, gp = _gw_python()
    rs, gr = _gw_rust(tmp_path)
    for op, a, b in zip(_GW_OPS, py, rs):
        if isinstance(a, dict) and "Err" in a:
            assert isinstance(b, dict) and "Err" in b, op
            if op[0] != "place_limit":           # ib_async words a rejection with its own log text
                assert a == b, op
            continue
        assert a == b, op
    po, ro = _orders_sent(gp), _orders_sent(gr)
    assert len(po) == len(ro)
    for a, b in zip(po, ro):
        assert a == b
    # the startup: the same account requests (the Rust client asks for 7 days of executions)
    rk = [m for m, _ in gr.sessions[0]]
    assert rk[:4] == [71, 61, 5, 6] and 7 in rk
    ex = next(d for m, d in gr.sessions[0] if m == 7)
    assert ex["executionFilter"] == {"clientId": 0, "lastNDays": 7}
    gp.close()
    gr.close()


@pytest.mark.skipif(not TC.exists(), reason="tc not built")
def test_phase8_ibkr_readonly_sees_every_client(tmp_path):
    """Read-only (the watchdog): all clients' open orders are seen, nothing is ever placed or cancelled."""
    py, gp = _gw_python(readonly=True)
    rs, gr = _gw_rust(tmp_path, readonly=True)
    assert py == rs
    assert any(o[0] == "other-client" for o in rs[0])
    assert not [m for m, _ in gr.sessions[0] if m in (3, 4)]


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
def test_phase8_guard_reconciles_fills_while_no_bot_ran(tmp_path):
    """`tb morning` on the paper account (a fake gateway) after orders filled while no bot ran and IBKR no longer
    reports their executions: the core buy and the sleeve bracket buy are booked from the position change (at their
    reference price, with an ALERT saying so), the sleeve gets its stop record and the stop is moved under the fill,
    nothing is left pending, and a pending order whose position did NOT move is left alone (reported as ended)."""
    import os
    import shutil
    from tests.fake_gateway import Account, FakeGateway
    home = tmp_path / "home"
    shutil.copytree(ROOT / "config", home / "config")
    (home / "logs").mkdir()
    state = {"cash": 50000.0, "core": {"ticker": "CSPX", "shares": 8, "cost": 4800.0, "entry_px": 600.0, "entry_date": "2026-12-01"},
             "sleeves": [], "last_equity": 60000.0, "last_run": "2026-12-11",
             "pending": [{"ref": "20261211-core-CSPX-BUY", "ticker": "CSPX", "action": "BUY", "qty": 2, "book": "core",
                          "date": "2026-12-11", "filled": 0, "ref_px": 601.0, "fx": 1.0},
                         {"ref": "20261211-eu_rs-SAP-BUY", "ticker": "SAP", "action": "BUY", "qty": 5, "book": "eu_rs",
                          "date": "2026-12-11", "filled": 0, "ref_px": 200.0, "fx": 1.17, "stop_ref": "STP-SAP-20261211"},
                         {"ref": "20261211-eu_rs-ASML-BUY", "ticker": "ASML", "action": "BUY", "qty": 1, "book": "eu_rs",
                          "date": "2026-12-11", "filled": 0, "ref_px": 700.0, "fx": 1.17, "stop_ref": "STP-ASML-20261211"}]}
    (home / "logs" / "state.json").write_text(json.dumps(state, indent=2))
    gw = FakeGateway(Account(contracts={"CSPX": {"conId": 1001, "exchange": "LSEETF", "currency": "USD"},
                                        "SAP": {"conId": 1002, "exchange": "IBIS", "currency": "EUR"},
                                        "ASML": {"conId": 1004, "exchange": "AEB", "currency": "EUR"},
                                        "CNDX": {"conId": 1005, "exchange": "LSEETF", "currency": "USD"},
                                        "IGLN": {"conId": 1006, "exchange": "LSEETF", "currency": "USD"}},
                             positions=[("CSPX", 10, 600.0), ("SAP", 5, 200.0)],
                             orders=[dict(orderId=61, clientId=7, permId=661, symbol="SAP", action="SELL", qty=5, type="STP",
                                          lmt=0.0, aux=170.0, tif="GTC", ref="STP-SAP-20261211", status="Submitted", parentId=60)]))
    (home / ".env").write_text(f"IBKR_HOST=127.0.0.1\nIBKR_PORT={gw.port}\nIBKR_CLIENT_ID=7\n")
    env = dict(os.environ, TB_ROOT=str(home), TB_NO_SEND="1")
    p = subprocess.run([str(TB), "morning"], cwd=home, env=env, capture_output=True, text=True, encoding="utf-8", timeout=120)
    assert p.returncode == 0, p.stdout + p.stderr
    st = json.loads((home / "logs" / "state.json").read_text())
    assert st["core"]["shares"] == 10
    assert [t["ticker"] for t in st["sleeves"]] == ["SAP"] and st["sleeves"][0]["shares"] == 5
    assert st["sleeves"][0]["entry_px"] == 200.0 and st["sleeves"][0]["stop_ref"] == "STP-SAP-20261211"
    assert st["pending"] == []                                   # ASML: neither open nor filled -> ended 0/1
    run = json.loads((home / "logs" / "runs.jsonl").read_text().splitlines()[-1])
    assert sum("filled while no bot ran" in f for f in run["fills"]) == 2
    assert any("20261211-eu_rs-ASML-BUY ended with 0/1" in f for f in run["fills"])
    assert run["stops"] == ["STOP moved SAP 170.0 -> 176.0 (under the fill price)"]
    moved = [d for m, d in gw.sessions[-1] if m == 3]
    assert len(moved) == 1 and moved[0]["orderId"] == 61 and moved[0]["order"]["orderType"] == "STP"
    assert moved[0]["order"]["auxPrice"] == 176.0 and moved[0]["order"]["orderRef"] == "STP-SAP-20261211"
    gw.close()


_LIVE_PY = r'''
import json, sys
from datetime import datetime
from zoneinfo import ZoneInfo
from src.config import load_settings
from src.bot import connect, load_state
from src.bots import live
live.notify.send = lambda text: open("logs/sent.txt", "a", encoding="utf-8").write(text + "\n---\n")
now = datetime.fromisoformat(sys.argv[1])
opens = json.loads(sys.argv[2])
live.todays_open = lambda s, t, n: opens.get(t)
s = load_settings()
print(json.dumps(live.cycle(s, now, offline_broker=connect(s, True, load_state(s)))))
'''


def _live_state():
    return {"cash": 80000.0, "core": {"ticker": "CSPX", "shares": 30, "cost": 18000.0, "entry_px": 600.0, "entry_date": "2026-12-01"},
            "last_equity": 100000.0, "last_run": "2026-12-11",
            "sleeves": [{"ticker": "WKL", "book": "eu_rs", "shares": 48, "entry_px": 93.86, "entry_date": "2026-12-14", "currency": "EUR",
                         "fx_in": 1.17, "stop_px": 82.6, "stop_ref": "STP-WKL-20261211", "entry_ref": "20261211-eu_rs-WKL-BUY"}],
            "pending": [{"ref": "20261211-eu_rs-SAP-BUY", "ticker": "SAP", "action": "BUY", "qty": 5, "book": "eu_rs", "date": "2026-12-11",
                         "filled": 0, "ref_px": 200.0, "fx": 1.17, "stop_ref": "STP-SAP-20261211"},
                        {"ref": "20261211-eu_rs-ASML-BUY", "ticker": "ASML", "action": "BUY", "qty": 1, "book": "eu_rs", "date": "2026-12-11",
                         "filled": 0, "ref_px": 700.0, "fx": 1.17, "stop_ref": "STP-ASML-20261211"},
                        {"ref": "20261211-eu_rs-SAN-BUY", "ticker": "SAN", "action": "BUY", "qty": 1000, "book": "eu_rs", "date": "2026-12-11",
                         "filled": 0, "ref_px": 100.0, "fx": 1.17, "stop_ref": "STP-SAN-20261211"},
                        {"ref": "20261211-eu_rs-RAND-BUY", "ticker": "RAND", "action": "BUY", "qty": 20, "book": "eu_rs", "date": "2026-12-11",
                         "filled": 10, "ref_px": 41.5, "fx": 1.17, "stop_ref": "STP-RAND-20261211"},
                        {"ref": "20261211-us_rs-ADP-BUY", "ticker": "ADP", "action": "BUY", "qty": 3, "book": "us_rs", "date": "2026-12-11",
                         "filled": 0, "ref_px": 300.0, "fx": 1.0, "stop_ref": "STP-ADP-20261211"},
                        {"ref": "20261211-core-CSPX-BUY", "ticker": "CSPX", "action": "BUY", "qty": 2, "book": "core", "date": "2026-12-11",
                         "filled": 0, "ref_px": 601.0, "fx": 1.0}]}


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
@pytest.mark.parametrize("now,final", [("2026-12-14T09:10:00+01:00", False), ("2026-12-14T09:03:00+01:00", False),
                                       ("2026-12-14T18:30:00+01:00", True), ("2026-12-14T18:30:00+01:00", False)])
def test_phase8_live_executor_cycle_identical(tmp_path, now, final):
    """One cycle of the always-on executor (offline fake broker): stops become final, gap retries (re-priced, opened
    too high, no open price, over the order-size rule; already part-filled, core and us_rs-at-09:00 as Python has it),
    and "nothing to do" (no connection, nothing written). Return value, state.json, runs.jsonl (minus "at" is equal
    too: same fixed clock), phone text and the log lines (minus the time) identical."""
    import os
    import shutil
    import sys
    opens = {"SAP": 202.0, "ASML": 720.0, "SAN": 100.5, "RAND": 41.0, "CSPX": 600.0}
    out = {}
    for side in ("py", "rs"):
        h = tmp_path / side
        shutil.copytree(ROOT / "config", h / "config")
        (h / "logs").mkdir(parents=True)
        st = _live_state()
        if final:
            st["sleeves"][0]["stop_final"] = True
        (h / "logs" / "state.json").write_text(json.dumps(st, indent=2))
        if side == "py":
            shutil.copytree(ROOT / "src", h / "src", ignore=shutil.ignore_patterns("__pycache__"))
            p = subprocess.run([sys.executable, "-c", _LIVE_PY, now, json.dumps(opens)], cwd=h, capture_output=True, text=True,
                               encoding="utf-8", timeout=120, env=dict(os.environ, PYTHONPATH=str(h)))
        else:
            env = dict(os.environ, TB_ROOT=str(h), TB_NOW=now, TB_LIVE_OPENS=json.dumps(opens), TB_NOTIFY_LOG=str(h / "logs" / "sent.jsonl"))
            p = subprocess.run([str(TB), "live", "--cycle-offline"], cwd=h, capture_output=True, text=True, encoding="utf-8", timeout=120, env=env)
        assert p.returncode == 0, p.stderr
        rd = lambda f: (h / "logs" / f).read_text(encoding="utf-8") if (h / "logs" / f).exists() else None  # noqa: E731
        sent = rd("sent.txt") if side == "py" else rd("sent.jsonl")
        if side == "rs" and sent:
            sent = "".join(json.loads(ln) + "\n---\n" for ln in sent.splitlines())
        out[side] = {"ret": json.loads(p.stdout.strip().splitlines()[-1]), "state": rd("state.json"), "runs": rd("runs.jsonl"),
                     "sent": sent, "log": [ln.split(" ", 1)[1] for ln in (rd("bot.log") or "").splitlines()],
                     "alerts": [ln.split(" ", 1)[1] for ln in (rd("alerts.log") or "").splitlines()]}
    assert out["rs"] == out["py"]
    if now.startswith("2026-12-14T09:10"):
        assert any(m.startswith("retry SAP") for m in out["py"]["ret"]) and len(out["py"]["ret"]) == 4
    if final:
        assert out["py"]["ret"] == [] and out["py"]["runs"] is None


_WD_PY = r'''
import sys
from datetime import datetime
from src.bots import watchdog, live
now = datetime.fromisoformat(sys.argv[1])
watchdog.now_nl = lambda s: now
live.now_nl = lambda s: now
watchdog.notify.send = lambda text: open("logs/sent.txt", "a", encoding="utf-8").write(text + "\n---\n")
sys.argv = ["watchdog", *sys.argv[2:]]
sys.exit(watchdog.main())
'''


def _sorted_diff(text: str) -> str:
    """Sort the items of every "{'K': (a, b), ...}" repr in a text (Python's set order varies per process)."""
    import re
    return re.sub(r"\{'[^{}]*?\)\}", lambda m: "{" + ", ".join(sorted(re.findall(r"'[^']*': \(-?\d+, -?\d+\)", m.group(0)))) + "}", text)


def _wd_home(h, now, case):
    import os
    import shutil
    import time
    shutil.copytree(ROOT / "config", h / "config")
    (h / "logs" / "bots").mkdir(parents=True)
    st = {"cash": 50000.0, "core": {"ticker": "CSPX", "shares": 10, "cost": 6000.0, "entry_px": 600.0, "entry_date": "2026-12-01"},
          "last_equity": 60000.0, "last_run": "2026-12-11",
          "sleeves": [{"ticker": "SAP", "book": "eu_rs", "shares": 5, "entry_px": 200.0, "entry_date": "2026-12-14", "currency": "EUR",
                       "fx_in": 1.17, "stop_px": 176.0, "stop_ref": "STP-SAP-20261211", "entry_ref": "x"},
                      {"ticker": "ASML", "book": "eu_rs", "shares": 2, "entry_px": 700.0, "entry_date": "2026-12-14", "currency": "EUR",
                       "fx_in": 1.17, "stop_px": 616.0, "stop_ref": "STP-ASML-20261211", "entry_ref": "y"}],
          "pending": [{"ref": "20261211-us_rs-ADP-BUY", "ticker": "ADP", "action": "BUY", "qty": 3, "book": "us_rs", "date": "2026-12-11",
                       "filled": 0, "ref_px": 300.0, "fx": 1.0}]}
    (h / "logs" / "state.json").write_text(json.dumps(st, indent=2))
    d = h / "data" / "live"
    d.mkdir(parents=True)
    for k, rows in {"CSPX": [("2026-12-10", 598.0), ("2026-12-11", 601.5)], "SAP": [("2026-12-10", 199.0), ("2026-12-11", None)],
                    "ASML": [("2026-12-11", 705.25)]}.items():
        (d / f"{k}.csv").write_text("Date,Open,High,Low,Close,Volume\n" + "".join(
            f"{day},{c or ''},{c or ''},{c or ''},{c or ''},1000\n" for day, c in rows))
    ds = {"eu": {"day": "2026-12-14", "saved": 61, "tickers": 63, "at": "2026-12-14T18:31:02+01:00", "failed": ["A", "B", "C", "D", "E", "F"],
                 "fx": {"EUR": 1.1764705882352942, "GBP": 1.33}},
          "us": {"day": "2026-12-11", "saved": 120, "tickers": 120, "at": "2026-12-11T22:40:00+01:00"}}
    if case != "nodata":
        (h / "logs" / "data_status.json").write_text(json.dumps(ds))
    (h / "logs" / "bots" / "state.json").write_text(json.dumps({
        "trader_eu": {"date": "2026-12-14", "last_code": 1}, "guard": {"date": "2026-12-14", "last_code": 0},
        "scout": {"date": "2026-12-13", "last_code": 1}, "radar_us": {"date": "2026-12-14", "last_code": None},
        "lab": {"date": "2026-12-14", "last_code": 3}, "missed_alerted": {"guard_pm": "2026-12-14"}}))
    (h / "logs" / "bots" / "live.json").write_text(json.dumps({"running": True, "pid": 1, "started": "2026-12-14T09:00:00+01:00",
                                                               "last_cycle": "2026-12-14T15:58:30+01:00", "cycles": 418, "events": 3, "last": ""}))
    (h / "logs" / "bots" / "watchdog_alerted.json").write_text(json.dumps({"Pause": "2026-12-14", "Bots": "2026-12-13"}))
    for f in (h / "logs" / "bots" / "scout.lock", h / "logs" / "bot.lock"):
        f.write_text("1")
        os.utime(f, (time.time() - 7200, time.time() - 7200))
    (h / "logs" / "bots" / "lab.lock").write_text("1")
    if case != "nodata":
        (h / "PAUSE").write_text("created by the bot on 2026-12-12: " + "x" * 200 + "\n")


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
@pytest.mark.parametrize("now,case", [("2026-12-14T16:00:00+01:00", "ibkr"), ("2026-12-14T09:20:00+01:00", "ibkr"),
                                      ("2026-12-14T23:10:00+01:00", "offline"), ("2026-12-14T23:10:00+01:00", "nodata"),
                                      ("2026-12-19T12:00:00+01:00", "offline")])
def test_phase6_watchdog_identical(tmp_path, now, case):
    """The watchdog in temp homes: IBKR checks on the fake gateway (positions differ, a stop missing, a waiting order
    gone, other positions, book vs IBKR with a ffilled price and EUR via data_status fx) and the local checks (data
    late / in, failed bots, live executor in market hours, stale locks, PAUSE, once-a-day alerts). health.json,
    watchdog_alerted.json, alerts.log, the phone text and the SUMMARY line identical."""
    import os
    import sys
    from tests.fake_gateway import Account, FakeGateway
    gw = FakeGateway(Account(contracts={"CSPX": {"conId": 1001, "exchange": "LSEETF", "currency": "USD"},
                                        "SAP": {"conId": 1002, "exchange": "IBIS", "currency": "EUR"},
                                        "ASML": {"conId": 1004, "exchange": "AEB", "currency": "EUR"},
                                        "ADP": {"conId": 1007, "exchange": "SMART", "currency": "USD"},
                                        "CNDX": {"conId": 1005, "exchange": "LSEETF", "currency": "USD"},
                                        "IGLN": {"conId": 1006, "exchange": "LSEETF", "currency": "USD"}},
                             positions=[("CSPX", 10, 600.0), ("SAP", 4, 200.0), ("AAPL", 3, 150.0)],
                             orders=[dict(orderId=61, clientId=7, permId=661, symbol="SAP", action="SELL", qty=5, type="STP",
                                          lmt=0.0, aux=176.0, tif="GTC", ref="STP-SAP-20261211", status="Submitted", parentId=0)]))
    args = [] if case == "ibkr" else ["--offline"]
    out = {}
    for side in ("py", "rs"):
        h = tmp_path / side
        _wd_home(h, now, case)
        (h / ".env").write_text(f"IBKR_HOST=127.0.0.1\nIBKR_PORT={gw.port}\nIBKR_CLIENT_ID=7\n")
        if side == "py":
            import shutil
            shutil.copytree(ROOT / "src", h / "src", ignore=shutil.ignore_patterns("__pycache__"))
            p = subprocess.run([sys.executable, "-c", _WD_PY, now, *args], cwd=h, capture_output=True, text=True, encoding="utf-8",
                               timeout=120, env=dict(os.environ, PYTHONPATH=str(h)))
        else:
            env = dict(os.environ, TB_ROOT=str(h), TB_NOW=now, TB_NOTIFY_LOG=str(h / "logs" / "sent.jsonl"))
            p = subprocess.run([str(TB), "watchdog", *args], cwd=h, capture_output=True, text=True, encoding="utf-8", timeout=120, env=env)
        assert p.returncode == 0, p.stderr
        rd = lambda f: (h / "logs" / f).read_text(encoding="utf-8") if (h / "logs" / f).exists() else None  # noqa: E731
        sent = rd("sent.txt") if side == "py" else rd("sent.jsonl")
        if side == "rs" and sent:
            sent = "".join(json.loads(ln) + "\n---\n" for ln in sent.splitlines())
        out[side] = {"health": rd("health.json"), "alerted": rd("bots/watchdog_alerted.json"), "alerts": rd("alerts.log"),
                     "sent": sent, "summary": [ln for ln in p.stdout.splitlines() if ln.startswith("SUMMARY")]}
    gw.close()
    for side in out:      # Python builds the positions diff from a set: its key order changes per process
        for k, v in out[side].items():
            if isinstance(v, str):
                out[side][k] = _sorted_diff(v)
    diff = {k: (out["py"][k], out["rs"][k]) for k in out["py"] if out["py"][k] != out["rs"][k]}
    assert not diff, json.dumps(diff, indent=1)
    names = [c["name"] for c in json.loads(out["py"]["health"])["checks"]]
    if case == "ibkr":
        assert {"Positions", "Other positions", "Stop-losses", "Waiting orders", "Book vs IBKR"} <= set(names)


_RV_PY = r'''
import sys
from datetime import datetime
from src.bots import review
now = datetime.fromisoformat(sys.argv[1])
review.now_nl = lambda s: now
review.notify.send = lambda text: open("logs/sent.txt", "a", encoding="utf-8").write(text + "\n---\n") and False  # = $TB_NOTIFY_LOG
sys.argv = ["review", *sys.argv[2:]]
sys.exit(review.main())
'''


def _rv_home(h, case):
    import shutil
    shutil.copytree(ROOT / "config", h / "config")
    (h / "logs" / "bots").mkdir(parents=True)
    st = {"cash": 41234.567, "core": {"ticker": "IGLN", "shares": 542, "cost": 39000.0, "entry_px": 71.8475, "entry_date": "2026-12-07"},
          "last_equity": 99876.5, "last_run": "2026-12-14",
          "sleeves": [{"ticker": "SAN", "book": "eu_rs", "shares": 46, "entry_px": 98.33, "entry_date": "2026-12-14", "currency": "EUR",
                       "fx_in": 1.17, "stop_px": 86.53, "stop_ref": "STP-SAN-20261211"},
                      {"ticker": "WKL", "shares": 48, "entry_px": 93.86, "stop_px": 82.6, "stop_ref": "STP-WKL-20261211"}],
          "pending": [{"ref": "r1", "ticker": "ADP", "action": "BUY", "qty": 18, "book": "us_rs", "filled": 5},
                      {"ref": "r2", "ticker": "APP", "action": "BUY", "qty": 13}]}
    if case == "empty":
        st = {"cash": 100000.0, "core": {"ticker": "", "shares": 0}, "sleeves": [], "pending": [], "last_equity": None, "last_run": None}
        st.pop("last_equity")
    (h / "logs" / "state.json").write_text(json.dumps(st, indent=2))
    if case == "empty":
        return
    runs = [{"at": "2026-12-14T09:16:02+01:00", "cmd": "morning", "dry_run": False, "fills": ["filled BUY 46 SAN @ 98.33 (eu_rs)"],
             "stops": [], "notes": ["still open: BUY 13 APP (r2)"]},
            {"at": "2026-12-14T18:16:00+01:00", "cmd": "evening", "dry_run": True, "orders": ["BUY 999 CSPX LMT 600.00"], "equity": 100.0},
            {"at": "2026-12-14T18:17:00+01:00", "cmd": "evening", "run": "evening", "dry_run": False, "equity": 100123.25,
             "gross_after": 0.951, "fx": {"EUR": 1.1764705882352942},
             "orders": ["BUY 46 SAN LMT 98.82 EUR (eu_rs)", "BUY 120 CNDX LMT 1300.5 (core)", "SELL 48 WKL LMT 90.10 EUR", "junk line"],
             "notes": ["still open: BUY 13 APP (r2)", "eu_rs: 2 slot(s) free"]},
            {"at": "2026-12-13T22:16:00+01:00", "cmd": "us-evening", "equity": 5.0},
            {"day": "2026-12-14", "cmd": "us-evening", "run": "us_evening", "dry_run": False, "equity": 100200.0, "gross_after": 0.5,
             "stopped": "core CSPX: bot owns 10, broker shows 8", "orders": []},
            "not json {"]
    (h / "logs" / "runs.jsonl").write_text("\n".join(r if isinstance(r, str) else json.dumps(r) for r in runs) + "\n")
    (h / "logs" / "trades.csv").write_text("ticker,book,entry_date,entry_px,exit_date,exit_px,shares,currency,ret,pnl_usd,why\n"
                                           "RAND,eu_rs,2026-12-01,41.5000,2026-12-14,39.0000,109,EUR,-0.0602,-318.75,stop\n"
                                           "IGLN,core,2026-12-07,74.3400,2026-12-14,71.8725,940,USD,-0.0332,-2349.12,core trim\n"
                                           "X,us,2026-12-01,1.0,2026-12-13,2.0,1,USD,1.0,1.0,exit\n")
    (h / "logs" / "alerts.log").write_text("2026-12-14T09:16:02 [ALERT]   ALERT: 20261211-core-IGLN-BUY filled while no bot ran " + "y" * 300 + "\n"
                                           "2026-12-13T10:00:00 [ALERT] old one\n")
    (h / "logs" / "health.json").write_text(json.dumps({"at": "2026-12-14T23:15:00+01:00", "checks": [
        {"name": "Positions", "level": "bad", "detail": "bot vs IBKR differ"}, {"name": "Pause", "level": "warn", "detail": "paused"},
        {"name": "Bots", "level": "ok", "detail": "fine"}]}))
    (h / "logs" / "bots" / "state.json").write_text(json.dumps({
        "guard_am": {"date": "2026-12-14", "done": True, "summary": "2 fill(s) recorded", "last_code": 0},
        "trader_eu": {"date": "2026-12-14", "done": False, "last_code": 1},
        "data_eu": {"date": "2026-12-14", "done": True},
        "review": {"date": "2026-12-13", "done": True}}))
    (h / "logs" / "bots" / "review.json").write_text(json.dumps({"2026-12-10": 99000.0, "2026-12-11": 99500, "2026-12-15": 1.0}))
    if case == "paused":
        (h / "PAUSE").write_text("created by the bot on 2026-12-12: " + "z" * 300)


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
@pytest.mark.parametrize("case,args", [("full", []), ("paused", ["--no-send"]), ("empty", [])])
def test_phase6_review_identical(tmp_path, case, args):
    """The evening review in temp homes: book change since the last review, holdings, orders / fills / closed trades,
    the bots list, the order-size / max-gross / stopped-run checks, watchdog problems, alerts, pause; the .md report,
    review.json, the phone digest and the SUMMARY line identical."""
    import os
    import shutil
    import sys
    now = "2026-12-14T23:30:00+01:00"
    out = {}
    for side in ("py", "rs"):
        h = tmp_path / side
        _rv_home(h, case)
        if side == "py":
            shutil.copytree(ROOT / "src", h / "src", ignore=shutil.ignore_patterns("__pycache__"))
            p = subprocess.run([sys.executable, "-c", _RV_PY, now, *args], cwd=h, capture_output=True, text=True, encoding="utf-8",
                               timeout=120, env=dict(os.environ, PYTHONPATH=str(h)))
        else:
            env = dict(os.environ, TB_ROOT=str(h), TB_NOW=now, TB_NOTIFY_LOG=str(h / "logs" / "sent.jsonl"))
            p = subprocess.run([str(TB), "review", *args], cwd=h, capture_output=True, text=True, encoding="utf-8", timeout=120, env=env)
        assert p.returncode == 0, p.stderr
        rd = lambda f: (h / f).read_text(encoding="utf-8") if (h / f).exists() else None  # noqa: E731
        sent = rd("logs/sent.txt") if side == "py" else rd("logs/sent.jsonl")
        if side == "rs" and sent:
            sent = "".join(json.loads(ln) + "\n---\n" for ln in sent.splitlines())
        out[side] = {"md": rd("reports/review/2026-12-14.md"), "hist": rd("logs/bots/review.json"), "sent": sent,
                     "summary": [ln for ln in p.stdout.splitlines() if ln.startswith("SUMMARY")]}
    assert out["rs"] == out["py"]
    if case == "full":
        assert "PROBLEM: BUY 120 CNDX" in out["py"]["md"] and "STOPPED" in out["py"]["md"]


_YF_PY = r'''
import json, pathlib, sys, tempfile
import yfinance as yf
import yfinance.data as yd
yf.set_tz_cache_location(tempfile.mkdtemp())
rec = pathlib.Path(sys.argv[1])

class R:
    status_code = 200
    def __init__(self, sym):
        self.sym = sym
        self.text = (rec / f"{sym}.json").read_text()
    def json(self):
        return json.loads(self.text)

def get(self, url, params=None, timeout=30, **kw):
    return R(url.rsplit("/", 1)[1])
yd.YfData.get = get
yd.YfData.cache_get = get
from src.data import download_many
print(json.dumps(download_many(json.loads(sys.argv[2]), sys.argv[3], folder="live")))
'''


def _yf_answer(sym, zone, gmt, rows, divs=None, ts_only=False):
    """A chart API answer: rows = [(utc seconds, open, high, low, close, adjclose, volume)]."""
    meta = {"currency": "EUR", "symbol": sym, "exchangeName": "X", "fullExchangeName": "X", "instrumentType": "EQUITY",
            "firstTradeDate": 892105200, "regularMarketTime": 1765800000, "hasPrePostMarketData": False, "gmtoffset": gmt,
            "timezone": "X", "exchangeTimezoneName": zone, "regularMarketPrice": 1.0, "priceHint": 2,
            "currentTradingPeriod": {k: {"timezone": "X", "start": 1765785600, "end": 1765816200, "gmtoffset": gmt}
                                     for k in ("pre", "regular", "post")},
            "dataGranularity": "1d", "range": "", "validRanges": ["1d", "5d", "1mo", "3mo", "6mo", "1y", "2y", "5y", "10y", "ytd", "max"]}
    if not rows:
        return {"chart": {"result": [{"meta": meta, "indicators": {"quote": [{}], "adjclose": [{}]}}], "error": None}}
    res = {"meta": meta, "timestamp": [r[0] for r in rows],
           "indicators": {"quote": [{"open": [r[1] for r in rows], "high": [r[2] for r in rows], "low": [r[3] for r in rows],
                                     "close": [r[4] for r in rows], "volume": [r[6] for r in rows]}],
                          "adjclose": [{"adjclose": [r[5] for r in rows]}]}}
    if divs:
        res["events"] = {"dividends": {str(t): {"amount": a, "date": t} for t, a in divs}}
    return {"chart": {"result": [res], "error": None}}


def _yf_recordings(d):
    import calendar
    from datetime import datetime, timedelta
    utc = lambda y, m, dd, h=0, mi=0: calendar.timegm((y, m, dd, h, mi, 0))  # noqa: E731
    days = [datetime(2026, 10, 19) + timedelta(days=i) for i in range(30)]
    days = [x for x in days if x.weekday() < 5]
    a = []
    for i, x in enumerate(days):
        h = 7 if x < datetime(2026, 10, 25) else 8                    # 08:00 London: BST then GMT
        px = 100 + i * 0.37
        a.append((utc(x.year, x.month, x.day, h), px, px * 1.01, px * 0.99, px + 0.1, px + 0.1, 1000 + i))
    a[3] = (a[3][0], None, a[3][2], a[3][3], a[3][4], a[3][5], 5)       # no open: dropped by _clean
    a[5] = (a[5][0], 0.0, 0.0, 0.0, 0.0, 0.0, 0)                         # all zero: not returned (keepna=False)
    a[7] = a[7][:6] + (None,)                                            # no volume: 0
    a.append((a[-1][0] + 8 * 3600 + 35 * 60, a[-1][1], 150.0, 90.0, 120.123456789, 120.123456789, 99999))  # live row
    b = []
    for i, x in enumerate(days[:-2]):
        stamp = utc(x.year, x.month, x.day) - (2 if x < datetime(2026, 10, 25) else 1) * 3600   # 23:00 the day before
        px = 50 + i * 0.123456
        adj = px * (0.98 if i < 8 else 1.0)
        b.append((stamp, px, px + 1, px - 1, px, adj, 2_000_000 + i * 17))
    c = []
    for i, x in enumerate(days):
        if i % 4 == 1:
            continue                                                     # fewer dates than the others
        h = 13 if x < datetime(2026, 11, 1) else 14                      # 09:30 New York (EDT then EST)
        stamp = utc(x.year, x.month, x.day, h, 30) if i != 6 else utc(x.year, x.month, x.day, 2, 0) - 86400 + 3600 * 0
        px = 300 + i
        c.append((stamp, px, px + 2, px - 2, px + 1, (px + 1) * 0.995, 3_000_000 + i))
    for sym, zone, gmt, rows, divs in (("TBA.L", "Europe/London", 0, a, None),
                                       ("TBB.DE", "Europe/Berlin", 3600, b, [(b[8][0], 1.25)]),
                                       ("TBC", "America/New_York", -18000, c, None),
                                       ("TBE.AS", "Europe/Amsterdam", 3600, [], None)):
        (d / f"{sym}.json").write_text(json.dumps(_yf_answer(sym, zone, gmt, rows, divs)))


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
def test_phase6_yahoo_download_identical(tmp_path):
    """The data bot's Yahoo download on recorded chart answers (no network): yfinance 1.8 (src.data.download_many)
    vs the Rust client. Time zones with summer time, Yahoo's 22:00/23:00 stamps, a duplicated live row, rows with no
    open / all zero / no volume, dividends (adjclose != close), a ticker with fewer dates (float volume) and an empty
    answer: the CSV files byte-identical, saved / failed keys identical."""
    import os
    import shutil
    import sys
    rec = tmp_path / "rec"
    rec.mkdir()
    _yf_recordings(rec)
    pairs = {"A": "TBA.L", "B": "TBB.DE", "C": "TBC", "E": "TBE.AS"}
    py, rs = tmp_path / "py", tmp_path / "rs"
    for h in (py, rs):
        shutil.copytree(ROOT / "config", h / "config")
    shutil.copytree(ROOT / "src", py / "src", ignore=shutil.ignore_patterns("__pycache__"))
    p = subprocess.run([sys.executable, "-c", _YF_PY, str(rec), json.dumps(pairs), "2026-01-01"], cwd=py, capture_output=True,
                       text=True, encoding="utf-8", timeout=120, env=dict(os.environ, PYTHONPATH=str(py)))
    assert p.returncode == 0, p.stderr
    r = subprocess.run([str(TB), "yahoo", "live", "2026-01-01", *[f"{k}={v}" for k, v in pairs.items()]], capture_output=True, text=True,
                       encoding="utf-8", timeout=120, env=dict(os.environ, TB_ROOT=str(rs), TB_YAHOO_DIR=str(rec)))
    assert r.returncode == 0, r.stderr
    assert json.loads(r.stdout) == dict(zip(("ok", "failed"), json.loads(p.stdout.strip().splitlines()[-1])))
    for k in pairs:
        a, b = py / "data" / "live" / f"{k}.csv", rs / "data" / "live" / f"{k}.csv"
        assert a.exists() == b.exists(), k
        if a.exists():
            assert b.read_text() == a.read_text(), k
    assert (py / "data" / "live" / "A.csv").read_text().count("\n") > 15


_DB_PY = _YF_PY.replace('''from src.data import download_many
print(json.dumps(download_many(json.loads(sys.argv[2]), sys.argv[3], folder="live")))''', '''from datetime import datetime
from src.bots import data_bot
now = datetime.fromisoformat(sys.argv[2])
data_bot.now_nl = lambda s: now
sys.exit(data_bot.main(sys.argv[3]))''')


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
@pytest.mark.parametrize("session,last", [("eu", "2026-12-14"), ("us", "2026-12-11")])
def test_phase6_data_bot_identical(tmp_path, session, last):
    """The data bot (`tb data_bot eu|us`) on recorded answers for every ticker it needs (+ FX for eu), one of them
    failing: data/live files, logs/data_status.json (minus the timing) and the SUMMARY line identical; exit 0 when
    tonight's bar is in, 3 when it isn't."""
    import calendar
    import os
    import re
    import shutil
    import sys
    from datetime import date, timedelta
    from src.bot import needed_keys, new_state
    s = load_settings()
    keys = needed_keys(s, new_state(s), "evening" if session == "eu" else "us_evening")
    syms = {s["universe"][k]["yahoo"] if k in s["universe"] else k for k in keys}
    syms |= {f"{c}USD=X" for c in {v["ibkr"]["currency"] for v in s["universe"].values()} - {"USD"}}
    rec = tmp_path / "rec"
    rec.mkdir()
    end = date.fromisoformat(last)
    days = [end - timedelta(days=i) for i in range(40)][::-1]
    days = [d for d in days if d.weekday() < 5]
    for n, sym in enumerate(sorted(syms)):
        rows = [] if n == 3 else [(calendar.timegm((d.year, d.month, d.day, 9, 0, 0)), 10 + n + i * 0.01, 11 + n, 9 + n,
                                   10.5 + n + i * 0.01, 10.4 + n + i * 0.01, 1000 * n + i) for i, d in enumerate(days)]
        (rec / f"{sym.replace('/', '_')}.json").write_text(json.dumps(_yf_answer(sym, "Europe/London", 0, rows)))
    now = "2026-12-14T23:40:00+01:00"
    out = {}
    for side in ("py", "rs"):
        h = tmp_path / side
        shutil.copytree(ROOT / "config", h / "config")
        if side == "py":
            shutil.copytree(ROOT / "src", h / "src", ignore=shutil.ignore_patterns("__pycache__"))
            p = subprocess.run([sys.executable, "-c", _DB_PY, str(rec), now, session], cwd=h, capture_output=True, text=True,
                               encoding="utf-8", timeout=300, env=dict(os.environ, PYTHONPATH=str(h)))
        else:
            p = subprocess.run([str(TB), "data_bot", session], cwd=h, capture_output=True, text=True, encoding="utf-8", timeout=300,
                               env=dict(os.environ, TB_ROOT=str(h), TB_NOW=now, TB_YAHOO_DIR=str(rec)))
        st = json.loads((h / "logs" / "data_status.json").read_text())
        st[session]["seconds"] = 0
        files = {f.name: f.read_text() for f in sorted((h / "data" / "live").glob("*.csv"))}
        summ = [re.sub(r"in [0-9.]+s", "in Xs", ln) for ln in p.stdout.splitlines() if ln.startswith("SUMMARY")]
        out[side] = {"code": p.returncode, "status": st, "files": files, "summary": summ}
    assert out["rs"]["code"] == out["py"]["code"] == (0 if session == "eu" else 3), out["py"]["summary"]
    assert out["rs"] == out["py"]
    assert len(out["py"]["files"]) > 20


_RADAR_PY = _YF_PY.replace('''from src.data import download_many
print(json.dumps(download_many(json.loads(sys.argv[2]), sys.argv[3], folder="live")))''', '''from datetime import datetime
from src.bots import radar
now = datetime.fromisoformat(sys.argv[2])
radar.now_nl = lambda s: now
sys.exit(radar.main())''')


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
@pytest.mark.parametrize("now", ["2026-12-14T17:00:00+01:00", "2026-12-14T12:00:00+01:00"])
def test_phase6_radar_identical(tmp_path, now):
    """The breakout radar on made-up histories + recorded live bars of today (no network): a breakout, a near one, one
    far below, one whose latest Yahoo bar is yesterday's, one held, one too big for one order, and outside US hours.
    logs/radar_us.json (minus the timing) and the SUMMARY line identical."""
    import calendar
    import os
    import re
    import shutil
    import sys
    from datetime import date, timedelta
    from src.bots.radar import us_lists
    s = load_settings()
    tks = list(us_lists(s))[:8]
    rec = tmp_path / "rec"
    rec.mkdir()
    days = [d for d in (date(2026, 12, 11) - timedelta(days=i) for i in range(400)) if d.weekday() < 5][:260][::-1]
    shape = {0: (1.001, 1.05), 1: (1.001, 0.995), 2: (0.999, 0.9), 3: (1.001, 1.05), 4: (1.0005, 1.02), 5: (1.002, 1.01),
             6: (1.001, 1.0), 7: (1.0, 1.3)}
    out = {}
    for side in ("py", "rs"):
        h = tmp_path / side
        shutil.copytree(ROOT / "config", h / "config")
        (h / "logs").mkdir()
        (h / "logs" / "state.json").write_text(json.dumps({"cash": 1000.0, "core": {"ticker": "", "shares": 0}, "pending": [],
                                                          "last_equity": 9000.0, "last_run": None,
                                                          "sleeves": [{"ticker": tks[4], "shares": 1, "stop_ref": "x"}]}))
        live = h / "data" / "live"
        live.mkdir(parents=True)
        for n, tk in enumerate(tks):
            g, jump = shape[n]
            px = [20.0 + n * 37.3]
            for _ in days[1:]:
                px.append(px[-1] * g * (1.004 if len(px) % 3 == 0 else 0.997))
            (live / f"{tk}.csv").write_text("Date,Open,High,Low,Close,Volume\n" + "".join(
                f"{d},{p},{p},{p},{p},100\n" for d, p in zip(days, px)))
            sym = s["universe"][tk]["yahoo"] if tk in s["universe"] else tk
            day = date(2026, 12, 11) if n == 3 else date(2026, 12, 14)
            last = px[-1] * jump * (40 if n == 6 else 1)
            stamp = calendar.timegm((day.year, day.month, day.day, 14, 30, 0))
            (rec / f"{sym}.json").write_text(json.dumps(_yf_answer(sym, "America/New_York", -18000,
                                                                   [(stamp, last, last, last, last, last, 5000)])))
        if side == "py":
            shutil.copytree(ROOT / "src", h / "src", ignore=shutil.ignore_patterns("__pycache__"))
            p = subprocess.run([sys.executable, "-c", _RADAR_PY, str(rec), now], cwd=h, capture_output=True, text=True,
                               encoding="utf-8", timeout=300, env=dict(os.environ, PYTHONPATH=str(h)))
        else:
            p = subprocess.run([str(TB), "radar"], cwd=h, capture_output=True, text=True, encoding="utf-8", timeout=300,
                               env=dict(os.environ, TB_ROOT=str(h), TB_NOW=now, TB_YAHOO_DIR=str(rec)))
        f = h / "logs" / "radar_us.json"
        st = json.loads(f.read_text()) if f.exists() else None
        if st:
            st["seconds"] = 0
        out[side] = {"code": p.returncode, "radar": st, "summary": [ln for ln in p.stdout.splitlines() if ln.startswith("SUMMARY")],
                     "err": p.stderr[-300:] if p.returncode else ""}
    assert out["rs"] == out["py"]
    if now.endswith("17:00:00+01:00"):
        rows = out["py"]["radar"]["rows"]
        assert out["py"]["radar"]["checked"] == 7 and any(r["breakout"] for r in rows) and any(not r["breakout"] for r in rows)


_RET_PY = r'''
import sys
from datetime import datetime
from src.bots import retire
now = datetime.fromisoformat(sys.argv[1])
retire.now_nl = lambda s: now
retire.notify.send = lambda text: open("logs/sent.txt", "a", encoding="utf-8").write(text + "\n---\n") and False
sys.argv = ["retire", *sys.argv[2:]]
sys.exit(retire.main())
'''


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
@pytest.mark.parametrize("args", [[], ["--dry-run"]])
def test_phase6_retire_runner_identical(tmp_path, args):
    """The retire bot in temp homes (a copy of config/ and results/, never the real ones) where two books now fail:
    the printed verdicts, config/auto_books.toml ([[retired]] entries), logs/bots/research_queue.json (minus the
    time), the phone text and the SUMMARY line identical; a second run retires nothing more."""
    import os
    import re
    import shutil
    import sys
    now = "2026-12-14T23:50:00+01:00"
    out = {}
    for side in ("py", "rs"):
        h = tmp_path / side
        shutil.copytree(ROOT / "config", h / "config", ignore=shutil.ignore_patterns("*.lock", "*.tmp"))
        (h / "logs" / "bots").mkdir(parents=True)
        (h / "results" / "lock").mkdir(parents=True)
        (h / "results" / "history").mkdir()
        for f in (ROOT / "results").glob("sleeves*_train.csv"):
            shutil.copy(f, h / "results" / f.name)
        for f in (ROOT / "results" / "lock").glob("sleeves*.json"):
            shutil.copy(f, h / "results" / "lock" / f.name)
        hs = json.loads((ROOT / "results" / "history" / "summary.json").read_text(encoding="utf-8"))
        for r in hs["rows"]:
            if r["book"] in ("us_rs", "sleeve"):
                r["pass"], r["why"] = False, f'only 2 trades; "{r["book"]}" test'
        (h / "results" / "history" / "summary.json").write_text(json.dumps(hs))
        (h / "logs" / "bots" / "research_queue.json").write_text(json.dumps([{"basket": "etf", "book": "x", "why": "y", "at": "z", "done": True}]))
        runs = []
        for _ in range(2):
            if side == "py":
                if not (h / "src").exists():
                    shutil.copytree(ROOT / "src", h / "src", ignore=shutil.ignore_patterns("__pycache__"))
                p = subprocess.run([sys.executable, "-c", _RET_PY, now, *args], cwd=h, capture_output=True, text=True, encoding="utf-8",
                                   timeout=120, env=dict(os.environ, PYTHONPATH=str(h)))
            else:
                p = subprocess.run([str(TB), "retire", *args], cwd=h, capture_output=True, text=True, encoding="utf-8", timeout=120,
                                   env=dict(os.environ, TB_ROOT=str(h), TB_NOW=now, TB_NOTIFY_LOG=str(h / "logs" / "sent.jsonl")))
            assert p.returncode == 0, p.stderr
            runs.append(p.stdout)
        rd = lambda f: (h / f).read_text(encoding="utf-8") if (h / f).exists() else None  # noqa: E731
        sent = rd("logs/sent.txt") if side == "py" else rd("logs/sent.jsonl")
        if side == "rs" and sent:
            sent = "".join(json.loads(ln) + "\n---\n" for ln in sent.splitlines())
        q = json.loads(rd("logs/bots/research_queue.json"))
        for x in q[1:]:
            assert re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d", x.pop("at"))
        out[side] = {"stdout": runs, "auto": rd("config/auto_books.toml"), "queue": q, "sent": sent}
    assert out["rs"] == out["py"]
    if not args:
        assert out["py"]["auto"].count("[[retired]]") == (ROOT / "config" / "auto_books.toml").read_text().count("[[retired]]") + 2
        assert "none retired" in out["py"]["stdout"][1]


_SC_PY = r'''
import sys
from datetime import datetime
from src.bots import scout
now = datetime.fromisoformat(sys.argv[1])
scout.now_nl = lambda s: now
fake = sys.argv[2]
scout._py = lambda: fake
scout.notify.send = lambda text: open("logs/sent.txt", "a", encoding="utf-8").write(text + "\n---\n") and False
sys.argv = ["scout", *sys.argv[3:]]
sys.exit(scout.main())
'''

_TRAIN_LOG = """TRAINING FUNNEL [eu50] 2022-01-01 -> 2024-12-31  gates: ...
idea        trades  avg_trade  profit_factor  worst_neighbor_pf   pass
dip_buy         41    0.0012           1.05               0.98  False
breakout        77    0.0101           1.62               1.41   True
rsi2            52    0.0090           1.48               1.30   True

Survivors: ['breakout', 'rsi2']   (per-ticker breakdown: results/sleeves_eu50_train_by_ticker.csv)
"""
_LOCK_LOG = """long history: 100 saved, 0 failed []
HISTORY {hv} dip_buy on nasdaq100: 212 trades, PF 1.31, avg 0.0061, good years 71%
LOCKED TEST 2025-01-01 -> latest (run once)

idea      trades  avg_trade  profit_factor   pass
dip_buy       {rows}
"""


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
@pytest.mark.parametrize("case", ["train", "lock_pass", "lock_fail", "hist_fail", "lock_none", "research", "research_done"])
def test_phase6_scout_identical(tmp_path, case):
    """The scout in temp homes: collecting a finished training job (proposals, known / traded ideas skipped), a
    finished locked test (pass -> new book in auto_books.toml, fail, history fail, no result -> retry), starting the
    next approved proposal's locked test and the nightly training of untested ideas (jobs go to a harmless program),
    stale locks and oversized logs. proposals.json, scout_ops.json, scout_job.json, auto_books.toml, the phone text,
    the SUMMARY line and the lock files left identical (pid, log path and start time of a started job aside)."""
    import os
    import re
    import shutil
    import sys
    import time
    now = "2026-12-14T23:40:00+01:00"
    fake_py = r"C:\Windows\System32\whoami.exe"
    mode = ["research"] if case.startswith("research") else ["ops"]
    out = {}
    for side in ("py", "rs"):
        h = tmp_path / side
        shutil.copytree(ROOT / "config", h / "config", ignore=shutil.ignore_patterns("*.lock", "*.tmp"))
        bd = h / "logs" / "bots"
        bd.mkdir(parents=True)
        (h / "results").mkdir()
        if case == "research_done":
            for _, sfx in [("etf", ""), ("stocks", "_stocks"), ("nasdaq100", "_nasdaq100"), ("sp500", "_sp500"), ("eu50", "_eu50"),
                           ("metals", "_metals")]:
                (h / "results" / f"sleeves{sfx}_train.csv").write_text(
                    "idea,trades,profit_factor\n" + "".join(f"{i},10,1.1\n" for i in signals.SLEEVE_IDEAS))
        elif case == "research":
            (h / "results" / "sleeves_train.csv").write_text("idea,trades\nbreakout,3\n\"dip_buy\",4\n")
        props = [{"id": "eu50:rsi2", "basket": "eu50", "idea": "rsi2", "label": "EU large caps", "status": "rejected",
                  "created": "2026-12-01T23:00:00+01:00", "train": {}, "history": ["01 Dec 23:00 passed training (2022-24)"]},
                 {"id": "nasdaq100:dip_buy", "basket": "nasdaq100", "idea": "dip_buy", "label": "Nasdaq-100",
                  "status": "locked test running", "created": "2026-12-02T23:00:00+01:00", "train": {"profit_factor": "1.4"},
                  "history": ["02 Dec 23:00 passed training (2022-24)"]}]
        if case in ("lock_none", "research"):
            props.append({"id": "sp500:breakout", "basket": "sp500", "idea": "breakout", "label": "S&P 500", "status": "approved",
                          "created": "2026-12-03T23:00:00+01:00", "train": {}, "history": ["x"]})
        (bd / "proposals.json").write_text(json.dumps(props, indent=1))
        log = bd / "job.log"
        if case == "train":
            log.write_text(_TRAIN_LOG)
            job = {"kind": "train", "basket": "eu50", "pid": 0, "log": str(log), "started": "x", "ideas": ["dip_buy", "breakout", "rsi2", "rs_leader"]}
        elif case.startswith("lock") or case == "hist_fail":
            log.write_text(_LOCK_LOG.format(hv="FAIL" if case == "hist_fail" else "PASS",
                                            rows={"lock_pass": "61    0.0050           1.33   True", "lock_fail": "58   -0.0010           0.91  False",
                                                  "hist_fail": "", "lock_none": ""}[case]))
            job = {"kind": "lock", "basket": "nasdaq100", "pid": 0, "log": str(log), "started": "x", "proposal": "nasdaq100:dip_buy"}
        else:
            job = None
        if job:
            (bd / "scout_job.json").write_text(json.dumps(job))
        (bd / "scout_ops.json").write_text(json.dumps({"at": "x", "actions": ["old action"], "job": None}))
        for f, age in ((bd / "scout.lock", 7200), (bd / "data_eu.lock", 7200), (h / "logs" / "bot.lock", 7200), (bd / "radar_us.lock", 60)):
            f.write_text("1")
            os.utime(f, (time.time() - age, time.time() - age))
        if case == "train":
            (h / "logs" / "tick.log").write_text("".join(f"line {i}\n" for i in range(400_000)))
        if side == "py":
            shutil.copytree(ROOT / "src", h / "src", ignore=shutil.ignore_patterns("__pycache__"))
            p = subprocess.run([sys.executable, "-c", _SC_PY, now, fake_py, *mode], cwd=h, capture_output=True, text=True,
                               encoding="utf-8", timeout=120, env=dict(os.environ, PYTHONPATH=str(h)))
        else:
            p = subprocess.run([str(TB), "scout", *mode], cwd=h, capture_output=True, text=True, encoding="utf-8", timeout=120,
                               env=dict(os.environ, TB_ROOT=str(h), TB_NOW=now, TB_PYTHON=fake_py,
                                        TB_NOTIFY_LOG=str(h / "logs" / "sent.jsonl")))
        assert p.returncode == 0, p.stderr
        rd = lambda f: (h / f).read_text(encoding="utf-8") if (h / f).exists() else None  # noqa: E731
        sent = rd("logs/sent.txt") if side == "py" else rd("logs/sent.jsonl")
        if side == "rs" and sent:
            sent = "".join(json.loads(ln) + "\n---\n" for ln in sent.splitlines())

        def strip_job(j):
            if j:
                assert j.pop("log").replace("\\", "/").endswith(f"logs/bots/scout_{j['kind']}_{j['basket']}.log")
                assert j.pop("pid") > 0 and re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d", j.pop("started"))
            return j
        ops = json.loads(rd("logs/bots/scout_ops.json"))
        strip_job(ops["job"])
        jb = rd("logs/bots/scout_job.json")
        tl = rd("logs/tick.log")
        out[side] = {"props": rd("logs/bots/proposals.json"), "ops": ops, "job": strip_job(json.loads(jb)) if jb else None,
                     "auto": rd("config/auto_books.toml"), "sent": sent, "tick_log": (len(tl), tl[:30]) if tl else None,
                     "summary": [ln for ln in p.stdout.splitlines() if ln.startswith("SUMMARY")],
                     "locks": sorted(f.name for f in [*bd.glob("*.lock"), *(h / "logs").glob("*.lock")])}
    diff = {k: (out["py"][k], out["rs"][k]) for k in out["py"] if out["py"][k] != out["rs"][k]}
    assert not diff, json.dumps(diff, indent=1, default=str)[:6000]
    if case == "lock_pass":
        assert "[equity.nasdaq100_dip_buy]" in out["py"]["auto"]


_LAB_PY = r'''
import sys
from src.bots import lab
fake = sys.argv[1]
sys.executable = fake
sys.argv = ["lab", "tick"]
sys.exit(lab.main())
'''


@pytest.mark.skipif(not TB.exists(), reason="tb not built")
@pytest.mark.parametrize("case", ["busy", "recent", "due", "first", "off"])
def test_phase6_lab_tick_identical(tmp_path, case):
    """The algo lab's scheduler hook: a run still busy, the last one too recent, one due (started detached on a
    harmless program), the first ever, the lab switched off. SUMMARY, lab_job.json (minus pid / time) and the run log
    header identical."""
    import os
    import re
    import shutil
    import sys
    from datetime import datetime, timedelta
    fake_py = r"C:\Windows\System32\whoami.exe"
    started = {"busy": datetime.now() - timedelta(minutes=50), "recent": datetime.now() - timedelta(minutes=10),
               "due": datetime.now() - timedelta(minutes=31)}.get(case)
    out = {}
    for side in ("py", "rs"):
        h = tmp_path / side
        shutil.copytree(ROOT / "config", h / "config", ignore=shutil.ignore_patterns("*.lock", "*.tmp"))
        if case == "off":
            t = (h / "config" / "settings.toml").read_text(encoding="utf-8")
            (h / "config" / "settings.toml").write_text(t.replace("[lab]\nenabled = true", "[lab]\nenabled = false"), encoding="utf-8")
        bd = h / "logs" / "bots"
        bd.mkdir(parents=True)
        if started:
            (bd / "lab_job.json").write_text(json.dumps({"pid": os.getpid() if case == "busy" else 0,
                                                         "started": started.isoformat(timespec="seconds")}))
        if side == "py":
            shutil.copytree(ROOT / "src", h / "src", ignore=shutil.ignore_patterns("__pycache__"))
            p = subprocess.run([sys.executable, "-c", _LAB_PY, fake_py], cwd=h, capture_output=True, text=True, encoding="utf-8",
                               timeout=120, env=dict(os.environ, PYTHONPATH=str(h)))
        else:
            p = subprocess.run([str(TB), "lab", "tick"], cwd=h, capture_output=True, text=True, encoding="utf-8", timeout=120,
                               env=dict(os.environ, TB_ROOT=str(h), TB_PYTHON=fake_py))
        assert p.returncode == 0, p.stderr
        job = json.loads((bd / "lab_job.json").read_text()) if (bd / "lab_job.json").exists() else None
        if job and case in ("due", "first"):
            assert job.pop("pid") > 0
            assert abs((datetime.fromisoformat(job.pop("started")) - datetime.now()).total_seconds()) < 60
        log = (bd / "lab_run.log").read_text(encoding="utf-8") if (bd / "lab_run.log").exists() else ""
        out[side] = {"summary": [ln for ln in p.stdout.splitlines() if ln.startswith("SUMMARY")], "job": job,
                     "log": re.sub(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d", "T", log.split("\n")[0])}
    assert out["rs"] == out["py"]



@pytest.mark.skipif(not TB.exists(), reason="tb not built")
def test_detached_job_does_not_hold_the_schedulers_pipes(tmp_path):
    """A bot that starts a long job (live executor, scout / lab jobs) must return at once when the scheduler captures
    its output: the job may not inherit the capture pipes (Python: close_fds=True). Found at the cut-over: the tick
    waited for the always-on live executor."""
    import os
    import shutil
    import sys
    import time
    h = tmp_path / "h"
    shutil.copytree(ROOT / "config", h / "config", ignore=shutil.ignore_patterns("*.lock", "*.tmp"))
    (h / "logs" / "bots").mkdir(parents=True)
    (h / "src" / "bots").mkdir(parents=True)
    (h / "src" / "__init__.py").write_text("")
    (h / "src" / "bots" / "__init__.py").write_text("")
    (h / "src" / "bots" / "lab.py").write_text("import time\ntime.sleep(40)\n")
    t0 = time.time()
    p = subprocess.run([str(TB), "lab", "tick"], cwd=h, capture_output=True, text=True, encoding="utf-8", timeout=30,
                       env=dict(os.environ, TB_ROOT=str(h), TB_PYTHON=sys.executable))
    took = time.time() - t0
    job = json.loads((h / "logs" / "bots" / "lab_job.json").read_text())
    subprocess.run(["taskkill", "/F", "/PID", str(job["pid"])], capture_output=True)
    assert p.returncode == 0, p.stderr
    assert "started a lab run" in p.stdout
    assert took < 15, f"tb lab tick took {took:.0f} s: the job held the capture pipes"


# ---------------------------------------------------------------- phase 7: the dashboard server

_DASH_PY = r'''
import datetime as _dt, json, pathlib, sys, tempfile
home, now, port, rec = pathlib.Path(sys.argv[1]), _dt.datetime.fromisoformat(sys.argv[2]), int(sys.argv[3]), pathlib.Path(sys.argv[4])
import yfinance as yf
import yfinance.data as yd
yf.set_tz_cache_location(tempfile.mkdtemp())

class R:
    status_code = 200
    def __init__(self, sym):
        self.text = (rec / f"{sym}.json").read_text()
    def json(self):
        return json.loads(self.text)

def get(self, url, params=None, timeout=30, **kw):
    return R(url.rsplit("/", 1)[1])
yd.YfData.get = get
yd.YfData.cache_get = get
sys.path.insert(0, str(home / "dashboard"))
import app

class FDT(_dt.datetime):
    @classmethod
    def now(cls, tz=None):
        return now.astimezone(tz) if tz else now.replace(tzinfo=None)
app.datetime = FDT
from http.server import ThreadingHTTPServer
srv = ThreadingHTTPServer(("127.0.0.1", port), app.Handler)
print("ready", flush=True)
srv.serve_forever()
'''


def _free_port():
    import socket
    with socket.socket() as so:
        so.bind(("127.0.0.1", 0))
        return so.getsockname()[1]


def _dash_home(h, case):
    """A temp project: config, src, dashboard, results (copies), a few price files, reports, and made-up logs."""
    import shutil
    shutil.copytree(ROOT / "config", h / "config", ignore=shutil.ignore_patterns("*.lock", "*.tmp"))
    shutil.copytree(ROOT / "src", h / "src", ignore=shutil.ignore_patterns("__pycache__"))
    shutil.copytree(ROOT / "dashboard", h / "dashboard", ignore=shutil.ignore_patterns("__pycache__"))
    shutil.copytree(ROOT / "results", h / "results")
    (h / "reports" / "review").mkdir(parents=True)
    for f in sorted((ROOT / "reports").glob("*.png"))[:1]:
        shutil.copy(f, h / "reports" / f.name)
    s = load_settings()
    core = [s["core"]["risk_asset"], s["core"]["safe_asset"]]
    for t in [*core, "SAP", "ASML", "CNDX", "IGLN"]:
        if (ROOT / "data" / "raw" / f"{t}.csv").exists():
            (h / "data" / "raw").mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / "data" / "raw" / f"{t}.csv", h / "data" / "raw" / f"{t}.csv")
    us = next(t for t in s["research"]["nasdaq100"]["candidates"] if (ROOT / "data" / "nasdaq100" / f"{t}.csv").exists())
    (h / "data" / "nasdaq100").mkdir(parents=True)
    shutil.copy(ROOT / "data" / "nasdaq100" / f"{us}.csv", h / "data" / "nasdaq100" / f"{us}.csv")
    (h / "data" / "live").mkdir(parents=True)
    rows = (ROOT / "data" / "nasdaq100" / f"{us}.csv").read_text().splitlines()
    (h / "data" / "live" / f"{us}.csv").write_text("\n".join(rows[:1] + rows[-300:]) + "\n")   # newer copy wins in charts
    if case == "empty":
        return us
    L = h / "logs"
    (L / "bots").mkdir(parents=True)
    (h / "reports" / "review" / "2026-12-11.md").write_text("# Review 11 Dec\n\nall fine · ok\n", encoding="utf-8")
    (h / "reports" / "review" / "2026-12-12.md").write_text("# Review 12 Dec\n", encoding="utf-8")
    st = {"cash": 41234.5, "core": {"ticker": core[0], "shares": 10, "cost": 6000.0, "entry_px": 600.25, "entry_date": "2026-12-01"},
          "last_equity": 60000.0, "last_run": "2026-12-11",
          "sleeves": [{"ticker": "SAP", "book": "eu_rs", "shares": 5, "entry_px": 200.0, "entry_date": "2026-12-12", "currency": "EUR",
                       "fx_in": 1.17, "stop_px": 176.0, "stop_ref": "STP-SAP", "entry_ref": "E-SAP"},
                      {"ticker": us, "shares": 3, "entry_px": 150.5, "entry_date": "2026-12-12", "currency": "USD", "stop_px": 130.0}],
          "pending": [{"ref": "x", "ticker": "CNDX", "action": "BUY", "qty": 3, "book": "sleeve", "date": "2026-12-11", "filled": 0}]}
    if us not in s["universe"]:
        st["sleeves"][1]["ticker"] = "ASML"
        st["sleeves"][1]["book"] = "eu_rs"
    (L / "state.json").write_text(json.dumps(st, indent=2))
    runs = [{"at": "2026-12-10T19:00:00+01:00", "cmd": "evening", "dry_run": False, "day": "2026-12-10", "equity": 59000.0, "orders": ["BUY 1 X LMT 1"]},
            {"at": "2026-12-11T19:30:03+01:00", "cmd": "evening", "dry_run": False, "day": "2026-12-11", "orders": [f"BUY 5 SAP LMT 201.5 EUR + STOP 176 (eu_rs)", "BUY 529 IGLN LMT 72.3375 (core)"],
             "core_target": core[0], "equity": 60000.0},
            {"at": "2026-12-11T22:30:42+01:00", "cmd": "us-evening", "dry_run": False, "day": "2026-12-11", "orders": [f"BUY 3 {us} LMT 151.2 + STOP 130"], "equity": 60100.5},
            {"at": "2026-12-12T09:05:00+01:00", "cmd": "morning", "dry_run": False, "fills": ["SAP bought 5 @ 200.0", "STOP SAP 176", "ALERT gap"], "stops": ["STOP SAP"]},
            {"at": "2026-12-12T09:06:00+01:00", "cmd": "morning", "dry_run": False, "fills": ["SAP bought 5 @ 200.0"], "stops": []},
            {"at": "2026-12-12T12:00:00+01:00", "cmd": "now", "dry_run": True, "orders": []},
            {"at": "2026-12-14T19:20:00+01:00", "cmd": "evening", "dry_run": False, "day": "2026-12-14", "stopped": "positions don't match (bot, broker): {'SAP': (5, 4)}", "orders": []},
            {"at": "2026-12-14T19:25:00+01:00", "cmd": "trim-core", "dry_run": False, "orders": ["SELL 1 IGLN LMT 70"]},
            {"at": "2026-12-14T22:31:00+01:00", "cmd": "us-evening", "dry_run": False, "day": "2026-12-14", "orders": [], "equity": 61000.25},
            {"at": "2026-12-14T23:00:00+01:00", "cmd": "live", "dry_run": False, "fills": [], "stops": ["x"], "notes": ["n1"]}]
    (L / "runs.jsonl").write_text("".join(json.dumps(r) + "\n" for r in runs))
    rows = ["ticker,book,entry_date,entry_px,exit_date,exit_px,shares,currency,ret,pnl_usd,why"]
    for i in range(17):
        rows.append(f"SAP,eu_rs,2026-12-1{i % 3},{200 + i},2026-12-1{1 + i % 4},{201 + (i % 5) - 2},{5 + i},EUR,{0.01 * (i % 5 - 2):.4f},{(i % 5 - 2) * 13.37:.2f},\"stop, then exit\"")
    rows.append(f"{us},us_rs,2026-12-11,150,2026-12-12,151.5,3,USD,0.01,4.5,rule exit")
    rows.append(f"{core[1]},core,2026-12-08,74.2798,2026-12-09,71.8827,947,USD,-0.0323,-2304.15,core trim")
    rows.append(f"{core[0]},core,2026-11-08,500,2026-11-09,501,1,USD,nan,,old")
    (L / "trades.csv").write_text("\n".join(rows) + "\n")
    (L / "alerts.log").write_text("".join(f"2026-12-1{i % 5} 10:0{i}:00 [ALERT] {'Positions differ' if i == 3 else 'note ' + str(i)}\n" for i in range(9)))
    (L / "watchlist.json").write_text(json.dumps({"day": "2026-12-14", "rows": [{"ticker": "SAP", "near": 0.5}]}))
    (L / "plan_evening.json").write_text(json.dumps({"day": "2026-12-14", "orders": ["BUY 5 SAP LMT 201.5 EUR + STOP 176", "SELL 2 ASML LMT 700.25", "junk line"]}))
    (L / "radar_us.json").write_text(json.dumps({"at": "x", "rows": [{"t": us, "pct": 1.5}]}))
    (L / "data_status.json").write_text(json.dumps({"eu": {"day": "2026-12-14", "saved": 3}}))
    (L / "health.json").write_text(json.dumps({"at": "y", "checks": [{"name": "Positions", "level": "bad"}]}))
    (L / "bots" / "state.json").write_text(json.dumps({
        "trader_eu": {"date": "2026-12-14", "last_code": 1, "last_start": "2026-12-14T18:20:00", "secs": 12.5, "summary": "boom"},
        "guard_am": {"date": "2026-12-14", "last_code": 0, "done": True}, "scout": {"date": "2026-12-13", "last_code": 2},
        "radar_us": {"date": "2026-12-14", "last_code": None}, "lab": {"date": "2026-12-14", "last_code": 3, "done": False},
        "missed_alerted": {"guard_pm": "2026-12-14"}}))
    (L / "bots" / "history.jsonl").write_text("".join(json.dumps({"at": f"2026-12-14T1{i}:00:00", "bot": "scout", "code": 0}) + "\n" for i in range(8)))
    (L / "bots" / "running.json").write_text(json.dumps({"bot": "lab", "since": "z"}))
    (L / "bots" / "live.json").write_text(json.dumps({"running": True, "cycles": 4}))
    (L / "bots" / "scout_ops.json").write_text(json.dumps({"at": "a", "actions": ["x"], "job": None}))
    (L / "bots" / "proposals.json").write_text(json.dumps([
        {"id": "eu50:rsi2", "basket": "eu50", "idea": "rsi2", "status": "proposed", "history": ["a"]},
        {"id": "sp500:breakout", "basket": "sp500", "idea": "breakout", "status": "proposed", "history": []},
        {"id": "nasdaq100:dip_buy", "status": "rejected", "history": []}], indent=1))
    if case == "paused":
        (h / "PAUSE").write_text("created by the bot: daily loss 3%  \n")
    return us


def _http(port, path, method="GET", body=None, headers=None):
    import urllib.error
    import urllib.request
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=body, method=method, headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, r.headers.get("Content-Type"), r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.headers.get("Content-Type"), e.read()


def _wait_up(port, proc):
    import socket
    import time
    t0 = time.time()
    while time.time() - t0 < 60:
        assert proc.poll() is None, proc.stderr.read() if proc.stderr else "server died"
        with socket.socket() as so:
            if so.connect_ex(("127.0.0.1", port)) == 0:
                return
        time.sleep(0.2)
    raise TimeoutError("server did not start")


TBDASH = ROOT / "rust" / "target" / "release" / "tbdash.exe"


@pytest.mark.skipif(not TBDASH.exists(), reason="tbdash not built")
@pytest.mark.parametrize("case,now", [("full", "2026-12-14T23:45:00+01:00"), ("paused", "2026-12-12T11:00:00+01:00"),
                                      ("empty", "2026-12-15T10:00:00+01:00")])
def test_phase7_dashboard_identical(tmp_path, case, now):
    """The dashboard server, Python (dashboard/app.py) vs Rust (tbdash), each on a temp copy of the project:
    the page, /api/status, /api/live, /api/strategies, /api/chart for held / research / unknown / unpriced tickers,
    the report pictures and the 404s, then the proposal writes (approve, reject, refused ones) and the file they
    leave. Bodies, status codes and content types identical (the order of the core-signal price table aside, which
    Python takes from a set)."""
    import calendar
    import os
    import pathlib
    import sys
    from datetime import date, timedelta
    rec = tmp_path / "rec"
    rec.mkdir()
    today = date.today()
    days = [today - timedelta(days=i) for i in range(40, -1, -1)]
    days = [d for d in days if d.weekday() < 5]
    rows = [(calendar.timegm((d.year, d.month, d.day, 0, 0, 0)), 1.16 + i * 0.001, 1.17, 1.15, 1.16 + i * 0.0013, 1.16 + i * 0.0013, 0)
            for i, d in enumerate(days)]
    (rec / "EURUSD=X.json").write_text(json.dumps(_yf_answer("EURUSD=X", "Europe/London", 0, rows)))
    procs, ports, out = {}, {}, {}
    try:
        for side in ("py", "rs"):
            h = tmp_path / side
            us = _dash_home(h, case)
            ports[side] = _free_port()
            if side == "py":
                procs[side] = subprocess.Popen([sys.executable, "-c", _DASH_PY, str(h), now, str(ports[side]), str(rec)], cwd=h,
                                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                               env=dict(os.environ, PYTHONPATH=str(h)))
            else:
                procs[side] = subprocess.Popen([str(TBDASH), str(ports[side])], cwd=h, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                               text=True, env=dict(os.environ, TB_ROOT=str(h), TB_NOW=now, TB_YAHOO_DIR=str(rec),
                                                        TB_TICK_TASK="Trading-new bot tick"))
        for side in procs:
            _wait_up(ports[side], procs[side])
        s = load_settings()
        gets = ["/", "/api/status", "/api/live", "/api/strategies", f"/api/chart?t={s['core']['risk_asset']}", "/api/chart?t=SAP",
                f"/api/chart?t={us}", "/api/chart?t=NOPE1", "/api/chart?t=", "/api/chart?t=CSPX%27", "/api/chart?t=ASML&x=1",
                f"/api/chart?t={s['research']['sp500']['candidates'][0]}", "/reports/nothing.png", "/reports/../config/settings.toml",
                "/nope", "/api/status?x=1"]
        gets += [f"/reports/{f.name}" for f in sorted((ROOT / "reports").glob("*.png"))[:1]]
        hdr = {"X-Bot-Dashboard": "1", "Content-Type": "application/json"}
        posts = [("/api/proposal", b'{"id": "eu50:rsi2", "action": "approve"}', hdr),
                 ("/api/proposal", b'{"id": "sp500:breakout", "action": "reject"}', hdr),
                 ("/api/proposal", b'{"id": "eu50:rsi2", "action": "approve"}', hdr),
                 ("/api/proposal", b'{"id": "nasdaq100:dip_buy", "action": "delete"}', hdr),
                 ("/api/proposal", b'{"id": "eu50:rsi2", "action": "approve"}', {"Content-Type": "application/json"}),
                 ("/api/other", b'{}', hdr)]
        for side in procs:
            res = {}
            for g in gets:
                code, ctype, body = _http(ports[side], g)
                if g.startswith("/api/status") and code == 200:
                    j = json.loads(body)
                    j["core_signal"]["prices"] = dict(sorted(j["core_signal"]["prices"].items()))
                    body = json.dumps(j, ensure_ascii=False)
                res[g] = (code, ctype, body if isinstance(body, str) else body.decode("utf-8", "replace"))
            for i, (p, b, hd) in enumerate(posts):
                code, ctype, body = _http(ports[side], p, "POST", b, hd)
                res[f"POST {i}"] = (code, ctype, body.decode())
            pf = tmp_path / side / "logs" / "bots" / "proposals.json"
            res["proposals"] = pf.read_text() if pf.exists() else None
            out[side] = res
    finally:
        for p in procs.values():
            p.kill()
    diff = {k: (out["py"][k], out["rs"][k]) for k in out["py"] if out["py"][k] != out["rs"][k]}
    if os.environ.get("TB_DASH_DUMP"):                     # debugging aid: every answer of both servers
        pathlib.Path(os.environ["TB_DASH_DUMP"]).write_text(json.dumps({"diff": diff, "out": out}), encoding="utf-8")
    assert not diff, json.dumps(diff, indent=1)[:8000]
    assert out["py"]["/api/status"][0] == 200 and out["py"]["/api/strategies"][0] == 200
