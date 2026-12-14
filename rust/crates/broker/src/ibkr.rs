//! IBKR client (src/broker.py IBKRBroker) over the TWS API socket, server versions 226-228 (the range ib_async 3.1
//! speaks): a text handshake, then every message is protobuf, framed as [len u32][msgId+200 u32][payload].
//! Requests carry the same fields ib_async sends (tests/test_rust_parity.py compares them on a recording fake
//! gateway). Paper only: connecting refuses anything but exactly one DU... account unless `live_account` is given
//! (only after src/golive locks passed, which the caller checks).
use crate::pb::{Enc, Msg};
use crate::{Broker, Execution, OpenOrder};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

pub const MIN_CLIENT_VERSION: i32 = 226;
pub const MAX_CLIENT_VERSION: i32 = 228;
const PROTOBUF_MSG_ID: u32 = 200;

// outbound canonical ids
const PLACE_ORDER: u32 = 3;
const CANCEL_ORDER: u32 = 4;
const REQ_OPEN_ORDERS: u32 = 5;
const REQ_ACCT_DATA: u32 = 6;
const REQ_EXECUTIONS: u32 = 7;
const REQ_CONTRACT_DATA: u32 = 9;
const REQ_AUTO_OPEN_ORDERS: u32 = 15;
const REQ_ALL_OPEN_ORDERS: u32 = 16;
const REQ_POSITIONS: u32 = 61;
const START_API: u32 = 71;
const REQ_MARKET_RULE: u32 = 91;

// inbound canonical ids
const IN_ORDER_STATUS: u32 = 3;
const IN_ERROR: u32 = 4;
const IN_OPEN_ORDER: u32 = 5;
const IN_ACCOUNT_VALUE: u32 = 6;
const IN_NEXT_VALID_ID: u32 = 9;
const IN_CONTRACT_DATA: u32 = 10;
const IN_EXEC_DETAILS: u32 = 11;
const IN_MANAGED_ACCOUNTS: u32 = 15;
const IN_CONTRACT_DATA_END: u32 = 52;
const IN_OPEN_ORDER_END: u32 = 53;
const IN_ACCOUNT_DOWNLOAD_END: u32 = 54;
const IN_EXEC_DETAILS_END: u32 = 55;
const IN_COMMISSION: u32 = 59;
const IN_POSITION: u32 = 61;
const IN_POSITION_END: u32 = 62;
const IN_MARKET_RULE: u32 = 93;

const DONE_STATES: [&str; 4] = ["Filled", "Cancelled", "ApiCancelled", "Inactive"];
const WARNING_CODES: [i32; 20] = [105, 110, 131, 165, 321, 329, 399, 404, 434, 481, 492, 1100, 1101, 1102, 10018, 10090, 10091,
                                  10167, 10233, 10349];
const REFUSED_CANCEL_CODES: [i32; 4] = [136, 137, 161, 10148];

/// How many days of executions to ask for (IBKR keeps up to 7): fills that happened while no bot ran are still seen.
pub const EXEC_DAYS: i64 = 7;

#[derive(Debug, Clone, Default)]
pub struct Contract {
    pub con_id: i64,
    pub symbol: String,
    pub sec_type: String,
    pub exchange: String,
    pub primary_exch: String,
    pub currency: String,
}

impl Contract {
    fn parse(m: &Msg) -> Contract {
        Contract { con_id: m.int(1), symbol: m.string(2), sec_type: m.string(3), exchange: m.string(8), primary_exch: m.string(9),
                   currency: m.string(10) }
    }
}

