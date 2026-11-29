use std::collections::HashMap;
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::tail::Tail;
use super::{Quota, Usage, json};

const KEEP_BEHIND_NEWEST: Duration = Duration::from_secs(2 * 86400);

type FileKey = (u64, u64);

#[derive(Clone, Copy)]
struct SessionTotals {
    input: u64,
    output: u64,
}

pub struct Tracker {
    dir: PathBuf,
    files: HashMap<FileKey, FileState>,
    sessions: HashMap<String, SessionTotals>,
    buf: Vec<u8>,
    primed: bool,
}

struct FileState {
    path: PathBuf,
    tail: Tail,
    mtime: SystemTime,
    misses: u8,
}

impl Tracker {
    pub fn new(dir: &Path) -> Self {
        Tracker {
            dir: dir.to_path_buf(),
            files: HashMap::new(),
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
        for f in self.files.values_mut() {
            f.misses = f.misses.saturating_add(1);
        }
        let Ok(rd) = fs::read_dir(&self.dir) else {
            self.primed = true;
            return;
        };
        let mut changed: Vec<(bool, SystemTime, PathBuf, FileKey, u64, File)> = Vec::new();
        let mut rotated = Vec::new();
        let mut newest = None;
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let Some((file, key, mtime, len)) = open_file(&path) else {
                continue;
            };
            newest = newest.max(Some(mtime));
            let primed = self.primed;
            let state = self.files.entry(key).or_insert_with(|| FileState {
                path: path.clone(),
                tail: if primed {
                    Tail::from_start()
                } else {
                    Tail::from_end(len)
                },
                mtime,
                misses: 0,
            });
            state.path = path.clone();
            state.misses = 0;
            state.mtime = mtime;
            let is_old = is_rotated(&path);
            if state.tail.pending(len) {
                changed.push((!is_old, mtime, path.clone(), key, len, file));
            }
            if is_old {
                rotated.push((key, path, len));
            }
        }
        self.files.retain(|_, f| f.misses < 2);
        changed.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
        for (_, _, _, key, len, mut file) in changed {
            self.read(key, &mut file, len, usage);
        }
        if !rotated.is_empty()
            && let Some(_lock) = try_lock_dir(&self.dir)
        {
            for (key, path, len) in rotated {
                if self
                    .files
                    .get_mut(&key)
                    .is_some_and(|f| f.tail.pending(len))
                {
                    continue;
                }
                let matches_inode = fs::metadata(&path)
                    .ok()
                    .is_some_and(|md| (md.dev(), md.ino()) == key);
                if !matches_inode {
                    continue;
                }
                match fs::remove_file(&path) {
                    Ok(()) => {
                        self.files.remove(&key);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        self.files.remove(&key);
                    }
                    Err(_) => {}
                }
            }
        }
        self.prune(newest);
        self.primed = true;
    }

    fn read(&mut self, key: FileKey, file: &mut File, len: u64, usage: &mut Usage) {
        let Some(state) = self.files.get_mut(&key) else {
            return;
        };
        let count_tokens = self.primed;
        let sessions = &mut self.sessions;
        state.tail.read_file(file, len, &mut self.buf, |doc| {
            if let Some(quota) = json::value(doc, "quota") {
                json::object_entries(quota, |bucket, entry| {
                    if json::value(entry, "disabled") == Some(b"true") {
                        return;
                    }
                    let Some(remaining) = json::number(entry, "remaining_fraction") else {
                        return;
                    };
                    if !remaining.is_finite() {
                        return;
                    }
                    let Ok(bucket_name) = std::str::from_utf8(bucket) else {
                        return;
                    };
                    let used_percent = (1.0 - remaining.clamp(0.0, 1.0)) * 100.0;
                    let resets_at = json::string(entry, "reset_time")
                        .and_then(parse_rfc3339)
                        .filter(|&ts| ts > 0);
                    usage.set_quota(
                        &bucket_label(bucket_name),
                        Quota {
                            used_percent,
                            resets_at,
                        },
                    );
                });
            }
            let Some(sid) = session_id(doc) else {
                return;
            };
            if let Some(context) = json::value(doc, "context_window") {
                let cur_usage = json::value(context, "current_usage").filter(|v| *v != b"null");
                let cur_out = cur_usage
                    .and_then(|u| json::integer(u, "output_tokens"))
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                let cur_in = cur_usage
                    .map(|u| {
                        let count = |k| json::integer(u, k).unwrap_or(0).max(0) as u64;
                        count("input_tokens")
                            + count("cache_creation_input_tokens")
                            + count("cache_read_input_tokens")
                    })
                    .unwrap_or(0);
                let total_in = json::integer(context, "total_input_tokens")
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                if let Some(total_out) = json::integer(context, "total_output_tokens")
                    .and_then(|v| u64::try_from(v).ok())
                {
                    let prev = sessions.get(sid).copied();
                    if count_tokens {
                        let out_delta = match prev {
                            Some(p) => total_out.checked_sub(p.output).filter(|&d| d > 0),
                            None if total_out > 0 && cur_out > 0 && total_out == cur_out => {
                                Some(total_out)
                            }
                            None => None,
                        };
                        if let Some(out) = out_delta {
                            usage.add_tokens(cur_in, out);
                        } else if cur_in > 0 {
                            let input_only = match prev {
                                Some(p) => total_out == p.output && total_in > p.input,
                                None => total_out == 0 && total_in > 0 && cur_out == 0,
                            };
                            if input_only {
                                usage.add_tokens(cur_in, 0);
                            }
                        }
                    }
                    sessions.insert(
                        sid.to_string(),
                        SessionTotals {
                            input: total_in,
                            output: total_out,
                        },
                    );
                }
            }
        });
    }

