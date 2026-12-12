"""Broker layer. The bot only talks to a Broker; IBKRBroker is the real paper account,
FakeBroker is an in-memory account for tests and offline dry runs.

Tickers are the keys from config/settings.toml [universe] (e.g. "CNDX"), never raw IBKR symbols.
"""
from __future__ import annotations

import math
import os
from dataclasses import dataclass, field

from dotenv import load_dotenv

from src.config import ROOT


@dataclass
class OpenOrder:
    ref: str
    ticker: str
    action: str
    qty: int
    kind: str            # LMT / STP
    price: float
    parent: str = ""     # a bracket's stop: the ref of the buy it belongs to (only live once that buy fills)


@dataclass
class Execution:
    ref: str
    ticker: str
    action: str
    qty: int
    price: float
    commission: float


class Broker:
    def account_id(self) -> str: ...
    def net_liq_usd(self) -> float: ...
    def positions(self) -> dict[str, int]: ...
    def other_positions(self) -> list[str]: ...
    def open_orders(self) -> list[OpenOrder]: ...
    def executions(self) -> list[Execution]: ...
    def place_limit(self, ticker: str, action: str, qty: int, price: float, ref: str) -> None: ...
    def place_stop(self, ticker: str, qty: int, stop: float, ref: str) -> None: ...
    def place_bracket(self, ticker: str, qty: int, price: float, stop: float, ref: str, stop_ref: str) -> None:
        """BUY limit (DAY) + its SELL stop (GTC) sent together: the stop goes live the moment the buy fills
        and is cancelled by the broker if the buy never fills."""
    def modify_stop(self, ref: str, stop: float) -> None: ...
    def modify_limit(self, ref: str, price: float) -> None: ...
    def cancel(self, ref: str) -> None: ...
    def round_price(self, ticker: str, price: float, action: str) -> float: return round(price, 2)
    def usd_per(self, currency: str) -> float: return 1.0      # USD for 1 unit of `currency`
    def close(self) -> None: ...


# ------------------------------------------------------------------ fake (tests, offline dry runs)
@dataclass
class FakeBroker(Broker):
    cash: float = 100_000.0
    pos: dict = field(default_factory=dict)
    orders: dict = field(default_factory=dict)
    execs: list = field(default_factory=list)
    marks: dict = field(default_factory=dict)
    placed: list = field(default_factory=list)      # every order ever sent (for tests)
    fx: dict = field(default_factory=dict)          # currency -> USD per unit (USD = 1)
    ccy: dict = field(default_factory=dict)         # ticker -> currency, for tickers not in USD

    def account_id(self): return "DU0000000"
    def usd_per(self, currency): return 1.0 if currency == "USD" else self.fx[currency]
    def net_liq_usd(self):
        return self.cash + sum(q * self.marks.get(t, 0) * self.usd_per(self.ccy.get(t, "USD")) for t, q in self.pos.items())
    def positions(self): return {t: q for t, q in self.pos.items() if q}
    def other_positions(self): return []
    def open_orders(self): return list(self.orders.values())
    def executions(self): return list(self.execs)

    def place_limit(self, ticker, action, qty, price, ref):
        o = OpenOrder(ref, ticker, action, qty, "LMT", price)
        self.orders[ref] = o
        self.placed.append(o)

    def place_stop(self, ticker, qty, stop, ref, parent=""):
        o = OpenOrder(ref, ticker, "SELL", qty, "STP", stop, parent)
        self.orders[ref] = o
        self.placed.append(o)

    def place_bracket(self, ticker, qty, price, stop, ref, stop_ref):
        self.place_limit(ticker, "BUY", qty, price, ref)
        self.place_stop(ticker, qty, stop, stop_ref, parent=ref)

    def modify_stop(self, ref, stop):
        self.orders[ref].price = stop

    def modify_limit(self, ref, price):
        self.orders[ref].price = price

    def cancel(self, ref):
        self.orders.pop(ref, None)
        for k in [k for k, o in self.orders.items() if o.parent == ref]:   # a bracket's stop goes with its buy
            self.orders.pop(k)

    def end_of_day(self):
        """DAY limit orders that didn't fill expire (and take their bracket stop with them)."""
        for o in [o for o in self.orders.values() if o.kind == "LMT"]:
            self.cancel(o.ref)

    def _fill(self, o: OpenOrder, px: float):
        sign = 1 if o.action == "BUY" else -1
        self.pos[o.ticker] = self.pos.get(o.ticker, 0) + sign * o.qty
        self.cash -= sign * o.qty * px * self.usd_per(self.ccy.get(o.ticker, "USD"))
        self.execs.append(Execution(o.ref, o.ticker, o.action, o.qty, px, 0.0))
        self.orders.pop(o.ref, None)

    def market_open(self, opens: dict[str, float]):
        """Simulate the next open: marketable limits fill at the open price; gapped stops fill at the open."""
        self.execs = []
        for o in [o for o in self.orders.values() if o.kind == "LMT"]:
            p = opens.get(o.ticker)
            if p is not None and ((o.action == "BUY" and p <= o.price) or (o.action == "SELL" and p >= o.price)):
                self._fill(o, p)
        for o in [o for o in self.orders.values() if o.kind == "STP"]:
            if o.parent and o.parent in self.orders:      # bracket stop: not live until its buy has filled
                continue
            o.parent = ""
            p = opens.get(o.ticker)
            if p is not None and p <= o.price:
                self._fill(o, p)
        self.marks.update(opens)