#[derive(Debug, Clone, Default)]
pub struct OrderRec {
    pub order_id: i64,
    pub client_id: i64,
    pub perm_id: i64,
    pub parent_id: i64,
    pub con_id: i64,
    pub contract: Contract,
    pub action: String,
    pub total_qty: f64,
    pub order_type: String,
    pub lmt_price: f64,
    pub aux_price: f64,
    pub tif: String,
    pub account: String,
    pub order_ref: String,
    pub status: String,
    pub log: Vec<String>,
    /// placed by this connection: keeps the routed (SMART) contract it was sent with, like ib_async's Trade
    pub placed_here: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ExecRec {
    pub exec_id: String,
    pub order_id: i64,
    pub client_id: i64,
    pub perm_id: i64,
    pub con_id: i64,
    pub acct: String,
    pub side: String,
    pub shares: f64,
    pub price: f64,
    pub order_ref: String,
    pub time: String,
    pub comm: Option<(f64, String)>,
}

/// The connection settings (from .env, read by the caller; never logged).
pub struct ConnectArgs {
    pub host: String,
    pub port: u16,
    pub client_id: i64,
    pub readonly: bool,
    /// live mode only (after every golive lock passed): the live account the gateway must manage
    pub live_account: Option<String>,
    /// [universe] key -> its ibkr contract spec (symbol, secType, exchange, currency, primaryExchange?)
    pub specs: Vec<(String, serde_json::Value)>,
    pub timeout_s: u64,
}

pub struct Ibkr {
    stream: TcpStream,
    buf: Vec<u8>,
    pub server_version: i32,
    pub client_id: i64,
    accounts: Vec<String>,
    next_id: i64,
    got_next_id: bool,
    pub acct: String,
    pub contracts: HashMap<String, (Contract, String)>, // key -> (qualified contract, marketRuleIds)
    by_conid: HashMap<i64, String>,
    ticks: HashMap<String, Vec<(f64, f64)>>,
    positions: Vec<(String, i64, f64, String)>, // (account, conId, position, symbol), latest per (account, conId)
    positions_end: bool,
    acct_values: Vec<(String, String, String, String)>, // (account, tag, currency, value)
    orders: Vec<OrderRec>,
    open_end: bool,
    execs: Vec<ExecRec>,
    exec_end: Vec<i64>,
    cdata: HashMap<i64, Vec<(Contract, String)>>,
    cdata_end: HashMap<i64, Option<String>>,
    rules: HashMap<i64, Vec<(f64, f64)>>,
    next_req: i64,
    pending_req: std::collections::HashSet<i64>,
    pub errors: Vec<(i64, i32, String)>,
    /// every frame sent, for tests
    pub sent: Vec<(u32, Vec<u8>)>,
}

fn decimal(s: &str) -> f64 {
    s.trim().parse::<f64>().unwrap_or(0.0)
}

/// ib_async's _decimalToWireString for whole share counts
fn qty_str(q: i64) -> String {
    q.to_string()
}

impl Ibkr {
    pub fn connect(a: &ConnectArgs) -> Result<Ibkr, String> {
        let addr = (a.host.as_str(), a.port).to_socket_addrs().map_err(|e| e.to_string())?.next().ok_or("no address")?;
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(a.timeout_s))
            .map_err(|e| format!("API connection failed: {e}"))?;
        stream.set_nodelay(true).ok();
        let mut ib = Ibkr { stream, buf: vec![], server_version: 0, client_id: a.client_id, accounts: vec![], next_id: 0,
                            got_next_id: false, acct: String::new(), contracts: HashMap::new(), by_conid: HashMap::new(),
                            ticks: HashMap::new(), positions: vec![], positions_end: false, acct_values: vec![], orders: vec![],
                            open_end: false, execs: vec![], exec_end: vec![], cdata: HashMap::new(), cdata_end: HashMap::new(),
                            rules: HashMap::new(), next_req: 10_000_000, pending_req: Default::default(), errors: vec![], sent: vec![] };
        // handshake: "API\0" + [len]"v226..228"
        let v = format!("v{MIN_CLIENT_VERSION}..{MAX_CLIENT_VERSION}");
        let mut hello = b"API\0".to_vec();
        hello.extend_from_slice(&(v.len() as u32).to_be_bytes());
        hello.extend_from_slice(v.as_bytes());
        ib.stream.write_all(&hello).map_err(|e| e.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(a.timeout_s);
        let body = ib.read_frame(deadline)?.ok_or("API connection failed: no handshake answer")?;
        let text = String::from_utf8_lossy(&body).to_string();
        let fields: Vec<&str> = text.split('\0').collect();
        ib.server_version = fields.first().and_then(|x| x.parse().ok()).ok_or(format!("not a handshake answer: {text:?}"))?;
        if ib.server_version < MIN_CLIENT_VERSION {
            return Err(format!("TWS / IB Gateway server version {} is older than {MIN_CLIENT_VERSION}", ib.server_version));
        }
        // startApi
        let mut m = Enc::new();
        m.int(1, a.client_id);
        ib.send(START_API, &m)?;
        ib.pump_until(deadline, |s| s.got_next_id && !s.accounts.is_empty())?;
        if !(ib.got_next_id && !ib.accounts.is_empty()) {
            let why = ib.errors.iter().map(|e| format!("{} {}", e.1, e.2)).collect::<Vec<_>>().join("; ");
            return Err(format!("API connection failed: TimeoutError(){}", if why.is_empty() { String::new() } else { format!(" ({why})") }));
        }
        if a.client_id == 0 {
            let mut m = Enc::new();
            m.boolean(1, true);
            ib.send(REQ_AUTO_OPEN_ORDERS, &m)?;
        }
        // the account checks (paper: exactly one DU... account)
        match &a.live_account {
            Some(want) => {
                if !ib.accounts.contains(want) {
                    return Err("live mode: the connected gateway does not manage the live account set in .env".into());
                }
                ib.acct = want.clone();
            }
            None => {
                if ib.accounts.len() != 1 || !ib.accounts[0].starts_with("DU") {
                    return Err(format!("expected exactly one PAPER account (DU...), got {:?}", ib.accounts));
                }
                ib.acct = ib.accounts[0].clone();
            }
        }
        // startup requests (ib_async: positions, open orders, account updates; then executions)
        ib.send(REQ_POSITIONS, &Enc::new())?;
        ib.send(REQ_OPEN_ORDERS, &Enc::new())?;
        let mut m = Enc::new();
        m.boolean(1, true).string(2, &ib.acct.clone());
        ib.send(REQ_ACCT_DATA, &m)?;
        let d2 = Instant::now() + Duration::from_secs(a.timeout_s.min(20));
        ib.pump_until(d2, |s| s.positions_end && s.open_end)?;
        // contracts
        let mut missing = vec![];
        for (key, spec) in &a.specs {
            match ib.qualify(spec, d2.max(Instant::now() + Duration::from_secs(10))) {
                Ok(Some(c)) => {
                    ib.by_conid.insert(c.0.con_id, key.clone());
                    ib.contracts.insert(key.clone(), c);
                }
                _ => missing.push(key.clone()),
            }
        }
        if !missing.is_empty() {
            return Err(format!("IBKR doesn't recognise {missing:?} as set in settings [universe]"));
        }
        if a.readonly {
            ib.send(REQ_ALL_OPEN_ORDERS, &Enc::new())?;
            ib.open_end = false;
            ib.pump_until(Instant::now() + Duration::from_secs(5), |s| s.open_end)?;
        }
        ib.req_executions()?;
        Ok(ib)
    }

