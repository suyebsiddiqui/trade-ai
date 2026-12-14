//! Phase 7: dashboard/app.py in Rust. Serves dashboard/bot.html unchanged, /api/status, /api/live,
//! /api/strategies, /api/chart?t=, the backtest charts in reports/*.png and the one write (POST /api/proposal).
//! Every JSON answer is built in the same order and printed the way Python's json.dumps prints it.
pub mod charts;
pub mod company;
pub mod readiness;
pub mod status;
pub mod strategies;

use bots::common;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub use bots::pyjson::dumps;

/// Where the dashboard reads from: the project root ($TB_ROOT in tests).
#[derive(Clone)]
pub struct Ctx {
    pub root: PathBuf,
}

impl Ctx {
    pub fn logs(&self, f: &str) -> PathBuf {
        self.root.join("logs").join(f)
    }
    pub fn res(&self, f: &str) -> PathBuf {
        self.root.join("results").join(f)
    }
    /// app.read: a JSON file under logs/, or the default when it is missing or not valid JSON.
    pub fn read(&self, name: &str, default: Value) -> Value {
        read_json_file(&self.logs(name)).unwrap_or(default)
    }
}

/// A JSON file as Python's json.loads reads it (NaN / Infinity allowed); None when missing or invalid.
pub fn read_json_file(p: &Path) -> Option<Value> {
    let t = std::fs::read_to_string(p).ok()?;
    tradecore::config::parse_py_json(&t).ok()
}

/// json.loads of a file that must be there (an error becomes the 500 answer, as in Python).
pub fn load_json(p: &Path) -> Result<Value, String> {
    let t = std::fs::read_to_string(p).map_err(|e| format!("FileNotFoundError: {e}"))?;
    tradecore::config::parse_py_json(&t).map_err(|e| format!("JSONDecodeError: {e}"))
}

/// app.tail: the last n lines (str.splitlines) of a utf-8 file; none when it is missing.
pub fn tail(p: &Path, n: usize) -> Vec<String> {
    let Ok(b) = std::fs::read(p) else { return vec![] };
    let t = String::from_utf8_lossy(&b).to_string();
    let lines = bots::scout::py_splitlines(&t);
    lines[lines.len().saturating_sub(n)..].iter().map(|s| s.to_string()).collect()
}

/// [json.loads(l) for l in lines]
pub fn json_lines(lines: &[String]) -> Result<Vec<Value>, String> {
    lines.iter().map(|l| tradecore::config::parse_py_json(l).map_err(|e| format!("JSONDecodeError: {e}"))).collect()
}

/// app._csv: csv.DictReader rows (the last n when n is given).
pub fn csv_rows(p: &Path, n: Option<usize>) -> Vec<Value> {
    let rows = common::read_csv_dicts(p);
    let k = n.map_or(0, |n| rows.len().saturating_sub(n));
    rows.into_iter().skip(k).map(Value::Object).collect()
}

/// format(x, ".{p}%")
pub fn pct(x: f64, p: usize) -> String {
    decide::pyfmt::pct(x, p, false)
}

/// format(x, "+.{p}%")
pub fn pct_plus(x: f64, p: usize) -> String {
    decide::pyfmt::pct(x, p, true)
}

/// str(value) inside an f-string
pub fn py_str(v: &Value) -> String {
    common::py_str(v)
}

pub fn f(x: f64) -> Value {
    bots::pyjson::f(x)
}

/// A number from JSON / TOML as a float (Python does int and float arithmetic alike here).
pub fn num(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => tradecore::config::py_float(v).unwrap_or_else(|| s.parse().unwrap_or(f64::NAN)),
        Value::Bool(b) => *b as i64 as f64,
        _ => f64::NAN,
    }
}

/// Python truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    common::truthy(v)
}

/// An item of a Python sum(): an int or a float.
#[derive(Clone, Copy)]
pub enum PyNum {
    Int(i64),
    Float(f64),
}

/// CPython 3.12 sum() with start 0: exact int fast path, then compensated (Neumaier) float sum; ints met in the
/// float loop are added without compensation.
pub fn py_sum(items: &[PyNum]) -> PyNum {
    let mut i = 0;
    let mut acc: i64 = 0;
    while i < items.len() {
        match items[i] {
            PyNum::Int(v) => acc += v,
            PyNum::Float(_) => break,
        }
        i += 1;
    }
    if i == items.len() {
        return PyNum::Int(acc);
    }
    let PyNum::Float(x0) = items[i] else { unreachable!() };
    let mut fr = acc as f64 + x0;
    let mut c = 0.0f64;
    for it in &items[i + 1..] {
        match *it {
            PyNum::Float(x) => {
                let t = fr + x;
                if fr.abs() >= x.abs() { c += (fr - t) + x } else { c += (x - t) + fr }
                fr = t;
            }
            PyNum::Int(v) => fr += v as f64,
        }
    }
    if c != 0.0 && c.is_finite() {
        fr += c;
    }
    PyNum::Float(fr)
}

/// sum() of floats only.
pub fn fsum(xs: &[f64]) -> f64 {
    match py_sum(&xs.iter().map(|&x| PyNum::Float(x)).collect::<Vec<_>>()) {
        PyNum::Float(x) => x,
        PyNum::Int(v) => v as f64,
    }
}

impl PyNum {
    pub fn as_f64(self) -> f64 {
        match self {
            PyNum::Int(v) => v as f64,
            PyNum::Float(x) => x,
        }
    }
    pub fn to_value(self) -> Value {
        match self {
            PyNum::Int(v) => Value::from(v),
            PyNum::Float(x) => f(x),
        }
    }
}

/// An object from (key, value) pairs, in order.
pub fn obj(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

/// The {"error": "..."} answer of a failed request.
pub fn error_body(e: &str) -> String {
    dumps(&obj(vec![("error", Value::String(e.to_string()))]), None)
}

/// Path.read_text(): text mode turns \r\n and \r into \n.
pub fn read_text_py(p: &Path) -> Option<String> {
    let b = std::fs::read(p).ok()?;
    Some(String::from_utf8_lossy(&b).replace("\r\n", "\n").replace('\r', "\n"))
}
