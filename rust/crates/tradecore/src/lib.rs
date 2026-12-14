//! tradecore: the base layer of the Rust port (see docs/RUST_PORT.md, phase 1).
//! - `config`: load_settings(), the same three-file merge as src/config.py
//! - `bars`: daily OHLCV CSVs and panels, the same as src/data.py (load / load_panel)
pub mod bars;
pub mod config;
pub mod pyfmt;