    fn frame(&mut self, msg_id: u32, payload: &[u8]) -> Result<(), String> {
        let mut f = Vec::with_capacity(payload.len() + 8);
        f.extend_from_slice(&((payload.len() + 4) as u32).to_be_bytes());
        f.extend_from_slice(&(msg_id + PROTOBUF_MSG_ID).to_be_bytes());
        f.extend_from_slice(payload);
        self.stream.write_all(&f).map_err(|e| format!("IBKR connection lost: {e}"))?;
        self.sent.push((msg_id, payload.to_vec()));
        Ok(())
    }

    fn send(&mut self, msg_id: u32, m: &Enc) -> Result<(), String> {
        self.frame(msg_id, &m.0)
    }

    /// One frame body, or None at the deadline.
    fn read_frame(&mut self, deadline: Instant) -> Result<Option<Vec<u8>>, String> {
        loop {
            if self.buf.len() >= 4 {
                let n = u32::from_be_bytes(self.buf[..4].try_into().unwrap()) as usize;
                if self.buf.len() >= 4 + n {
                    let body = self.buf[4..4 + n].to_vec();
                    self.buf.drain(..4 + n);
                    return Ok(Some(body));
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let wait = (deadline - now).max(Duration::from_millis(1)).min(Duration::from_millis(200));
            self.stream.set_read_timeout(Some(wait)).ok();
            let mut tmp = [0u8; 65536];
            match self.stream.read(&mut tmp) {
                Ok(0) => return Err("IBKR closed the connection".into()),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(format!("IBKR connection lost: {e}")),
            }
        }
    }

    /// Read and handle messages until `cond` holds or the deadline passes.
    fn pump_until(&mut self, deadline: Instant, cond: impl Fn(&Ibkr) -> bool) -> Result<(), String> {
        while !cond(self) {
            let step = (Instant::now() + Duration::from_millis(100)).min(deadline);
            if let Some(body) = self.read_frame(step)? {
                self.handle(&body);
            } else if Instant::now() >= deadline {
                break;
            }
        }
        Ok(())
    }

    /// ib.sleep(secs): keep handling messages for that long.
    pub fn sleep(&mut self, secs: f64) {
        let deadline = Instant::now() + Duration::from_secs_f64(secs);
        let _ = self.pump_until(deadline, |_| false);
    }

    fn handle(&mut self, body: &[u8]) {
        if body.len() < 4 {
            return;
        }
        let wire = u32::from_be_bytes(body[..4].try_into().unwrap());
        if wire <= PROTOBUF_MSG_ID {
            return; // text frames are not used at these server versions
        }
        let Ok(m) = Msg::parse(&body[4..]) else { return };
        match wire - PROTOBUF_MSG_ID {
            IN_MANAGED_ACCOUNTS => {
                self.accounts = m.string(1).split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            }
            IN_NEXT_VALID_ID => {
                self.next_id = self.next_id.max(m.int(1));
                self.got_next_id = true;
            }
            IN_ERROR => self.on_error(m.i32(1) as i64, m.i32(3), m.string(4)),
            IN_POSITION => {
                let c = Contract::parse(&m.msg(2));
                let (acct, pos) = (m.string(1), decimal(&m.string(3)));
                match self.positions.iter_mut().find(|p| p.0 == acct && p.1 == c.con_id) {
                    Some(p) => p.2 = pos,
                    None => self.positions.push((acct, c.con_id, pos, c.symbol)),
                }
            }
            IN_POSITION_END => self.positions_end = true,
            IN_ACCOUNT_VALUE => {
                let (k, v, cur, acct) = (m.string(1), m.string(2), m.string(3), m.string(4));
                match self.acct_values.iter_mut().find(|x| x.0 == acct && x.1 == k && x.2 == cur) {
                    Some(x) => x.3 = v,
                    None => self.acct_values.push((acct, k, cur, v)),
                }
            }
            IN_ACCOUNT_DOWNLOAD_END => {}
            IN_OPEN_ORDER => {
                let (c, o, st) = (Contract::parse(&m.msg(2)), m.msg(3), m.msg(4));
                let rec = OrderRec { order_id: m.int(1), client_id: o.int(1), perm_id: o.int(3), parent_id: o.int(4), con_id: c.con_id,
                                     contract: c, action: o.string(5), total_qty: decimal(&o.string(6)), order_type: o.string(8),
                                     lmt_price: o.double(9), aux_price: o.double(10), tif: o.string(11), account: o.string(12),
                                     order_ref: o.string(28), status: st.string(1), log: vec![], placed_here: false };
                let i = self.find_order(rec.perm_id, rec.client_id, rec.order_id);
                match i {
                    Some(i) => {
                        let old = &mut self.orders[i];
                        let keep_done = DONE_STATES.contains(&old.status.as_str());
                        let (status, log) = (old.status.clone(), std::mem::take(&mut old.log));
                        let (here, contract) = (old.placed_here, old.contract.clone());
                        *old = OrderRec { log, ..rec };
                        if here {
                            old.placed_here = true;
                            old.contract = contract;
                        }
                        if keep_done || old.status.is_empty() {
                            old.status = status;
                        }
                    }
                    None => self.orders.push(rec),
                }
            }
            IN_OPEN_ORDER_END => self.open_end = true,
            IN_ORDER_STATUS => {
                let (oid, status, perm, cid, parent) = (m.int(1), m.string(2), m.int(6), m.int(9), m.int(7));
                if let Some(i) = self.find_order(perm, cid, oid) {
                    let o = &mut self.orders[i];
                    o.status = status;
                    if perm != 0 {
                        o.perm_id = perm;
                    }
                    if parent != 0 {
                        o.parent_id = parent;
                    }
                }
            }
            IN_EXEC_DETAILS => {
                let (req, c, e) = (m.int(1), Contract::parse(&m.msg(2)), m.msg(3));
                let _ = req;
                let rec = ExecRec { exec_id: e.string(2), order_id: e.int(1), client_id: e.int(10), perm_id: e.int(9), con_id: c.con_id,
                                    acct: e.string(4), side: e.string(6), shares: decimal(&e.string(7)), price: e.double(8),
                                    order_ref: e.string(14), time: e.string(3), comm: None };
                match self.execs.iter_mut().find(|x| x.exec_id == rec.exec_id) {
                    Some(x) => {
                        let comm = x.comm.clone();
                        *x = ExecRec { comm, ..rec };
                    }
                    None => self.execs.push(rec),
                }
            }
            IN_EXEC_DETAILS_END => self.exec_end.push(m.int(1)),
            IN_COMMISSION => {
                let (id, comm, cur) = (m.string(1), m.double(2), m.string(3));
                if let Some(x) = self.execs.iter_mut().find(|x| x.exec_id == id) {
                    x.comm = Some((comm, cur));
                }
            }
            IN_CONTRACT_DATA => {
                let (req, c, d) = (m.int(1), Contract::parse(&m.msg(2)), m.msg(3));
                self.cdata.entry(req).or_default().push((c, d.string(21)));
            }
            IN_CONTRACT_DATA_END => {
                self.cdata_end.insert(m.int(1), None);
            }
            IN_MARKET_RULE => {
                let id = m.int(1);
                let incs = m.msgs(2).iter().map(|p| (p.double(1), p.double(2))).collect();
                self.rules.insert(id, incs);
            }
            _ => {}
        }
    }

    fn find_order(&self, perm: i64, cid: i64, oid: i64) -> Option<usize> {
        if perm != 0 {
            if let Some(i) = self.orders.iter().position(|o| o.perm_id == perm) {
                return Some(i);
            }
        }
        if oid != 0 {
            return self.orders.iter().position(|o| o.client_id == cid && o.order_id == oid);
        }
        None
    }

    fn on_error(&mut self, id: i64, code: i32, msg: String) {
        self.errors.push((id, code, msg.clone()));
        if id == -1 {
            return;
        }
        if self.pending_req.contains(&id) {
            self.cdata_end.entry(id).or_insert(Some(format!("{code} {msg}")));
            if !self.exec_end.contains(&id) {
                self.exec_end.push(id);
            }
        }
        let warning = WARNING_CODES.contains(&code) || (2100..2200).contains(&code);
        let cid = self.client_id;
        if let Some(i) = self.orders.iter().position(|o| o.client_id == cid && o.order_id == id) {
            let o = &mut self.orders[i];
            if DONE_STATES.contains(&o.status.as_str()) {
                return;
            }
            let text = format!("{} {code}, reqId {id}: {msg}", if warning { "Warning" } else { "Error" });
            if warning {
                o.status = "ValidationError".into();
            } else if !REFUSED_CANCEL_CODES.contains(&code) {
                o.status = "Cancelled".into();
            }
            o.log.push(text);
        }
    }

    fn req_id(&mut self) -> i64 {
        self.next_req += 1;
        self.pending_req.insert(self.next_req);
        self.next_req
    }

    fn order_id(&mut self) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn req_executions(&mut self) -> Result<(), String> {
        let rid = self.req_id();
        let mut f = Enc::new();
        f.int(1, 0).int(8, EXEC_DAYS);
        let mut m = Enc::new();
        m.int(1, rid).msg(2, &f);
        self.send(REQ_EXECUTIONS, &m)?;
        self.pump_until(Instant::now() + Duration::from_secs(20), |s| s.exec_end.contains(&rid))
    }

    /// qualifyContracts: exactly one match -> (contract, marketRuleIds); none or several -> None.
    fn qualify(&mut self, spec: &serde_json::Value, deadline: Instant) -> Result<Option<(Contract, String)>, String> {
        let rid = self.req_id();
        let g = |k: &str| spec.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let mut c = Enc::new();
        c.int(1, spec.get("conId").and_then(|v| v.as_i64()).unwrap_or(0));
        for (n, k) in [(2, "symbol"), (3, "secType"), (8, "exchange"), (9, "primaryExchange"), (10, "currency"), (11, "localSymbol")] {
            let v = g(k);
            if !v.is_empty() {
                c.string(n, &v);
            }
        }
        let mut m = Enc::new();
        m.int(1, rid).msg(2, &c);
        self.send(REQ_CONTRACT_DATA, &m)?;
        self.pump_until(deadline, |s| s.cdata_end.contains_key(&rid))?;
        let got = self.cdata.remove(&rid).unwrap_or_default();
        Ok(if got.len() == 1 && got[0].0.con_id != 0 { Some(got[0].clone()) } else { None })
    }

    fn account_values(&mut self) -> Result<Vec<(String, String, String)>, String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let vals: Vec<(String, String, String)> = self
                .acct_values
                .iter()
                .filter(|x| x.0 == self.acct)
                .map(|x| {
                    let t = if x.1 == "ExchangeRate" || x.1 == "$LEDGER-ExchangeRate" { "ExchangeRate".to_string() } else { x.1.clone() };
                    (t, x.2.clone(), x.3.clone())
                })
                .collect();
            if vals.iter().any(|v| v.0 == "NetLiquidation" && v.1 != "" && v.1 != "BASE") && vals.iter().any(|v| v.0 == "ExchangeRate") {
                return Ok(vals);
            }
            if Instant::now() >= deadline {
                return Err("IBKR sent no account values (net liquidation / exchange rates) within 10 s".into());
            }
            self.sleep(0.25);
        }
    }

