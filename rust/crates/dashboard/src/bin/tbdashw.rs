//! tbdashw: the dashboard server without a console window (for Windows Task Scheduler).
#![windows_subsystem = "windows"]

#[path = "tbdash.rs"]
mod tbdash;

fn main() {
    tbdash::main()
}
