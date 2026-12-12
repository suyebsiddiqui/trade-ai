"""Download and cache adjusted daily bars from Yahoo Finance.

Research always runs on the saved copy in data/raw/, so every test sees the same prices.
Run `python -m src.data` to refresh the cache.
"""
from __future__ import annotations

import pandas as pd
import yfinance as yf

from src.config import load_settings, path

FIELDS = ["Open", "High", "Low", "Close", "Volume"]


def cache_file(key: str, folder: str = "raw"):
    """data/raw = frozen research copy; data/live = the bot's own copy, refreshed every evening."""
    return path("data", folder, f"{key}.csv")


def download(key: str, yahoo: str, start: str, folder: str = "raw") -> pd.DataFrame:
    df = yf.download(yahoo, start=start, auto_adjust=True, progress=False)
    if df.empty:
        raise RuntimeError(f"No data returned for {key} ({yahoo})")
    if isinstance(df.columns, pd.MultiIndex):
        df.columns = df.columns.get_level_values(0)
    df = df[FIELDS].dropna(subset=["Open", "Close"])
    df = df[df["Open"] > 0]
    df.index = pd.to_datetime(df.index).tz_localize(None)
    df.index.name = "Date"
    df.to_csv(cache_file(key, folder))
    return df


def _clean(df: pd.DataFrame) -> pd.DataFrame:
    df = df[FIELDS].dropna(subset=["Open", "Close"])
    df = df[df["Open"] > 0]
    df.index = pd.to_datetime(df.index).tz_localize(None)
    df.index.name = "Date"
    return df


def download_many(pairs: dict[str, str], start: str, folder: str = "live", chunk: int = 100) -> tuple[list[str], list[str]]:
    """Batch download {key: yahoo symbol} in chunks (one request per chunk, threaded inside yfinance).
    Same files and format as download(). Returns (saved keys, failed keys); a failed key keeps its old file."""
    ok, failed = [], []
    items = list(pairs.items())
    for i in range(0, len(items), chunk):
        part = dict(items[i:i + chunk])
        try:
            raw = yf.download(list(part.values()), start=start, auto_adjust=True, progress=False,
                              group_by="ticker", threads=True)
        except Exception:  # noqa: BLE001
            failed += list(part)
            continue
        for key, sym in part.items():
            try:
                df = raw[sym] if isinstance(raw.columns, pd.MultiIndex) else raw
                df = _clean(df)
                if df.empty:
                    raise ValueError("empty")
                df.to_csv(cache_file(key, folder))
                ok.append(key)
            except Exception:  # noqa: BLE001
                failed.append(key)
    return ok, failed


def refresh_all(settings: dict | None = None) -> None:
    s = settings or load_settings()
    for key, spec in s["universe"].items():
        df = download(key, spec["yahoo"], s["data"]["download_start"])
        print(f"{key:6s} {spec['yahoo']:8s} {len(df):5d} bars  {df.index[0].date()} -> {df.index[-1].date()}")


def load(key: str, folder: str = "raw") -> pd.DataFrame:
    f = cache_file(key, folder)
    if not f.exists():
        raise FileNotFoundError(f"{f} missing: run `python -m src.data` first")
    return pd.read_csv(f, index_col="Date", parse_dates=True)


def load_panel(keys: list[str], how: str = "inner", folder: str = "raw") -> dict[str, pd.DataFrame]:
    """Return {'open','high','low','close','volume'} -> DataFrame with one column per key.
    how="inner": only dates where every key traded. how="outer": every date any key traded,
    NaN where a key has no bar (e.g. before an ETF existed)."""
    frames = {k: load(k, folder) for k in keys}
    idx = None
    for df in frames.values():
        if idx is None:
            idx = df.index
        else:
            idx = idx.intersection(df.index) if how == "inner" else idx.union(df.index)
    return {f.lower(): pd.DataFrame({k: frames[k][f].reindex(idx) for k in keys}) for f in FIELDS}


if __name__ == "__main__":
    refresh_all()