    fn routed(&self, ticker: &str) -> Result<Enc, String> {
        let (c, _) = self.contracts.get(ticker).ok_or(format!("KeyError: '{ticker}'"))?;
        let mut e = Enc::new();
        e.int(1, c.con_id).string(2, &c.symbol).string(3, &c.sec_type).string(8, "SMART");
        let prim = if c.primary_exch.is_empty() { &c.exchange } else { &c.primary_exch };
        if !prim.is_empty() {
            e.string(9, prim);
        }
        e.string(10, &c.currency);
        Ok(e)
    }

    /// The Order message as ib_async writes it for a LimitOrder / StopOrder (same fields, same defaults).
    #[allow(clippy::too_many_arguments)]
    fn order_msg(&self, perm_id: i64, parent: i64, action: &str, qty: i64, kind: &str, price: f64, tif: &str, r: &str, transmit: bool) -> Enc {
        let mut o = Enc::new();
        o.int(1, self.client_id).int(3, perm_id).int(4, parent).string(5, action).string(6, &qty_str(qty)).int(7, 0).string(8, kind);
        if kind == "LMT" {
            o.double(9, price);
        } else {
            o.double(10, price);
        }
        o.string(11, tif).string(12, &self.acct).string(28, r).int(30, 0).int(31, 0).int(43, 0).int(46, 0);
        if transmit {
            o.boolean(66, true);
        }
        o.string(68, "O").int(69, 0).int(70, 0).int(72, -1).double(76, 0.0).int(88, 0).double(89, 0.0).double(91, 0.0).int(98, 0);
        o
    }

