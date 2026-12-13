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
