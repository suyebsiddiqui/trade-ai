"""Every basket of tickers a rule can be tested and traded on, in ONE place.

A basket is a list of candidate tickers (in config/universe.toml or settings.toml), the folder its research prices
live in, the suffix its result files use (results/sleeves<sfx>_train.csv, results/lock/sleeves<sfx>.json) and the
evening run that decides it. The funnel (src/sleeves.py), the scout, the algo lab and the dashboard all read this.
To add a basket: add its list to config/universe.toml, its prices to data/<folder>/, and one line here.
"""
from __future__ import annotations

from typing import NamedTuple


class Basket(NamedTuple):
    settings: tuple       # where its `candidates` list sits in the merged settings
    sfx: str              # results/sleeves<sfx>_train.csv, results/lock/sleeves<sfx>.json
    folder: str           # data/<folder>/ research prices
    run: str              # "evening" (EU/UK, 18:15 NL) or "us_evening" (22:15 NL)
    label: str            # plain name for messages and the dashboard
    research: bool = True  # the scout and the lab may look for new rules on it


BASKETS: dict[str, Basket] = {
    "etf": Basket(("sleeves",), "", "raw", "evening", "UCITS ETFs"),
    "stocks": Basket(("stock_sleeve",), "_stocks", "raw", "evening", "EU stocks"),
    "nasdaq100": Basket(("research", "nasdaq100"), "_nasdaq100", "nasdaq100", "us_evening", "Nasdaq-100"),
    "sp500": Basket(("research", "sp500"), "_sp500", "sp500", "us_evening", "S&P 500"),
    "eu50": Basket(("research", "eu50"), "_eu50", "eu50", "evening", "EU large caps"),
    "crypto": Basket(("research", "crypto"), "_crypto", "crypto", "evening", "Crypto ETNs", research=False),  # failed lock
    "metals": Basket(("research", "metals"), "_metals", "long", "evening", "Precious metals"),   # gold, silver, platinum, palladium
}

# books made before books carried a `basket` key
LEGACY_BOOKS = {"sleeve": "etf", "eu": "stocks", "us": "nasdaq100", "us_rs": "nasdaq100", "sp500": "sp500",
                "crypto": "crypto"}


def tickers(s: dict, name: str) -> list[str]:
    node = s
    for k in BASKETS[name].settings:
        node = node[k]
    return list(node["candidates"])


def basket_of(book: str, cfg: dict | None = None) -> str | None:
    """The basket a book trades: its own `basket` key, else the legacy mapping, else None."""
    return (cfg or {}).get("basket") or LEGACY_BOOKS.get(book)


def sfx_of(book_or_basket: str, cfg: dict | None = None) -> str:
    """Result-file suffix for a book (or a basket name)."""
    if book_or_basket in BASKETS and not cfg:
        return BASKETS[book_or_basket].sfx
    b = basket_of(book_or_basket, cfg)
    return BASKETS[b].sfx if b in BASKETS else ""