    fn place(&mut self, oid: i64, ticker: &str, order: &Enc) -> Result<(), String> {
        let c = self.routed(ticker)?;
        let mut m = Enc::new();
        m.int(1, oid).msg(2, &c).msg(3, order).msg(4, &Enc::new());
        self.send(PLACE_ORDER, &m)
    }

    #[allow(clippy::too_many_arguments)]
    fn track(&mut self, oid: i64, ticker: &str, action: &str, qty: i64, kind: &str, price: f64, tif: &str, r: &str, parent: i64) {
        let (mut c, _) = self.contracts.get(ticker).cloned().unwrap_or_default();
        if c.primary_exch.is_empty() {
            c.primary_exch = c.exchange.clone();
        }
        c.exchange = "SMART".into();
        self.orders.push(OrderRec { order_id: oid, client_id: self.client_id, perm_id: 0, parent_id: parent, con_id: c.con_id, contract: c,
                                    action: action.into(), total_qty: qty as f64, order_type: kind.into(),
                                    lmt_price: if kind == "LMT" { price } else { 0.0 }, aux_price: if kind == "STP" { price } else { 0.0 },
                                    tif: tif.into(), account: self.acct.clone(), order_ref: r.into(), status: "PendingSubmit".into(), log: vec![],
                                    placed_here: true });
    }

