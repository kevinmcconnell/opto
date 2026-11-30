//! Claude Code pipes the session's JSON to a status line command, which is the only place
//! it reports its rate-limit windows. The `opto-claude-statusline` script appends that
//! JSON as one line to `<session_id>.jsonl` in opto's state directory, and this tracker
//! tails those files. Claude Code runs the command too seldom to count tokens by, so
//! `claude_transcripts` counts them instead.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::tail::Tail;
use super::{Quota, Usage, json, modified};

const KEEP_BEHIND_NEWEST: Duration = Duration::from_secs(2 * 86400);
const WINDOWS: [(&str, &str); 2] = [("five_hour", "5h"), ("seven_day", "7d")];

pub struct Tracker {
    dir: PathBuf,
    sessions: HashMap<PathBuf, Session>,
    buf: Vec<u8>,
    primed: bool,
}

struct Session {
    tail: Tail,
    mtime: SystemTime,
    seen: bool,
}

impl Tracker {
    pub fn new(dir: &Path) -> Self {
        Tracker {
            dir: dir.to_path_buf(),
            sessions: HashMap::new(),
            buf: Vec::new(),
            primed: false,
        }
    }

    pub fn active(&self) -> bool {
        self.dir.is_dir()
    }

    pub fn describe(&self) -> String {
        format!("{}/*.jsonl", self.dir.display())
    }

    pub fn poll(&mut self, usage: &mut Usage) {
        for s in self.sessions.values_mut() {
            s.seen = false;
        }
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut changed = Vec::new();
        let mut newest = None;
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let Some((mtime, len)) = modified(&path) else {
                continue;
            };
            newest = newest.max(Some(mtime));
            let primed = self.primed;
            let state = self
                .sessions
                .entry(path.clone())
                .or_insert_with(|| Session {
                    tail: if primed {
                        Tail::from_start()
                    } else {
                        Tail::from_end(len)
                    },
                    mtime,
                    seen: false,
                });
            state.seen = true;
            state.mtime = mtime;
            if state.tail.pending(len) {
                changed.push((mtime, path, len));
            }
        }
        self.sessions.retain(|_, s| s.seen);
        changed.sort();
        for (_, path, len) in &changed {
            self.read(path, *len, usage);
        }
        self.prune(newest);
        self.primed = true;
    }

    fn read(&mut self, path: &Path, len: u64, usage: &mut Usage) {
        let Some(state) = self.sessions.get_mut(path) else {
            return;
        };
        state.tail.read(path, len, &mut self.buf, |doc| {
            if let Some(limits) = json::value(doc, "rate_limits") {
                for (key, label) in WINDOWS {
                    let Some(window) = json::value(limits, key) else {
                        continue;
                    };
                    let Some(used_percent) = json::number(window, "used_percentage") else {
                        continue;
                    };
                    let resets_at = json::integer(window, "resets_at");
                    usage.set_quota(
                        label,
                        Quota {
                            used_percent,
                            resets_at,
                        },
                    );
                }
            }
        });
    }

    /// Files well behind the newest one belong to sessions that have ended.
    fn prune(&mut self, newest: Option<SystemTime>) {
        let Some(newest) = newest else { return };
        self.sessions.retain(|path, s| {
            let stale = newest
                .duration_since(s.mtime)
                .is_ok_and(|d| d > KEEP_BEHIND_NEWEST);
            if stale {
                let _ = fs::remove_file(path);
            }
            !stale
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Scratch, fixture};
    use super::*;
    use std::io::Write;

    fn windows(u: &Usage) -> Vec<(&str, f64)> {
        u.windows
            .iter()
            .map(|(l, q)| (l.as_str(), q.used_percent))
            .collect()
    }

    fn status(api_ms: i64, limits: &str) -> String {
        format!(
            r#"{{"session_id":"s2","cost":{{"total_cost_usd":0.1,"total_api_duration_ms":{api_ms}}},"context_window":{{"total_input_tokens":20000,"total_output_tokens":300,"current_usage":null}}{limits}}}"#
        )
    }

    #[test]
    fn startup_reads_the_latest_quota() {
        let mut t = Tracker::new(&fixture("claude"));
        assert!(t.active());
        let mut u = Usage::default();
        t.poll(&mut u);
        assert_eq!(windows(&u), vec![("5h", 23.5), ("7d", 41.2)]);
        assert_eq!(u.windows[1].1.resets_at, Some(1738857600));
        assert_eq!((u.input_tokens, u.output_tokens), (0, 0));
    }

    #[test]
    fn later_lines_update_the_quota_and_count_no_tokens() {
        let scratch = Scratch::copy_of("claude");
        let mut t = Tracker::new(&scratch.0);
        let mut u = Usage::default();
        t.poll(&mut u);

        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(scratch.0.join("s2.jsonl"))
            .unwrap();
        writeln!(f, "{}", status(100, "")).unwrap();
        let limits = r#","rate_limits":{"five_hour":{"used_percentage":30,"resets_at":5}}"#;
        writeln!(f, "{}", status(250, limits)).unwrap();
        t.poll(&mut u);
        assert_eq!(windows(&u), vec![("5h", 30.0), ("7d", 41.2)]);
        assert_eq!((u.input_tokens, u.output_tokens), (0, 0));
    }

    #[test]
    fn missing_dir_is_inactive_and_harmless() {
        let mut t = Tracker::new(Path::new("/nonexistent/opto/claude"));
        assert!(!t.active());
        let mut u = Usage::default();
        t.poll(&mut u);
        assert_eq!(u, Usage::default());
    }
}