    fn prune(&mut self, newest: Option<SystemTime>) {
        let Some(newest) = newest else { return };
        let has_stale = self.files.values().any(|f| {
            f.misses == 0
                && newest
                    .duration_since(f.mtime)
                    .is_ok_and(|d| d > KEEP_BEHIND_NEWEST)
        });
        if !has_stale {
            return;
        }
        let Some(_lock) = try_lock_dir(&self.dir) else {
            return;
        };
        self.files.retain(|&key, f| {
            if f.misses != 0 {
                return true;
            }
            let stale = newest
                .duration_since(f.mtime)
                .is_ok_and(|d| d > KEEP_BEHIND_NEWEST);
            if !stale {
                return true;
            }
            let Ok(md) = fs::metadata(&f.path) else {
                return false;
            };
            let still_stale = (md.dev(), md.ino()) == key
                && md
                    .modified()
                    .ok()
                    .and_then(|m| newest.duration_since(m).ok())
                    .is_some_and(|d| d > KEEP_BEHIND_NEWEST);
            if !still_stale {
                return true;
            }
            match fs::remove_file(&f.path) {
                Ok(()) => false,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => true,
            }
        });
    }
}

fn try_lock_dir(dir: &Path) -> Option<File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(".lock"))
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

fn open_file(path: &Path) -> Option<(File, FileKey, SystemTime, u64)> {
    let file = File::open(path).ok()?;
    let md = file.metadata().ok()?;
    Some((file, (md.dev(), md.ino()), md.modified().ok()?, md.len()))
}

fn is_rotated(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".old.jsonl"))
}

fn session_id(doc: &[u8]) -> Option<&str> {
    json::string(doc, "session_id")
        .filter(|s| !s.is_empty())
        .or_else(|| json::string(doc, "conversation_id").filter(|s| !s.is_empty()))
        .and_then(|s| std::str::from_utf8(s).ok())
}

fn bucket_label(key: &str) -> String {
    if key == "weekly" {
        return "7d".into();
    }
    match key.strip_suffix("-weekly") {
        Some(prefix) => format!("{} 7d", prefix.replace('-', " ")),
        None => key.replace('-', " "),
    }
}

fn parse_rfc3339(s: &[u8]) -> Option<i64> {
    if s.len() < 20
        || s[4] != b'-'
        || s[7] != b'-'
        || !matches!(s[10], b'T' | b't' | b' ')
        || s[13] != b':'
        || s[16] != b':'
    {
        return None;
    }
    let year = parse_digits(&s[0..4])?;
    let month = parse_digits(&s[5..7])?;
    let day = parse_digits(&s[8..10])?;
    let hour = parse_digits(&s[11..13])?;
    let min = parse_digits(&s[14..16])?;
    let sec = parse_digits(&s[17..19])?;

    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || hour > 23
        || min > 59
        || sec > 60
    {
        return None;
    }
    let sec = sec.min(59);

    let mut rest = &s[19..];
    if let Some((b'.', after_dot)) = rest.split_first() {
        let frac_len = after_dot.iter().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        rest = &after_dot[frac_len..];
    }

    let offset = match rest {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let oh = parse_digits(&[*h1, *h2])?;
            let om = parse_digits(&[*m1, *m2])?;
            if oh > 23 || om > 59 {
                return None;
            }
            let secs = oh * 3600 + om * 60;
            if *sign == b'+' { secs } else { -secs }
        }
        _ => return None,
    };

    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    Some(days * 86_400 + hour * 3600 + min * 60 + sec - offset)
}

