//! tb: the Rust bot program. `tb <cmd> [flags]` = `python -m src.bot <cmd> [flags]` (see bots::cli);
//! `tb tick [--list | --run <bot>]` = `python -m src.tick` (bots::tick); `tb scanner eu|us` = src.bots.scanner.
//! The project folder is $TB_ROOT, else the current folder, else the parent of the executable that holds config/.
use std::process::exit;

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("tick") {          // the scheduler (python -m src.tick)
        match bots::tick::tick_main(&bots::common::root(), &args[1..]) {
            Ok(code) => exit(code),
            Err(e) => {
                eprintln!("{e}");
                exit(1);
            }
        }
    }
    if args.first().map(String::as_str) == Some("scanner") {       // python -m src.bots.scanner eu|us
        if args.len() != 2 || bots::scanner::run_of(&args[1]).is_none() {
            eprintln!("usage: python -m src.bots.scanner eu|us");
            exit(1);
        }
        let rt = bots::bot::Rt::new(&bots::common::root());
        match bots::scanner::main(&rt, &args[1]) {
            Ok(code) => exit(code),
            Err(e) => {
                eprintln!("{e}");
                exit(1);
            }
        }
    }
    let sub: Option<fn(&bots::bot::Rt, &[String]) -> Result<i32, String>> = match args.first().map(String::as_str) {
        Some("watchdog") => Some(bots::watchdog::main),          // python -m src.bots.watchdog [--offline]
        Some("review") => Some(bots::review::main),              // python -m src.bots.review [--no-send]
        Some("live") => Some(bots::live::main),                  // python -m src.bots.live [--start]
        Some("radar") => Some(bots::radar::main),                // python -m src.bots.radar
        Some("retire") => Some(bots::retire::main),              // python -m src.bots.retire [--dry-run]
        Some("scout") => Some(bots::scout::main),                // python -m src.bots.scout ops|research
        Some("lab") => Some(bots::lab::main),                    // python -m src.bots.lab tick
        _ => None,
    };
    if let Some(f) = sub {
        let rt = bots::bot::Rt::new(&bots::common::root());
        match f(&rt, &args[1..]) {
            Ok(code) => exit(code),
            Err(e) => {
                eprintln!("{e}");
                exit(1);
            }
        }
    }
    if args.first().map(String::as_str) == Some("data_bot") {       // python -m src.bots.data_bot eu|us
        if args.len() != 2 || bots::data_bot::run_of(&args[1]).is_none() {
            eprintln!("usage: python -m src.bots.data_bot eu|us");
            exit(1);
        }
        let rt = bots::bot::Rt::new(&bots::common::root());
        match bots::data_bot::main(&rt, &args[1]) {
            Ok(code) => exit(code),
            Err(e) => {
                eprintln!("{e}");
                exit(1);
            }
        }
    }
    if args.first().map(String::as_str) == Some("yahoo") {          // tests: tb yahoo <folder> <start> key=symbol ...
        let rt = bots::bot::Rt::new(&bots::common::root());
        let pairs: Vec<(String, String)> = args.iter().skip(3).filter_map(|a| a.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let (ok, failed) = bots::yahoo::download_many(&rt.data, &pairs, &args[2], &args[1]);
        println!("{}", serde_json::json!({"ok": ok, "failed": failed}));
        exit(0);
    }
    if args.first().map(String::as_str) == Some("ibkr-snapshot") {  // read-only: what the paper account holds (no orders)
        match bots::cli::ibkr_snapshot(&bots::common::root(), args.get(1).and_then(|x| x.parse().ok()).unwrap_or(6)) {
            Ok(v) => {
                println!("{v}");
                exit(0);
            }
            Err(e) => {
                eprintln!("{e}");
                exit(1);
            }
        }
    }
    let a = match bots::cli::parse(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{}\ntb: error: {e}", bots::cli::USAGE);
            exit(2);
        }
    };
    let root = bots::common::root();
    let rt = bots::bot::Rt::new(&root);
    match bots::cli::main_bot(&rt, &a, bots::common::now_nl()) {
        Ok(code) => exit(code),
        Err(e) => {
            eprintln!("{e}");
            exit(1);
        }
    }
}
