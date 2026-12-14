//! bots: the Rust port of the bots that never touch the broker (phase 6, docs/RUST_PORT.md).
//! - `registry`: which bots exist, their windows and needs (src/bots/registry.py)
//! - `tick`: the scheduler's pure decisions (src/tick.py: due, market_open, acts_now, downtime)
//! - `retire`: the nightly verdict per book (src/bots/retire.py: results_for, verdict), read-only
pub mod bot;
pub mod cli;
pub mod data_bot;
pub mod lab;
pub mod live;
pub mod radar;
pub mod registry;
pub mod review;
pub mod retire;
pub mod scout;
pub mod scanner;
pub mod tick;
pub mod watchdog;
pub mod yahoo;
pub mod common;
pub mod pyjson;
