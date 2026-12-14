//! Broker layer (src/broker.py). The bot only talks to a `Broker`: `FakeBroker` is the in-memory account for tests
//! and offline dry runs, `ibkr::Ibkr` the IBKR paper account (TWS API over a socket, protobuf messages).
//! Tickers are the keys of config [universe] (e.g. "CNDX"), never raw IBKR symbols.
pub mod ibkr;
pub mod pb;

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct OpenOrder {
    pub r#ref: String,
    pub ticker: String,
    pub action: String,
    pub qty: i64,
    pub kind: String, // LMT / STP
    pub price: f64,
    pub parent: String, // a bracket's stop: the ref of its buy (only live once that buy fills)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Execution {
    pub r#ref: String,
    pub ticker: String,
    pub action: String,
    pub qty: i64,
    pub price: f64,
    pub commission: f64,
}

pub trait Broker {
    fn account_id(&mut self) -> String;
    fn net_liq_usd(&mut self) -> Result<f64, String>;
    /// ticker -> shares, in the order the broker reports them
    fn positions(&mut self) -> Vec<(String, i64)>;
    fn other_positions(&mut self) -> Vec<String>;
    fn open_orders(&mut self) -> Vec<OpenOrder>;
    fn executions(&mut self) -> Vec<Execution>;
    fn place_limit(&mut self, ticker: &str, action: &str, qty: i64, price: f64, r#ref: &str) -> Result<(), String>;
    fn place_stop(&mut self, ticker: &str, qty: i64, stop: f64, r#ref: &str) -> Result<(), String>;
    /// BUY limit (DAY) + its SELL stop (GTC) together: the stop goes live when the buy fills, and is cancelled by
    /// the broker if the buy never fills.
    fn place_bracket(&mut self, ticker: &str, qty: i64, price: f64, stop: f64, r#ref: &str, stop_ref: &str) -> Result<(), String>;
    fn modify_stop(&mut self, r#ref: &str, stop: f64) -> Result<(), String>;
    fn modify_limit(&mut self, r#ref: &str, price: f64) -> Result<(), String>;
    fn cancel(&mut self, r#ref: &str) -> Result<(), String>;
    fn round_price(&mut self, _ticker: &str, price: f64, _action: &str) -> f64 {
        py_round(price, 2)
    }
    /// USD for 1 unit of `currency`
    fn usd_per(&mut self, _currency: &str) -> Result<f64, String> {
        Ok(1.0)
    }
    fn close(&mut self) {}
    /// The fake account's marks (offline dry runs value it at the bot's closes); a no-op for IBKR.
    fn set_marks(&mut self, _marks: &[(String, f64)]) {}
    /// A real account (IBKR): fills that happened while no bot ran are reconciled from its positions.
    fn is_real(&self) -> bool {
        false
    }
}

/// Python round(x, n) on a float (round-half-even on the exact binary value).
pub fn py_round(x: f64, n: usize) -> f64 {
    tradecore::pyfmt::round(x, n)
}

/// An ordered dict (Python dict semantics: insertion order, re-assigning keeps the place, pop removes).
#[derive(Debug, Clone, Default)]
pub struct Dict<V>(pub Vec<(String, V)>);

impl<V: Clone> Dict<V> {
    pub fn get(&self, k: &str) -> Option<&V> {
        self.0.iter().find(|e| e.0 == k).map(|e| &e.1)
    }
    pub fn get_mut(&mut self, k: &str) -> Option<&mut V> {
        self.0.iter_mut().find(|e| e.0 == k).map(|e| &mut e.1)
    }
    pub fn set(&mut self, k: &str, v: V) {
        match self.get_mut(k) {
            Some(x) => *x = v,
            None => self.0.push((k.to_string(), v)),
        }
    }
    pub fn pop(&mut self, k: &str) -> Option<V> {
        let i = self.0.iter().position(|e| e.0 == k)?;
        Some(self.0.remove(i).1)
    }
    pub fn values(&self) -> Vec<V> {
        self.0.iter().map(|e| e.1.clone()).collect()
    }
}

/// In-memory account (tests, offline dry runs), the same behaviour as src/broker.py FakeBroker.
#[derive(Debug, Clone)]
pub struct FakeBroker {
    pub cash: f64,
    pub pos: Dict<i64>,
    pub orders: Dict<OpenOrder>,
    pub execs: Vec<Execution>,
    pub marks: HashMap<String, f64>,
    pub placed: Vec<OpenOrder>,
    pub fx: HashMap<String, f64>,
    pub ccy: HashMap<String, String>,
}

impl Default for FakeBroker {
    fn default() -> Self {
        FakeBroker { cash: 100_000.0, pos: Dict::default(), orders: Dict::default(), execs: vec![], marks: HashMap::new(),
                     placed: vec![], fx: HashMap::new(), ccy: HashMap::new() }
    }
}

impl FakeBroker {
    fn usd(&self, cur: &str) -> f64 {
        if cur == "USD" { 1.0 } else { *self.fx.get(cur).unwrap_or(&f64::NAN) }
    }

    pub fn place_stop_parent(&mut self, ticker: &str, qty: i64, stop: f64, r: &str, parent: &str) {
        let o = OpenOrder { r#ref: r.into(), ticker: ticker.into(), action: "SELL".into(), qty, kind: "STP".into(), price: stop,
                            parent: parent.into() };
        self.orders.set(r, o.clone());
        self.placed.push(o);
    }

    /// DAY limit orders that didn't fill expire (and take their bracket stop with them).
    pub fn end_of_day(&mut self) {
        let lmts: Vec<String> = self.orders.0.iter().filter(|e| e.1.kind == "LMT").map(|e| e.0.clone()).collect();
        for r in lmts {
            let _ = self.cancel(&r);
        }
    }

    fn fill(&mut self, o: &OpenOrder, px: f64) {
        let sign = if o.action == "BUY" { 1 } else { -1 };
        let cur = self.ccy.get(&o.ticker).cloned().unwrap_or_else(|| "USD".into());
        let q = self.pos.get(&o.ticker).copied().unwrap_or(0);
        self.pos.set(&o.ticker, q + sign * o.qty);
        self.cash -= (sign * o.qty) as f64 * px * self.usd(&cur);
        self.execs.push(Execution { r#ref: o.r#ref.clone(), ticker: o.ticker.clone(), action: o.action.clone(), qty: o.qty,
                                    price: px, commission: 0.0 });
        self.orders.pop(&o.r#ref);
    }

    /// Simulate the next open: marketable limits fill at the open price; gapped stops fill at the open.
    pub fn market_open(&mut self, opens: &[(String, f64)]) {
        self.execs.clear();
        let get = |t: &str| opens.iter().find(|e| e.0 == t).map(|e| e.1);
        for o in self.orders.values().into_iter().filter(|o| o.kind == "LMT") {
            if let Some(p) = get(&o.ticker) {
                if (o.action == "BUY" && p <= o.price) || (o.action == "SELL" && p >= o.price) {
                    self.fill(&o, p);
                }
            }
        }
        for o in self.orders.values().into_iter().filter(|o| o.kind == "STP") {
            if !o.parent.is_empty() && self.orders.get(&o.parent).is_some() {
                continue; // bracket stop: not live until its buy has filled
            }
            if let Some(x) = self.orders.get_mut(&o.r#ref) {
                x.parent = String::new();
            }
            if let Some(p) = get(&o.ticker) {
                if p <= o.price {
                    let cur = self.orders.get(&o.r#ref).cloned().unwrap();
                    self.fill(&cur, p);
                }
            }
        }
        for (t, p) in opens {
            self.marks.insert(t.clone(), *p);
        }
    }
}

impl Broker for FakeBroker {
    fn account_id(&mut self) -> String {
        "DU0000000".into()
    }
    fn net_liq_usd(&mut self) -> Result<f64, String> {
        let mut sum = 0.0;
        for (t, q) in &self.pos.0 {
            let cur = self.ccy.get(t).cloned().unwrap_or_else(|| "USD".into());
            sum += *q as f64 * self.marks.get(t).copied().unwrap_or(0.0) * self.usd(&cur);
        }
        Ok(self.cash + sum)
    }
    fn positions(&mut self) -> Vec<(String, i64)> {
        self.pos.0.iter().filter(|e| e.1 != 0).cloned().collect()
    }
    fn other_positions(&mut self) -> Vec<String> {
        vec![]
    }
    fn open_orders(&mut self) -> Vec<OpenOrder> {
        self.orders.values()
    }
    fn executions(&mut self) -> Vec<Execution> {
        self.execs.clone()
    }
    fn place_limit(&mut self, ticker: &str, action: &str, qty: i64, price: f64, r: &str) -> Result<(), String> {
        let o = OpenOrder { r#ref: r.into(), ticker: ticker.into(), action: action.into(), qty, kind: "LMT".into(), price,
                            parent: String::new() };
        self.orders.set(r, o.clone());
        self.placed.push(o);
        Ok(())
    }
    fn place_stop(&mut self, ticker: &str, qty: i64, stop: f64, r: &str) -> Result<(), String> {
        self.place_stop_parent(ticker, qty, stop, r, "");
        Ok(())
    }
    fn place_bracket(&mut self, ticker: &str, qty: i64, price: f64, stop: f64, r: &str, stop_ref: &str) -> Result<(), String> {
        self.place_limit(ticker, "BUY", qty, price, r)?;
        self.place_stop_parent(ticker, qty, stop, stop_ref, r);
        Ok(())
    }
    fn modify_stop(&mut self, r: &str, stop: f64) -> Result<(), String> {
        self.orders.get_mut(r).ok_or(format!("KeyError: '{r}'"))?.price = stop;
        Ok(())
    }
    fn modify_limit(&mut self, r: &str, price: f64) -> Result<(), String> {
        self.orders.get_mut(r).ok_or(format!("KeyError: '{r}'"))?.price = price;
        Ok(())
    }
    fn cancel(&mut self, r: &str) -> Result<(), String> {
        self.orders.pop(r);
        let kids: Vec<String> = self.orders.0.iter().filter(|e| e.1.parent == r).map(|e| e.0.clone()).collect();
        for k in kids {
            self.orders.pop(&k);
        }
        Ok(())
    }
    fn usd_per(&mut self, currency: &str) -> Result<f64, String> {
        if currency == "USD" {
            Ok(1.0)
        } else {
            self.fx.get(currency).copied().ok_or(format!("KeyError: '{currency}'"))
        }
    }
    fn set_marks(&mut self, marks: &[(String, f64)]) {
        for (t, p) in marks {
            self.marks.insert(t.clone(), *p);
        }
    }
}