    fn status_of(&self, oid: i64) -> (String, Vec<String>) {
        self.orders.iter().find(|o| o.client_id == self.client_id && o.order_id == oid)
            .map(|o| (o.status.clone(), o.log.clone())).unwrap_or_default()
    }

    /// Send one order via SMART and confirm IBKR accepted it; a rejection is an error, never silent.
    fn send_one(&mut self, ticker: &str, action: &str, qty: i64, kind: &str, price: f64, tif: &str, r: &str) -> Result<(), String> {
        let oid = self.order_id();
        let msg = self.order_msg(0, 0, action, qty, kind, price, tif, r, true);
        self.track(oid, ticker, action, qty, kind, price, tif, r, 0);
        self.place(oid, ticker, &msg)?;
        let ok = ["Submitted", "PreSubmitted", "Filled", "Cancelled", "ApiCancelled", "Inactive"];
        for _ in 0..10 {
            self.sleep(0.5);
            if ok.contains(&self.status_of(oid).0.as_str()) {
                break;
            }
        }
        let (st, log) = self.status_of(oid);
        if ["Cancelled", "ApiCancelled", "Inactive"].contains(&st.as_str()) {
            let why = if log.is_empty() { st } else { log.join("; ") };
            return Err(format!("IBKR rejected {action} {qty} {ticker}: {why}"));
        }
        Ok(())
    }

    fn open_trades(&self) -> Vec<&OrderRec> {
        self.orders.iter().filter(|o| !DONE_STATES.contains(&o.status.as_str())).collect()
    }

    fn filled(&self, o: &OrderRec) -> f64 {
        self.execs.iter().filter(|e| (o.perm_id != 0 && e.perm_id == o.perm_id) || (e.client_id == o.client_id && e.order_id == o.order_id && o.order_id != 0))
            .map(|e| e.shares).sum()
    }

