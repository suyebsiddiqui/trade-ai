//! src/bots/lab.py, the scheduler hook (`tick`): starts one detached lab run at most every [lab].every_minutes.
//! The lab run itself (generate -> train -> luck check -> history -> locked test -> add, and the paper-loss
//! retirement) is a research study and stays `python -m src.bots.lab run`, like the scout's research jobs.
use crate::bot::Rt;
use crate::common::{self, bots_dir, read_json, write_json};
use serde_json::json;

/// lab.tick: the one-line verdict the scheduler shows.
pub fn tick(rt: &Rt, s: &serde_json::Value) -> Result<String, String> {
    let jf = bots_dir(&rt.home).join("lab_job.json");
    let job = read_json(&jf).filter(|j| common::truthy(j));
    if let Some(j) = &job {
        if common::pid_alive(j["pid"].as_i64()) {
            return Ok(format!("lab run busy since {}", common::s(j, "started").chars().skip(11).take(5).collect::<String>()));
        }
    }
    let every = common::inum(&s["lab"]["every_minutes"]);
    if let Some(last) = job.as_ref().and_then(|j| j["started"].as_str()).filter(|x| !x.is_empty()) {
        let t = chrono::NaiveDateTime::parse_from_str(last, "%Y-%m-%dT%H:%M:%S").map_err(|e| format!("ValueError: {e}"))?;
        let now = common::now_nl().naive_local();
        if ((now - t).num_milliseconds() as f64 / 1000.0) < (every * 60) as f64 {
            return Ok(format!("next lab run after {every} min (last {})", last.chars().skip(11).take(5).collect::<String>()));
        }
    }
    let log = bots_dir(&rt.home).join("lab_run.log");
    common::append(&log, &format!("--- {} lab run started\n", common::now_nl().format("%Y-%m-%d %H:%M:%S")));
    let pid = common::spawn_detached(&[crate::tick::python(), "-W".into(), "ignore".into(), "-u".into(), "-m".into(),
                                       "src.bots.lab".into(), "run".into()], &rt.data, &log, true)?;
    write_json(&jf, &json!({"pid": pid, "started": common::now_nl().format("%Y-%m-%dT%H:%M:%S").to_string()}))?;
    Ok("started a lab run".into())
}

/// `tb lab [tick]` = python -m src.bots.lab tick (a `run` is handed to the Python lab).
pub fn main(rt: &Rt, args: &[String]) -> Result<i32, String> {
    let s = tradecore::config::load_settings(&rt.data).map_err(|e| e.to_string())?;
    if !common::truthy(&s["lab"]["enabled"]) {
        common::summary("algo lab is switched off ([lab].enabled)");
        return Ok(common::DONE);
    }
    match args.first().map(String::as_str).unwrap_or("tick") {
        "tick" => {
            common::summary(&tick(rt, &s)?);
            Ok(common::DONE)
        }
        _ => {
            let st = std::process::Command::new(crate::tick::python()).args(["-m", "src.bots.lab", "run"]).current_dir(&rt.data)
                .status().map_err(|e| e.to_string())?;
            Ok(st.code().unwrap_or(1))
        }
    }
}