fn parse_digits(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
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
            .map(|(l, q)| (l.as_str(), (q.used_percent * 1000.0).round() / 1000.0))
            .collect()
    }

    fn status(total_out: u64, cur_in: u64, cache_read: u64, cur_out: u64, quota: &str) -> String {
        format!(
            r#"{{"session_id":"s2","context_window":{{"total_input_tokens":1000,"total_output_tokens":{total_out},"current_usage":{{"input_tokens":{cur_in},"output_tokens":{cur_out},"cache_creation_input_tokens":0,"cache_read_input_tokens":{cache_read}}}}}{quota}}}"#
        )
    }

    #[test]
    fn parses_rfc3339_timestamps() {
        assert_eq!(parse_rfc3339(b"1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339(b"2026-11-29T18:00:00Z"), Some(1_795_975_200));
        assert_eq!(
            parse_rfc3339(b"2026-11-29T19:00:00+01:00"),
            Some(1_795_975_200)
        );
        assert_eq!(
            parse_rfc3339(b"2026-11-29T18:00:00.123456Z"),
            Some(1_795_975_200)
        );
        assert_eq!(parse_rfc3339(b"2024-02-29T00:00:00Z"), Some(1_709_164_800));
        assert_eq!(parse_rfc3339(b"2025-02-29T00:00:00Z"), None);
        assert_eq!(parse_rfc3339(b"not-a-timestamp"), None);
        assert_eq!(parse_rfc3339(b"2026-11-29T18:00:00.Z"), None);
    }

    #[test]
    fn formats_bucket_labels() {
        assert_eq!(bucket_label("gemini-5h"), "gemini 5h");
        assert_eq!(bucket_label("gemini-weekly"), "gemini 7d");
        assert_eq!(bucket_label("3p-5h"), "3p 5h");
        assert_eq!(bucket_label("3p-weekly"), "3p 7d");
        assert_eq!(bucket_label("gemini-flash-weekly"), "gemini flash 7d");
        assert_eq!(bucket_label("weekly"), "7d");
    }

    #[test]
    fn startup_reads_the_latest_quota_but_not_tokens() {
        let mut t = Tracker::new(&fixture("antigravity"));
        assert!(t.active());
        let mut u = Usage::default();
        t.poll(&mut u);
        assert_eq!(
            windows(&u),
            vec![
                ("3p 5h", 0.0),
                ("3p 7d", 0.0),
                ("gemini 5h", 17.5),
                ("gemini 7d", 8.5),
            ]
        );
        assert_eq!(u.windows[0].1.resets_at, None);
        assert_eq!(u.windows[2].1.resets_at, Some(1_795_975_200));
        assert_eq!((u.input_tokens, u.output_tokens), (0, 0));
    }

    #[test]
    fn counts_each_response_once_and_updates_quota() {
        let scratch = Scratch::copy_of("antigravity");
        let mut t = Tracker::new(&scratch.0);
        let mut u = Usage::default();
        t.poll(&mut u);

        let other = scratch.0.join("s2.jsonl");
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&other)
            .unwrap();
        writeln!(
            f,
            r#"{{"session_id":"s2","context_window":{{"total_input_tokens":0,"total_output_tokens":0,"current_usage":null}}}}"#
        )
        .unwrap();
        writeln!(f, "{}", status(77, 11_527, 0, 77, "")).unwrap();
        writeln!(f, "{}", status(77, 11_527, 0, 77, "")).unwrap();
        writeln!(f, "{}", status(88, 2_218, 9_470, 11, "")).unwrap();
        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (23_215, 88));

        let quota = r#","quota":{"gemini-5h":{"remaining_fraction":0.7,"reset_time":"2026-11-29T18:00:00Z"},"disabled-bucket":{"remaining_fraction":0.1,"disabled":true}}"#;
        writeln!(f, "{}", status(100, 1_000, 500, 12, quota)).unwrap();
        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (24_715, 100));
        assert_eq!(
            windows(&u),
            vec![
                ("3p 5h", 0.0),
                ("3p 7d", 0.0),
                ("gemini 5h", 30.0),
                ("gemini 7d", 8.5),
            ]
        );
    }

    #[test]
    fn resumed_unseen_session_baselines_without_counting_old_tokens() {
        let scratch = Scratch::copy_of("antigravity");
        let mut t = Tracker::new(&scratch.0);
        let mut u = Usage::default();
        t.poll(&mut u);

        let resumed = scratch.0.join("resumed.jsonl");
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&resumed)
            .unwrap();
        writeln!(f, "{}", status(5_000, 12_000, 3_000, 23, "")).unwrap();
        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (0, 0));

        writeln!(f, "{}", status(5_040, 1_000, 14_000, 40, "")).unwrap();
        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (15_000, 40));
    }

    #[test]
    fn unidentified_payloads_update_quota_without_counting_tokens() {
        let scratch = Scratch::copy_of("antigravity");
        let mut t = Tracker::new(&scratch.0);
        let mut u = Usage::default();
        t.poll(&mut u);

        let unknown = scratch.0.join("unknown.jsonl");
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&unknown)
            .unwrap();
        writeln!(
            f,
            r#"{{"session_id":"","conversation_id":"","context_window":{{"total_output_tokens":100,"current_usage":{{"input_tokens":500,"output_tokens":100}}}},"quota":{{"gemini-5h":{{"remaining_fraction":0.6,"reset_time":"2026-11-29T18:00:00Z"}}}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"session_id":"","context_window":{{"total_output_tokens":500,"current_usage":{{"input_tokens":800,"output_tokens":50}}}},"quota":{{"gemini-5h":{{"remaining_fraction":0.5,"reset_time":"2026-11-29T18:00:00Z"}}}}}}"#
        )
        .unwrap();
        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (0, 0));
        assert_eq!(
            windows(&u),
            vec![
                ("3p 5h", 0.0),
                ("3p 7d", 0.0),
                ("gemini 5h", 50.0),
                ("gemini 7d", 8.5),
            ]
        );
    }

    #[test]
    fn rotated_session_drains_unread_records_before_replacement() {
        let scratch = Scratch::copy_of("antigravity");
        let mut t = Tracker::new(&scratch.0);
        let mut u = Usage::default();
        t.poll(&mut u);

        let active = scratch.0.join("s2.jsonl");
        let old = scratch.0.join("s2.old.jsonl");
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&active)
            .unwrap();
        writeln!(f, "{}", status(100, 5_000, 0, 100, "")).unwrap();
        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (5_000, 100));

        writeln!(f, "{}", status(120, 2_000, 1_000, 20, "")).unwrap();
        drop(f);
        fs::rename(&active, &old).unwrap();
        fs::write(&active, format!("{}\n", status(150, 1_000, 4_000, 30, ""))).unwrap();

        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (13_000, 150));
        assert!(!old.exists());
    }

    #[test]
    fn counts_input_only_updates_when_output_tokens_do_not_increase() {
        let scratch = Scratch::copy_of("antigravity");
        let mut t = Tracker::new(&scratch.0);
        let mut u = Usage::default();
        t.poll(&mut u);

        let path = scratch.0.join("s3.jsonl");
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .unwrap();
        writeln!(
            f,
            r#"{{"session_id":"s3","context_window":{{"total_input_tokens":1000,"total_output_tokens":50,"current_usage":{{"input_tokens":1000,"output_tokens":50}}}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"session_id":"s3","context_window":{{"total_input_tokens":1800,"total_output_tokens":50,"current_usage":{{"input_tokens":800,"output_tokens":0}}}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"session_id":"s3","context_window":{{"total_input_tokens":1800,"total_output_tokens":50,"current_usage":{{"input_tokens":800,"output_tokens":0}}}}}}"#
        )
        .unwrap();
        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (1_800, 50));
    }

    #[test]
    fn counts_first_usage_when_dir_appears_after_startup() {
        let dir =
            std::env::temp_dir().join(format!("opto-antigravity-late-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut t = Tracker::new(&dir);
        let mut u = Usage::default();
        t.poll(&mut u);
        assert!(!t.active());

        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("s2.jsonl"),
            format!("{}\n", status(77, 11_527, 0, 77, "")),
        )
        .unwrap();
        t.poll(&mut u);
        assert!(t.active());
        assert_eq!((u.input_tokens, u.output_tokens), (11_527, 77));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_dir_is_inactive_and_harmless() {
        let mut t = Tracker::new(Path::new("/nonexistent/opto/antigravity"));
        assert!(!t.active());
        let mut u = Usage::default();
        t.poll(&mut u);
        assert_eq!(u, Usage::default());
    }
}
