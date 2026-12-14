"""A recording fake IB Gateway for the broker parity tests (tests/test_rust_parity.py, phase 8).

Speaks the TWS API as server version 228 (every message protobuf, framed [len][msgId+200][payload]) with the
ib_async protobuf classes, answers the requests a bot makes with a scripted paper account, and records every
request it receives (decoded to dicts) so the Python IBKRBroker (ib_async) and the Rust client can be compared.
Never connects anywhere: it only listens on 127.0.0.1.
"""
from __future__ import annotations

import importlib
import socket
import struct
import threading
import time

from google.protobuf.json_format import MessageToDict

PB = 200
OUT = {  # canonical outbound (client -> server) ids -> request class
    3: "PlaceOrderRequest", 4: "CancelOrderRequest", 5: "OpenOrdersRequest", 6: "AccountDataRequest",
    7: "ExecutionRequest", 8: "IdsRequest", 9: "ContractDataRequest", 15: "AutoOpenOrdersRequest",
    16: "AllOpenOrdersRequest", 61: "PositionsRequest", 71: "StartApiRequest", 91: "MarketRuleRequest",
    99: "CompletedOrdersRequest", 17: "ManagedAccountsRequest", 49: "CurrentTimeRequest", 108: "ConfigRequest",
    76: "AccountUpdatesMultiRequest",
}


def cls(name):
    return getattr(importlib.import_module(f"ib_async._pb.{name}_pb2"), name)


class Account:
    """The scripted paper account."""

    def __init__(self, acct="DU1234567", contracts=None, positions=None, orders=None, execs=None, values=None, rules=None):
        self.acct = acct
        self.contracts = contracts or {}      # symbol -> dict(conId, exchange, primaryExch, currency, rules)
        self.positions = positions or []      # (symbol, qty, avgCost) ; symbol not in contracts = other position
        self.orders = orders or []            # dict(orderId, clientId, permId, symbol, action, qty, type, lmt, aux, tif, ref, status, parentId)
        self.execs = execs or []              # dict(execId, orderId, clientId, permId, symbol, side, shares, price, ref, comm, ccy)
        self.values = values or [("NetLiquidation", "91234.5", "EUR"), ("NetLiquidation", "91234.5", "BASE"),
                                  ("ExchangeRate", "1.00", "EUR"), ("ExchangeRate", "0.85", "USD"), ("ExchangeRate", "0.85", "BASE")]
        self.rules = rules or {26: [(0.0, 0.01)], 27: [(0.0, 0.005), (10.0, 0.01), (100.0, 0.05)]}


