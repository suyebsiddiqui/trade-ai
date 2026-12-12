//! Daily bars: data/<folder>/<KEY>.csv with the header Date,Open,High,Low,Close,Volume (written by src/data.py).
//! `load_panel` mirrors src/data.py: one column per key, inner or outer join on dates, NaN where a key has no bar.
use chrono::NaiveDate;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];

#[derive(Debug, Clone)]
pub struct Bars {
    pub dates: Vec<NaiveDate>,
    /// open, high, low, close, volume (same order as FIELDS)
    pub cols: [Vec<f64>; 5],
}

fn num(s: &str) -> f64 {
    let s = s.trim();
    if s.is_empty() { f64::NAN } else { s.parse().unwrap_or(f64::NAN) }
}

pub fn load(root: &Path, folder: &str, key: &str) -> Result<Bars, String> {
    let p = root.join("data").join(folder).join(format!("{key}.csv"));
    let text = std::fs::read_to_string(&p).map_err(|e| format!("{} missing: {e}", p.display()))?;
    let mut lines = text.lines();
    let head: Vec<String> = lines.next().unwrap_or("").split(',').map(|h| h.trim().to_lowercase()).collect();
    let at = |name: &str| head.iter().position(|h| h == name);
    let di = at("date").ok_or("no Date column")?;
    let idx: Vec<usize> = FIELDS.iter().map(|f| at(f).ok_or(format!("no {f} column in {}", p.display()))).collect::<Result<_, _>>()?;
    let mut b = Bars { dates: vec![], cols: Default::default() };
    for line in lines.filter(|l| !l.trim().is_empty()) {
        let parts: Vec<&str> = line.split(',').collect();
        let d = parts.get(di).ok_or("short row")?;
        let date = NaiveDate::parse_from_str(&d[..10.min(d.len())], "%Y-%m-%d").map_err(|e| format!("bad date {d}: {e}"))?;
        b.dates.push(date);
        for (c, &i) in idx.iter().enumerate() {
            b.cols[c].push(parts.get(i).map(|v| num(v)).unwrap_or(f64::NAN));
        }
    }
    Ok(b)
}

/// One field across many keys: dates x keys, NaN where a key has no bar that day.
#[derive(Debug, Clone)]
pub struct Panel {
    pub dates: Vec<NaiveDate>,
    pub keys: Vec<String>,
    /// field name -> column per key (same order as `keys`), each aligned to `dates`
    pub fields: BTreeMap<String, Vec<Vec<f64>>>,
}

pub fn load_panel(root: &Path, keys: &[String], outer: bool, folder: &str) -> Result<Panel, String> {
    let frames: Vec<Bars> = keys.iter().map(|k| load(root, folder, k)).collect::<Result<_, _>>()?;
    let mut idx: Option<BTreeSet<NaiveDate>> = None;
    for b in &frames {
        let ds: BTreeSet<NaiveDate> = b.dates.iter().copied().collect();
        idx = Some(match idx {
            None => ds,
            Some(cur) if outer => cur.union(&ds).copied().collect(),
            Some(cur) => cur.intersection(&ds).copied().collect(),
        });
    }
    let dates: Vec<NaiveDate> = idx.unwrap_or_default().into_iter().collect();
    let pos: BTreeMap<NaiveDate, usize> = dates.iter().enumerate().map(|(i, d)| (*d, i)).collect();
    let mut fields = BTreeMap::new();
    for (fi, f) in FIELDS.iter().enumerate() {
        let cols: Vec<Vec<f64>> = frames
            .iter()
            .map(|b| {
                let mut col = vec![f64::NAN; dates.len()];
                for (d, v) in b.dates.iter().zip(&b.cols[fi]) {
                    if let Some(&i) = pos.get(d) {
                        col[i] = *v;
                    }
                }
                col
            })
            .collect();
        fields.insert(f.to_string(), cols);
    }
    Ok(Panel { dates, keys: keys.to_vec(), fields })
}