    fn modify(&mut self, r: &str, kind: &str, price: f64) -> Result<(), String> {
        let found = self.open_trades().into_iter().find(|o| o.order_ref == r && o.order_type == kind).cloned();
        let Some(o) = found else {
            return Err(if kind == "STP" { format!("no open stop order {r} to move") } else { format!("no open limit order {r} to re-price") });
        };
        let mut msg = Enc::new();
        msg.int(1, o.client_id).int(3, o.perm_id).int(4, o.parent_id).string(5, &o.action).string(6, &fmt_qty(o.total_qty)).int(7, 0)
            .string(8, &o.order_type);
        if kind == "LMT" {
            msg.double(9, price);
        } else {
            msg.double(10, price);
        }
        msg.string(11, &o.tif).string(12, &o.account).string(28, &o.order_ref).int(30, 0).int(31, 0).int(43, 0).int(46, 0)
            .boolean(66, true).string(68, "O").int(69, 0).int(70, 0).int(72, -1).double(76, 0.0).int(88, 0).double(89, 0.0)
            .double(91, 0.0).int(98, 0);
        let mut c = Enc::new();
        let oc = &o.contract;
        c.int(1, oc.con_id).string(2, &oc.symbol).string(3, &oc.sec_type);
        if !oc.exchange.is_empty() {
            c.string(8, &oc.exchange);
        }
        if !oc.primary_exch.is_empty() {
            c.string(9, &oc.primary_exch);
        }
        c.string(10, &oc.currency);
        let mut m = Enc::new();
        m.int(1, o.order_id).msg(2, &c).msg(3, &msg).msg(4, &Enc::new());
        self.send(PLACE_ORDER, &m)?;
        if let Some(i) = self.find_order(o.perm_id, o.client_id, o.order_id) {
            if kind == "LMT" { self.orders[i].lmt_price = price } else { self.orders[i].aux_price = price }
        }
        self.sleep(1.0);
        Ok(())
    }
}

fn fmt_qty(q: f64) -> String {
    if q.fract() == 0.0 { format!("{}", q as i64) } else { format!("{q}") }
}

impl Broker for Ibkr {
    fn account_id(&mut self) -> String {
        self.acct.clone()
    }

    fn net_liq_usd(&mut self) -> Result<f64, String> {
        let vals = self.account_values()?;
        let base = vals.iter().find(|v| v.0 == "NetLiquidation" && v.1 != "" && v.1 != "BASE").unwrap().1.clone();
        let get = |t: &str, c: &str| vals.iter().find(|v| v.0 == t && v.1 == c).map(|v| v.2.clone());
        let net: f64 = get("NetLiquidation", &base).unwrap_or_default().parse().map_err(|_| "bad NetLiquidation".to_string())?;
        if base == "USD" {
            return Ok(net);
        }
        let usd_rate: f64 = get("ExchangeRate", "USD").and_then(|v| v.parse().ok()).unwrap_or(f64::NAN);
        Ok(net / usd_rate)
    }

    fn usd_per(&mut self, currency: &str) -> Result<f64, String> {
        if currency == "USD" {
            return Ok(1.0);
        }
        let vals = self.account_values()?;
        let rate = |c: &str| vals.iter().find(|v| v.0 == "ExchangeRate" && v.1 == c).and_then(|v| v.2.parse::<f64>().ok());
        let a = rate(currency).ok_or(format!("KeyError: '{currency}'"))?;
        let u = rate("USD").ok_or("KeyError: 'USD'")?;
        Ok(a / u)
    }

    fn positions(&mut self) -> Vec<(String, i64)> {
        let mut out: Vec<(String, i64)> = vec![];
        for p in self.positions.iter().filter(|p| p.0 == self.acct) {
            if let Some(key) = self.by_conid.get(&p.1) {
                if p.2 != 0.0 {
                    match out.iter_mut().find(|e| &e.0 == key) {
                        Some(e) => e.1 = p.2 as i64,
                        None => out.push((key.clone(), p.2 as i64)),
                    }
                }
            }
        }
        out
    }

    fn other_positions(&mut self) -> Vec<String> {
        self.positions.iter().filter(|p| p.0 == self.acct && p.2 != 0.0 && !self.by_conid.contains_key(&p.1))
            .map(|p| format!("{} {}", p.3, p.2)).collect()
    }

    fn open_orders(&mut self) -> Vec<OpenOrder> {
        let mut out = vec![];
        for t in self.open_trades() {
            let Some(key) = self.by_conid.get(&t.con_id) else { continue };
            if t.order_ref.is_empty() {
                continue;
            }
            let kind = if t.order_type == "STP" { "STP" } else { "LMT" };
            let price = if kind == "STP" { t.aux_price } else { t.lmt_price };
            out.push(OpenOrder { r#ref: t.order_ref.clone(), ticker: key.clone(), action: t.action.clone(),
                                 qty: (t.total_qty - self.filled(t)) as i64, kind: kind.into(), price, parent: String::new() });
        }
        out
    }

