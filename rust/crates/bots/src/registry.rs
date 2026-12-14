//! src/bots/registry.py: every bot, in the order the scheduler walks them (a bot that needs another comes after it).
pub struct BotSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub cmd: &'static [&'static str],
    pub window: (&'static str, &'static str), // (settings table, key prefix): <prefix>_after .. <prefix>_until
    pub needs: &'static [&'static str],
    pub repeat: bool,
    pub timeout: u64,
}

const fn b(name: &'static str, title: &'static str, cmd: &'static [&'static str], window: (&'static str, &'static str),
           needs: &'static [&'static str], repeat: bool, timeout: u64) -> BotSpec {
    BotSpec { name, title, cmd, window, needs, repeat, timeout }
}

pub const BOTS: &[BotSpec] = &[
    b("live", "Live executor (always on)", &["src.bots.live", "--start"], ("bots", "live"), &[], true, 60),
    b("guard_am", "Guard (EU/UK open)", &["src.bot", "morning"], ("bot", "morning"), &[], false, 900),
    b("guard_pm", "Guard (US open)", &["src.bot", "morning"], ("bot", "afternoon"), &[], false, 900),
    b("data_eu", "Data bot (EU/UK)", &["src.bots.data_bot", "eu"], ("bot", "evening"), &[], false, 600),
    b("scan_eu", "Scanner (EU/UK)", &["src.bots.scanner", "eu"], ("bot", "evening"), &["data_eu"], false, 300),
    b("trader_eu", "Trader (EU/UK)", &["src.bot", "evening", "--cached"], ("bot", "evening"), &["data_eu"], false, 1200),
    b("data_us", "Data bot (US)", &["src.bots.data_bot", "us"], ("bot", "us_evening"), &[], false, 600),
    b("scan_us", "Scanner (US)", &["src.bots.scanner", "us"], ("bot", "us_evening"), &["data_us"], false, 300),
    b("trader_us", "Trader (US)", &["src.bot", "us-evening", "--cached"], ("bot", "us_evening"), &["data_us"], false, 1200),
    b("radar_us", "Breakout radar (US)", &["src.bots.radar"], ("bots", "radar_us"), &[], true, 300),
    b("watchdog", "Watchdog", &["src.bots.watchdog"], ("bots", "watchdog"), &[], true, 300),
    b("review", "Evening review", &["src.bots.review"], ("bots", "review"), &[], false, 120),
    b("scout", "Scout (improvements)", &["src.bots.scout", "ops"], ("bots", "scout"), &[], true, 120),
    b("research", "Scout research (nightly)", &["src.bots.scout", "research"], ("bots", "research"), &[], false, 120),
    b("lab", "Algo lab", &["src.bots.lab", "tick"], ("bots", "lab"), &[], true, 60),
    b("retire", "Retire bot", &["src.bots.retire"], ("bots", "retire"), &[], false, 120),
];

pub fn by_name(name: &str) -> Option<&'static BotSpec> {
    BOTS.iter().find(|b| b.name == name)
}

/// registry.window: (after, until) as "HH:MM" strings from settings.
pub fn window(s: &serde_json::Value, b: &BotSpec) -> Result<(String, String), String> {
    let t = &s[b.window.0];
    let g = |k: String| t[&k].as_str().map(String::from).ok_or(format!("{}.{k} missing", b.window.0));
    Ok((g(format!("{}_after", b.window.1))?, g(format!("{}_until", b.window.1))?))
}
