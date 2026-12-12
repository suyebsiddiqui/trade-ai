"""Load the settings. Every script gets its settings from here, as one dict, from three files:

  config/settings.toml     your settings: windows, costs, rules, books, risk, broker, bot times (edit by hand)
  config/universe.toml     data: every ticker's Yahoo symbol + IBKR contract, and the research basket lists
  config/auto_books.toml   books the scout (after your Approve) and the algo lab add; written only via add_auto_book

A key may live in one file only (a clash is an error, never a silent override). An [equity.*] book may say
`candidates_from = "research.sp500"` instead of repeating a long list; it is resolved here into `candidates`.
"""
from __future__ import annotations

import os
import time
import tomllib
from contextlib import contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SETTINGS_PATH = ROOT / "config" / "settings.toml"
UNIVERSE_PATH = ROOT / "config" / "universe.toml"
AUTO_BOOKS_PATH = ROOT / "config" / "auto_books.toml"


def _merge(into: dict, add: dict, where: str = "") -> None:
    for k, v in add.items():
        if k in into and isinstance(into[k], dict) and isinstance(v, dict):
            _merge(into[k], v, f"{where}{k}.")
        elif k in into:
            raise ValueError(f"config: '{where}{k}' is set in two config files")
        else:
            into[k] = v


def _resolve(s: dict, ref: str) -> list:
    node = s
    for part in ref.split("."):
        node = node[part]
    return list(node["candidates"])


def load_settings(path: Path | None = None) -> dict:
    main = path is None or Path(path) == SETTINGS_PATH
    with open(SETTINGS_PATH if path is None else path, "rb") as f:
        s = tomllib.load(f)
    if main:
        for extra in (UNIVERSE_PATH, AUTO_BOOKS_PATH):
            if extra.exists():
                with open(extra, "rb") as f:
                    _merge(s, tomllib.load(f))
    for e in s.get("equity", {}).values():
        if "candidates_from" in e and "candidates" not in e:
            e["candidates"] = _resolve(s, e["candidates_from"])
    for r in s.get("retired", []):                       # retired by src/bots/retire.py: watch only from now on
        e = s.get("equity", {}).get(r.get("book"))
        if e is not None:
            e["trade"], e["retired"] = False, r.get("why", "retired")
    return s


def path(*parts: str) -> Path:
    """Project-relative path; creates the parent folder."""
    p = ROOT.joinpath(*parts)
    p.parent.mkdir(parents=True, exist_ok=True)
    return p


# ------------------------------------------------------------------ machine writes (scout, lab): one door, locked
@contextmanager
def _auto_lock(wait: float = 30.0):
    lock = AUTO_BOOKS_PATH.with_suffix(".lock")
    t0 = time.time()
    while True:
        try:
            fd = os.open(lock, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
            break
        except FileExistsError:
            if time.time() - lock.stat().st_mtime > 300:
                lock.unlink(missing_ok=True)               # left over from a crash
            elif time.time() - t0 > wait:
                raise TimeoutError("config/auto_books.toml is busy")
            time.sleep(0.5)
    try:
        yield
    finally:
        os.close(fd)
        lock.unlink(missing_ok=True)


def _write_auto(text: str) -> None:
    tomllib.loads(text)                                    # never write a file that doesn't parse
    tmp = AUTO_BOOKS_PATH.with_suffix(".toml.tmp")
    tmp.write_text(text, encoding="utf-8")
    tmp.replace(AUTO_BOOKS_PATH)                           # readers never see a half-written file


def add_auto_book(book: str, block: str) -> bool:
    """Append one [equity.<book>] table. False if the book exists already (in any config file)."""
    with _auto_lock():
        if book in load_settings().get("equity", {}):
            return False
        text = AUTO_BOOKS_PATH.read_text(encoding="utf-8") if AUTO_BOOKS_PATH.exists() else ""
        _write_auto(text.rstrip("\n") + "\n" + block.strip("\n") + "\n")
        load_settings()                                     # the merged config must still load (no clashes)
        return True


def retire_book(book: str, why: str, at: str) -> bool:
    """Mark a book retired (any book, yours or auto): it stops opening trades. False if it was retired already.
    Written as a [[retired]] entry in auto_books.toml, so your settings.toml is never edited."""
    with _auto_lock():
        if any(r.get("book") == book for r in load_settings().get("retired", [])):
            return False
        text = AUTO_BOOKS_PATH.read_text(encoding="utf-8") if AUTO_BOOKS_PATH.exists() else ""
        why = why.replace('"', "'")
        _write_auto(text.rstrip("\n") + f'\n\n[[retired]]\nbook = "{book}"\nat = "{at}"\nwhy = "{why}"\n')
        return True


def set_auto_book_watch_only(book: str, why: str) -> bool:
    """Set `trade = false` in an auto-added book (idempotent). False if the book isn't an auto book."""
    with _auto_lock():
        text = AUTO_BOOKS_PATH.read_text(encoding="utf-8") if AUTO_BOOKS_PATH.exists() else ""
        head = f"[equity.{book}]\n"
        if head not in text:
            return False
        i = text.index(head) + len(head)
        end = text.find("\n[", i)
        block = text[i:end if end >= 0 else len(text)]
        if "\ntrade = false" in "\n" + block:
            return True
        _write_auto(text[:i] + f"trade = false                   # {why}\n" + text[i:])
        return True