# ------------------------------------------------------------------ IBKR (paper)
class IBKRBroker(Broker):
    def __init__(self, settings: dict, readonly: bool = False, keys: list[str] | None = None, client_offset: int = 0):
        """keys: only these [universe] tickers are looked up at IBKR (default: all of them; a run passes just what
        it needs, which keeps start-up fast). client_offset: a second program (the watchdog) uses its own client id."""
        from ib_async import IB, Contract
        load_dotenv(ROOT / ".env")
        host, port, cid = os.getenv("IBKR_HOST"), os.getenv("IBKR_PORT"), os.getenv("IBKR_CLIENT_ID")
        if not (host and port and cid):
            raise RuntimeError(".env is missing IBKR_HOST / IBKR_PORT / IBKR_CLIENT_ID")
        self.s = settings
        live = settings["broker"]["mode"] == "live"           # only reachable after src.golive.check() passed (bot.connect)
        want = None
        if live:
            port, want = os.getenv("IBKR_LIVE_PORT"), os.getenv("IBKR_LIVE_ACCOUNT")
            if not (port and want) or want.upper().startswith("DU"):
                raise RuntimeError("live mode: .env IBKR_LIVE_PORT / IBKR_LIVE_ACCOUNT missing or a paper account")
        self.ib = IB()
        self.ib.connect(host, int(port), clientId=int(cid) + client_offset, readonly=readonly, timeout=20)
        accts = self.ib.managedAccounts()
        if live:
            if want not in accts:
                self.ib.disconnect()
                raise RuntimeError("live mode: the connected gateway does not manage the live account set in .env")
            self.acct = want
        else:
            if len(accts) != 1 or not accts[0].startswith("DU"):
                self.ib.disconnect()
                raise RuntimeError(f"expected exactly one PAPER account (DU...), got {accts}")
            self.acct = accts[0]
        self.contracts, self.by_conid, self.ticks = {}, {}, {}
        missing = []
        for key in (keys if keys is not None else list(settings["universe"])):
            spec = settings["universe"][key]
            q = self.ib.qualifyContracts(Contract(**spec["ibkr"]))
            if q and q[0] is not None and q[0].conId:
                self.contracts[key] = q[0]
                self.by_conid[q[0].conId] = key
            else:
                missing.append(key)
        if missing:   # never trade a ticker the bot can't map to exactly one IBKR instrument
            self.ib.disconnect()
            raise RuntimeError(f"IBKR doesn't recognise {missing} as set in settings [universe]")
        if readonly:   # a read-only viewer (watchdog) has its own client id: ask for EVERY client's open orders,
            self.ib.reqAllOpenOrders()   # otherwise the trader's orders look "gone" to it
        self.ib.reqExecutions()

    def account_id(self): return self.acct

    def _account_values(self) -> dict:
        """IBKR streams account values after connecting; wait (max ~10 s) until net value and FX rates are in."""
        for _ in range(40):          # newer IB Gateways name the rate "$LEDGER-ExchangeRate"
            vals = {("ExchangeRate" if v.tag in ("ExchangeRate", "$LEDGER-ExchangeRate") else v.tag, v.currency): v.value
                    for v in self.ib.accountValues(self.acct)}
            if any(t == "NetLiquidation" and c not in ("", "BASE") for t, c in vals) and \
                    any(t == "ExchangeRate" for t, _ in vals):
                return vals
            self.ib.sleep(0.25)
        raise RuntimeError("IBKR sent no account values (net liquidation / exchange rates) within 10 s")

    def net_liq_usd(self) -> float:
        vals = self._account_values()
        base = next(c for (t, c) in vals if t == "NetLiquidation" and c not in ("", "BASE"))
        net = float(vals[("NetLiquidation", base)])
        if base == "USD":
            return net
        usd_rate = float(vals.get(("ExchangeRate", "USD"), "nan"))   # 1 USD in base currency
        return net / usd_rate

    def usd_per(self, currency):
        """From IBKR's account ExchangeRate values (each = base-currency units for 1 unit of that currency)."""
        if currency == "USD":
            return 1.0
        rates = {c: float(v) for (t, c), v in self._account_values().items() if t == "ExchangeRate"}
        return rates[currency] / rates["USD"]

    def positions(self):
        out = {}
        for p in self.ib.positions(self.acct):
            key = self.by_conid.get(p.contract.conId)
            if key and p.position:
                out[key] = int(p.position)
        return out

    def other_positions(self):
        return [f"{p.contract.symbol} {p.position}" for p in self.ib.positions(self.acct)
                if p.position and p.contract.conId not in self.by_conid]

    def open_orders(self):
        out = []
        for t in self.ib.openTrades():
            key = self.by_conid.get(t.contract.conId)
            if key and t.order.orderRef:
                kind = "STP" if t.order.orderType == "STP" else "LMT"
                price = t.order.auxPrice if kind == "STP" else t.order.lmtPrice
                out.append(OpenOrder(t.order.orderRef, key, t.order.action, int(t.order.totalQuantity - t.filled()),
                                     kind, price))
        return out

    def executions(self):
        out = []
        for f in self.ib.fills():
            key = self.by_conid.get(f.contract.conId)
            if not key or f.execution.acctNumber != self.acct:
                continue
            comm = f.commissionReport.commission if f.commissionReport and f.commissionReport.currency == "USD" else 0.0
            out.append(Execution(f.execution.orderRef or "", key, "BUY" if f.execution.side == "BOT" else "SELL",
                                 int(f.execution.shares), float(f.execution.price), float(comm or 0.0)))
        return out

    def round_price(self, ticker, price, action):
        if ticker not in self.ticks:
            inc = 0.01
            try:
                det = self.ib.reqContractDetails(self.contracts[ticker])[0]
                rule_id = int(det.marketRuleIds.split(",")[0])
                rules = self.ib.reqMarketRule(rule_id)
                self.ticks[ticker] = sorted((r.lowEdge, r.increment) for r in rules)
            except Exception:  # noqa: BLE001
                self.ticks[ticker] = [(0.0, inc)]
        inc = [i for edge, i in self.ticks[ticker] if price >= edge][-1]
        f = math.floor if action == "BUY" else math.ceil     # stay inside the collar
        return round(f(price / inc) * inc, 6)

    def _send(self, ticker, order, ref):
        """Send via IBKR's SMART router (direct exchange routing is blocked by default in IB Gateway's
        precautionary settings) and confirm IBKR accepted it; a rejection raises instead of passing silently."""
        from ib_async import Contract
        c = self.contracts[ticker]
        routed = Contract(conId=c.conId, symbol=c.symbol, secType=c.secType, currency=c.currency,
                          exchange="SMART", primaryExchange=c.primaryExchange or c.exchange)
        order.orderRef = ref
        order.account = self.acct
        order.outsideRth = False
        trade = self.ib.placeOrder(routed, order)
        for _ in range(10):
            self.ib.sleep(0.5)
            if trade.orderStatus.status in ("Submitted", "PreSubmitted", "Filled", "Cancelled", "ApiCancelled", "Inactive"):
                break
        if trade.orderStatus.status in ("Cancelled", "ApiCancelled", "Inactive"):
            why = "; ".join(e.message for e in trade.log if e.message) or trade.orderStatus.status
            raise RuntimeError(f"IBKR rejected {order.action} {order.totalQuantity} {ticker}: {why}")

    def place_limit(self, ticker, action, qty, price, ref):
        from ib_async import LimitOrder
        self._send(ticker, LimitOrder(action, qty, price, tif="DAY"), ref)

    def place_stop(self, ticker, qty, stop, ref):
        from ib_async import StopOrder
        self._send(ticker, StopOrder("SELL", qty, stop, tif="GTC"), ref)

    def place_bracket(self, ticker, qty, price, stop, ref, stop_ref):
        """Parent BUY limit (DAY) + child SELL stop (GTC). The parent is held back (transmit=False) until the child
        is attached, so IBKR never has the buy without its stop; IBKR cancels the child if the parent never fills."""
        from ib_async import Contract, LimitOrder, StopOrder
        c = self.contracts[ticker]
        routed = Contract(conId=c.conId, symbol=c.symbol, secType=c.secType, currency=c.currency,
                          exchange="SMART", primaryExchange=c.primaryExchange or c.exchange)
        parent = LimitOrder("BUY", qty, price, tif="DAY", orderRef=ref, account=self.acct, outsideRth=False,
                            transmit=False)
        parent.orderId = self.ib.client.getReqId()
        child = StopOrder("SELL", qty, stop, tif="GTC", orderRef=stop_ref, account=self.acct, outsideRth=False,
                          parentId=parent.orderId, transmit=True)
        trades = [self.ib.placeOrder(routed, parent), self.ib.placeOrder(routed, child)]
        done = ("Submitted", "PreSubmitted", "Filled", "Cancelled", "ApiCancelled", "Inactive")
        for _ in range(16):
            self.ib.sleep(0.5)
            if all(tr.orderStatus.status in done for tr in trades):
                break
        bad = [tr for tr in trades if tr.orderStatus.status in ("Cancelled", "ApiCancelled", "Inactive")]
        if bad:
            why = "; ".join(e.message for tr in bad for e in tr.log if e.message) or bad[0].orderStatus.status
            raise RuntimeError(f"IBKR rejected the BUY {qty} {ticker} bracket: {why}")

    def modify_stop(self, ref, stop):
        """Move a resting stop to a new price (same order, same ref)."""
        for tr in self.ib.openTrades():
            if tr.order.orderRef == ref and tr.order.orderType == "STP":
                tr.order.auxPrice = stop
                tr.order.transmit = True
                self.ib.placeOrder(tr.contract, tr.order)
                self.ib.sleep(1.0)
                return
        raise RuntimeError(f"no open stop order {ref} to move")

    def modify_limit(self, ref, price):
        """Re-price a waiting limit order (same order, same ref; its bracket stop stays attached)."""
        for tr in self.ib.openTrades():
            if tr.order.orderRef == ref and tr.order.orderType == "LMT":
                tr.order.lmtPrice = price
                tr.order.transmit = True
                self.ib.placeOrder(tr.contract, tr.order)
                self.ib.sleep(1.0)
                return
        raise RuntimeError(f"no open limit order {ref} to re-price")

    def cancel(self, ref):
        for t in self.ib.openTrades():
            if t.order.orderRef == ref:
                self.ib.cancelOrder(t.order)
        self.ib.sleep(1.0)

    def close(self):
        self.ib.disconnect()