class FakeGateway:
    def __init__(self, account: Account):
        self.a = account
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(5)
        self.port = self.sock.getsockname()[1]
        self.sessions: list[list[tuple[int, dict]]] = []
        self.next_perm = 900000
        self._stop = False
        threading.Thread(target=self._accept, daemon=True).start()

    def close(self):
        self._stop = True
        self.sock.close()

    # ------------------------------------------------------------------ plumbing
    def _accept(self):
        while not self._stop:
            try:
                c, _ = self.sock.accept()
            except OSError:
                return
            rec: list = []
            self.sessions.append(rec)
            threading.Thread(target=self._serve, args=(c, rec), daemon=True).start()

    @staticmethod
    def _read(c, n):
        b = b""
        while len(b) < n:
            x = c.recv(n - len(b))
            if not x:
                raise ConnectionError
            b += x
        return b

    def _send(self, c, mid, msg):
        body = struct.pack(">I", mid + PB) + msg.SerializeToString()
        c.sendall(struct.pack(">I", len(body)) + body)

    def _serve(self, c, rec):
        try:
            assert self._read(c, 4) == b"API\0"
            n = struct.unpack(">I", self._read(c, 4))[0]
            self._read(c, n)
            hs = b"228\x0020261214 10:00:00 CET\x00"
            c.sendall(struct.pack(">I", len(hs)) + hs)
            st = {"cid": None}
            while True:
                n = struct.unpack(">I", self._read(c, 4))[0]
                body = self._read(c, n)
                mid = struct.unpack(">I", body[:4])[0] - PB
                name = OUT.get(mid)
                d = {}
                if name:
                    try:
                        m = cls(name)()
                        m.ParseFromString(body[4:])
                        d = MessageToDict(m, preserving_proto_field_name=True)
                    except Exception:  # noqa: BLE001
                        d = {"raw": body[4:].hex()}
                rec.append((mid, d))
                self._answer(c, mid, d, st)
        except (ConnectionError, OSError, AssertionError):
            pass
        finally:
            c.close()

    # ------------------------------------------------------------------ the account
    def _contract(self, sym, exchange_override=None):
        k = self.a.contracts[sym]
        C = cls("Contract")
        return C(conId=k["conId"], symbol=sym, secType="STK", exchange=exchange_override or k["exchange"],
                 primaryExch=k.get("primaryExch", ""), currency=k["currency"])

    def _open_order(self, c, o):
        Order, OpenOrder, OrderState = cls("Order"), cls("OpenOrder"), cls("OrderState")
        od = Order(clientId=o["clientId"], orderId=o["orderId"], permId=o["permId"], parentId=o.get("parentId", 0),
                   action=o["action"], totalQuantity=str(o["qty"]), orderType=o["type"], tif=o["tif"], account=self.a.acct,
                   orderRef=o["ref"], transmit=True)
        if o["type"] == "LMT":
            od.lmtPrice = o["lmt"]
        else:
            od.auxPrice = o["aux"]
        self._send(c, 5, OpenOrder(orderId=o["orderId"], contract=self._contract(o["symbol"], "SMART"), order=od,
                                   orderState=OrderState(status=o["status"])))
        self._status(c, o)

    def _status(self, c, o):
        self._send(c, 3, cls("OrderStatus")(orderId=o["orderId"], status=o["status"], filled="0", remaining=str(o["qty"]),
                                             permId=o["permId"], parentId=o.get("parentId", 0), clientId=o["clientId"]))

    def _answer(self, c, mid, d, st):
        a = self.a
        if mid == 71:
            st["cid"] = d.get("clientId", 0)
            self._send(c, 15, cls("ManagedAccounts")(accountsList=a.acct))
            self._send(c, 9, cls("NextValidId")(orderId=100))
        elif mid == 61:
            for sym, q, cost in a.positions:
                con = self._contract(sym) if sym in a.contracts else cls("Contract")(conId=777, symbol=sym, secType="STK", currency="USD")
                self._send(c, 61, cls("Position")(account=a.acct, contract=con, position=str(q), avgCost=cost))
            self._send(c, 62, cls("PositionEnd")())
        elif mid in (5, 16):
            for o in a.orders:
                if mid == 16 or o["clientId"] == st["cid"]:
                    self._open_order(c, o)
            self._send(c, 53, cls("OpenOrdersEnd")())
        elif mid == 6:
            for k, v, cur in a.values:
                self._send(c, 6, cls("AccountValue")(key=k, value=v, currency=cur, accountName=a.acct))
            self._send(c, 54, cls("AccountDataEnd")(accountName=a.acct))
        elif mid == 7:
            rid = d.get("reqId", 0)
            for e in a.execs:
                Ex = cls("Execution")
                ex = Ex(orderId=e["orderId"], execId=e["execId"], time="20261214 09:00:01", acctNumber=a.acct, exchange="LSEETF",
                        side=e["side"], shares=str(e["shares"]), price=e["price"], permId=e["permId"], clientId=e["clientId"],
                        cumQty=str(e["shares"]), avgPrice=e["price"], orderRef=e["ref"])
                self._send(c, 11, cls("ExecutionDetails")(reqId=rid, contract=self._contract(e["symbol"]), execution=ex))
                self._send(c, 59, cls("CommissionAndFeesReport")(execId=e["execId"], commissionAndFees=e["comm"], currency=e["ccy"]))
            self._send(c, 55, cls("ExecutionDetailsEnd")(reqId=rid))
        elif mid == 9:
            rid = d.get("reqId", 0)
            sym = d.get("contract", {}).get("symbol")
            if sym in a.contracts:
                CD = cls("ContractDetails")
                self._send(c, 10, cls("ContractData")(reqId=rid, contract=self._contract(sym),
                                                      contractDetails=CD(marketRuleIds=f"{a.contracts[sym].get('rule', 26)},26",
                                                                         minTick="0.01", longName=sym)))
            self._send(c, 52, cls("ContractDataEnd")(reqId=rid))
        elif mid == 91:
            rid = d.get("marketRuleId", 26)
            PI = cls("PriceIncrement")
            self._send(c, 93, cls("MarketRule")(marketRuleId=rid, priceIncrements=[PI(lowEdge=x, increment=y) for x, y in a.rules.get(rid, [(0.0, 0.01)])]))
        elif mid == 108:
            self._send(c, 110, cls("ConfigResponse")(reqId=d.get("reqId", 0)))
        elif mid == 76:
            self._send(c, 74, cls("AccountUpdateMultiEnd")(reqId=d.get("reqId", 0)))
        elif mid == 99:
            self._send(c, 102, cls("CompletedOrdersEnd")())
        elif mid == 3:
            oid, o = d["orderId"], d["order"]
            old = next((x for x in a.orders if x["orderId"] == oid and x["clientId"] == st["cid"]), None)
            sym = d["contract"]["symbol"]
            if old is None:
                self.next_perm += 1
                old = {"orderId": oid, "clientId": st["cid"], "permId": self.next_perm, "symbol": sym}
                a.orders.append(old)
            old.update(action=o["action"], qty=int(o["totalQuantity"]), type=o["orderType"], lmt=o.get("lmtPrice", 0.0),
                       aux=o.get("auxPrice", 0.0), tif=o.get("tif", ""), ref=o.get("orderRef", ""), parentId=o.get("parentId", 0),
                       status="Submitted" if o.get("transmit") or o.get("parentId") else "PreSubmitted")
            if sym == "REJECT":
                self._send(c, 4, cls("ErrorMessage")(id=oid, errorCode=201, errorMsg="Order rejected - reason: test"))
                return
            self._open_order(c, old)
        elif mid == 4:
            oid = d["orderId"]
            for o in a.orders:
                if (o["orderId"] == oid or o.get("parentId") == oid) and o["clientId"] == st["cid"] and o["status"] != "Cancelled":
                    o["status"] = "Cancelled"
                    self._status(c, o)
        elif mid == 17:
            self._send(c, 15, cls("ManagedAccounts")(accountsList=a.acct))
        elif mid == 49:
            self._send(c, 49, cls("CurrentTime")(currentTime=int(time.time())))