    fn executions(&mut self) -> Vec<Execution> {
        let mut out = vec![];
        for e in &self.execs {
            let Some(key) = self.by_conid.get(&e.con_id) else { continue };
            if e.acct != self.acct {
                continue;
            }
            let comm = match &e.comm {
                Some((c, cur)) if cur == "USD" && c.is_finite() && *c < 1e300 => *c,
                _ => 0.0,
            };
            out.push(Execution { r#ref: e.order_ref.clone(), ticker: key.clone(), action: if e.side == "BOT" { "BUY".into() } else { "SELL".into() },
                                 qty: e.shares as i64, price: e.price, commission: comm });
        }
        out
    }

    fn round_price(&mut self, ticker: &str, price: f64, action: &str) -> f64 {
        if !self.ticks.contains_key(ticker) {
            let mut t = vec![(0.0, 0.01)];
            if let Some((_, ids)) = self.contracts.get(ticker).cloned() {
                if let Some(id) = ids.split(',').next().and_then(|x| x.trim().parse::<i64>().ok()) {
                    if !self.rules.contains_key(&id) {
                        let mut m = Enc::new();
                        m.int(1, id);
                        if self.send(REQ_MARKET_RULE, &m).is_ok() {
                            let _ = self.pump_until(Instant::now() + Duration::from_secs(10), |s| s.rules.contains_key(&id));
                        }
                    }
                    if let Some(r) = self.rules.get(&id).filter(|r| !r.is_empty()) {
                        let mut r = r.clone();
                        r.sort_by(|a, b| a.partial_cmp(b).unwrap());
                        t = r;
                    }
                }
            }
            self.ticks.insert(ticker.to_string(), t);
        }
        let ticks = &self.ticks[ticker];
        let inc = ticks.iter().filter(|(edge, _)| price >= *edge).map(|x| x.1).last().unwrap_or(0.01);
        let q = price / inc;
        let n = if action == "BUY" { q.floor() } else { q.ceil() };
        crate::py_round(n * inc, 6)
    }

    fn place_limit(&mut self, ticker: &str, action: &str, qty: i64, price: f64, r: &str) -> Result<(), String> {
        self.send_one(ticker, action, qty, "LMT", price, "DAY", r)
    }

    fn place_stop(&mut self, ticker: &str, qty: i64, stop: f64, r: &str) -> Result<(), String> {
        self.send_one(ticker, "SELL", qty, "STP", stop, "GTC", r)
    }

    fn place_bracket(&mut self, ticker: &str, qty: i64, price: f64, stop: f64, r: &str, stop_ref: &str) -> Result<(), String> {
        let pid = self.order_id();
        let parent = self.order_msg(0, 0, "BUY", qty, "LMT", price, "DAY", r, false);
        let cid = self.order_id();
        let child = self.order_msg(0, pid, "SELL", qty, "STP", stop, "GTC", stop_ref, true);
        self.track(pid, ticker, "BUY", qty, "LMT", price, "DAY", r, 0);
        self.track(cid, ticker, "SELL", qty, "STP", stop, "GTC", stop_ref, pid);
        self.place(pid, ticker, &parent)?;
        self.place(cid, ticker, &child)?;
        let done = ["Submitted", "PreSubmitted", "Filled", "Cancelled", "ApiCancelled", "Inactive"];
        for _ in 0..16 {
            self.sleep(0.5);
            if done.contains(&self.status_of(pid).0.as_str()) && done.contains(&self.status_of(cid).0.as_str()) {
                break;
            }
        }
        let bad: Vec<(String, Vec<String>)> = [pid, cid].iter().map(|i| self.status_of(*i))
            .filter(|(s, _)| ["Cancelled", "ApiCancelled", "Inactive"].contains(&s.as_str())).collect();
        if !bad.is_empty() {
            let logs: Vec<String> = bad.iter().flat_map(|b| b.1.clone()).collect();
            let why = if logs.is_empty() { bad[0].0.clone() } else { logs.join("; ") };
            return Err(format!("IBKR rejected the BUY {qty} {ticker} bracket: {why}"));
        }
        Ok(())
    }

    fn modify_stop(&mut self, r: &str, stop: f64) -> Result<(), String> {
        self.modify(r, "STP", stop)
    }

    fn modify_limit(&mut self, r: &str, price: f64) -> Result<(), String> {
        self.modify(r, "LMT", price)
    }

    fn cancel(&mut self, r: &str) -> Result<(), String> {
        let ids: Vec<i64> = self.open_trades().into_iter().filter(|o| o.order_ref == r).map(|o| o.order_id).collect();
        for id in ids {
            let mut m = Enc::new();
            m.int(1, id).msg(2, &Enc::new());
            self.send(CANCEL_ORDER, &m)?;
        }
        self.sleep(1.0);
        Ok(())
    }

    fn is_real(&self) -> bool {
        true
    }

    fn close(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}
