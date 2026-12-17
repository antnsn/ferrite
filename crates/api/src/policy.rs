//! Rules the controller keeps applied while Ferrite runs: the IP filter
//! and the schedule for the alternative speed limits.

use std::path::PathBuf;
use std::time::SystemTime;

use ferrite_config::Config;
use ferrite_engine::IpFilter;
use serde_json::{Value, json};

use crate::Controller;

/// What the filter in the session was built from.
#[derive(Default)]
pub(crate) struct FilterState {
    source: Option<(bool, PathBuf, String, Option<SystemTime>)>,
    /// Why the filter is not what the settings ask for, if so.
    problem: Option<String>,
}

fn source_of(cfg: &Config) -> (bool, PathBuf, String, Option<SystemTime>) {
    let c = &cfg.connection;
    let stamp = c.ip_filter_enabled.then(|| crate::stamp_of(&c.ip_filter_path)).flatten();
    (c.ip_filter_enabled, c.ip_filter_path.clone(), c.banned_ips.clone(), stamp)
}

impl Controller {
    /// Build the IP filter again if the settings or the file changed.
    pub(crate) fn refresh_ip_filter(&self) {
        let source = source_of(&self.config());
        let mut state = self.filter.lock().unwrap();
        if state.source.as_ref() == Some(&source) {
            return;
        }
        let (enabled, path, banned, _) = &source;
        let mut filter = IpFilter::new();
        let mut problems = Vec::new();
        if *enabled {
            // Blocklists are not always UTF-8; the addresses are ASCII either way.
            match std::fs::read(path) {
                Ok(bytes) => {
                    let (from_file, bad) = IpFilter::parse(&String::from_utf8_lossy(&bytes));
                    if bad > 0 {
                        problems.push(format!("{bad} lines of {} were not understood", path.display()));
                    }
                    filter = from_file;
                }
                Err(e) => problems.push(format!("{}: {e}", path.display())),
            }
        }
        for entry in banned.split([',', ';', '\n']).map(str::trim).filter(|e| !e.is_empty()) {
            if !filter.block(entry) {
                problems.push(format!("banned address '{entry}' was not understood"));
            }
        }
        self.session.set_ip_filter(filter);
        state.problem = (!problems.is_empty()).then(|| problems.join("; "));
        state.source = Some(source);
    }

    pub(crate) fn ip_filter_json(&self) -> Value {
        let (ranges, refused) = self.session.ip_filter_stats();
        json!({
            "enabled": self.config().connection.ip_filter_enabled,
            "ranges": ranges,
            "refused": refused,
            "error": self.filter.lock().unwrap().problem,
        })
    }

    /// Follow the speed schedule. The alternative limits are switched only
    /// when the schedule crosses a boundary, so flipping them by hand holds
    /// until the next one.
    pub(crate) fn follow_schedule(&self, weekday: u8, minute: u16) {
        let speed = self.config().speed;
        let mut last = self.scheduled.lock().unwrap();
        if !speed.schedule_enabled {
            *last = None;
            return;
        }
        let want = speed.scheduled(weekday, minute);
        if *last == Some(want) {
            return;
        }
        *last = Some(want);
        drop(last);
        if speed.use_alt_limits != want {
            let _ = self.set("speed.use_alt_limits", if want { "true" } else { "false" });
        }
    }

    pub(crate) fn follow_schedule_now(&self) {
        use chrono::{Datelike, Timelike};
        let now = chrono::Local::now();
        self.follow_schedule(now.weekday().num_days_from_monday() as u8, (now.hour() * 60 + now.minute()) as u16);
    }
}
