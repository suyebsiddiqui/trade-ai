//! tb: the Rust bot program. `tb <cmd> [flags]` = `python -m src.bot <cmd> [flags]` (see bots::cli);
//! `tb tick [--list | --run <bot>]` = `python -m src.tick` (bots::tick); `tb scanner eu|us` = src.bots.scanner.
//! The project folder is $TB_ROOT, else the current folder, else the parent of the executable that holds config/.
use std::process::exit;

fn main() {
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
