//! tbw: the same program as tb, without a console window (for Windows Task Scheduler, like pythonw.exe).
//! `tbw tick` every 15 minutes; the bots it starts run as tbw too, so no window ever opens.
#![windows_subsystem = "windows"]

#[path = "tb.rs"]
mod tb;

fn main() {
    tb::main()
}
