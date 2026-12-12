//! tc: inspection tool for the parity tests.
//!   tc settings <project-dir>                          merged settings as JSON (keys sorted)
//!   tc panel <project-dir> <folder> <outer|inner> K1,K2,...   the panel as JSON {dates, keys, close, open}
use serde_json::{json, Value};
use std::path::PathBuf;

fn sorted(v: Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<_> = m.into_iter().collect();
            keys.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(keys.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        Value::Array(a) => Value::Array(a.into_iter().map(sorted).collect()),
        x => x,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let out = match args.get(1).map(String::as_str) {
        Some("settings") => tradecore::config::load_settings(&PathBuf::from(&args[2])).map(sorted).map_err(|e| e.to_string()),
        Some("panel") => {
            let keys: Vec<String> = args[5].split(',').map(String::from).collect();
            tradecore::bars::load_panel(&PathBuf::from(&args[2]), &keys, args[4] == "outer", &args[3]).map(|p| {
                let f = |name: &str| -> Value {
                    json!(p.fields[name].iter().map(|c| c.iter().map(|x| if x.is_nan() { Value::Null } else { json!(x) }).collect::<Vec<_>>()).collect::<Vec<_>>())
                };
                json!({"dates": p.dates.iter().map(|d| d.to_string()).collect::<Vec<_>>(), "keys": p.keys,
                       "close": f("close"), "open": f("open")})
            })
        }
        _ => Err("usage: tc settings <dir> | tc panel <dir> <folder> <outer|inner> K1,K2".to_string()),
    };
    match out {
        Ok(v) => println!("{v}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
