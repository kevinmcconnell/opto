use std::collections::HashMap;
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use opto_core::SensorKind;

use super::tail::Tail;
use super::{Quota, Usage, json};

const KEEP_BEHIND_NEWEST: Duration = Duration::from_secs(2 * 86400);
const PRODUCT_DIRS: [&str; 3] = ["antigravity-cli", "antigravity", "antigravity-ide"];
const TRANSCRIPT_SUFFIX: &str = ".system_generated/logs/transcript.jsonl";

type FileKey = (u64, u64);

pub struct Tracker {
    status_dir: Option<PathBuf>,
    home_dir: Option<PathBuf>,
    status_files: HashMap<FileKey, StatusFile>,
    transcripts: HashMap<PathBuf, TranscriptFile>,
    buf: Vec<u8>,
    primed: bool,
}

struct StatusFile {
    path: PathBuf,
    tail: Tail,
    mtime: SystemTime,
    misses: u8,
}

struct TranscriptFile {
    key: FileKey,
    tail: Tail,
    mtime: SystemTime,
    max_step: Option<i64>,
    seen: bool,
}

impl Tracker {
    pub fn new(status_dir: Option<&Path>, home_dir: Option<&Path>) -> Self {
        Tracker {
            status_dir: status_dir.map(Path::to_path_buf),
            home_dir: home_dir.map(Path::to_path_buf),
            status_files: HashMap::new(),
            transcripts: HashMap::new(),
            buf: Vec::new(),
            primed: false,
        }
    }

    pub fn active(&self) -> bool {
        self.status_dir.as_deref().is_some_and(Path::is_dir) || self.brain_dirs().next().is_some()
    }

    pub fn describe(&self, kind: SensorKind) -> String {
        match kind {
            SensorKind::Quota => self
                .status_dir
                .as_ref()
                .map(|d| format!("{}/*.jsonl", d.display()))
                .unwrap_or_default(),
            SensorKind::Tokens => {
                let dirs: Vec<String> = self
                    .brain_dirs()
                    .map(|d| format!("{}/*/{TRANSCRIPT_SUFFIX}", d.display()))
                    .collect();
                if !dirs.is_empty() {
                    dirs.join(", ")
                } else {
                    self.home_dir
                        .as_ref()
                        .map(|d| {
                            format!(
                                "{}/antigravity-cli/brain/*/{TRANSCRIPT_SUFFIX}",
                                d.display()
                            )
                        })
                        .unwrap_or_default()
                }
            }
            _ => String::new(),
        }
    }

    pub fn poll(&mut self, usage: &mut Usage) {
        self.poll_status(usage);
        self.poll_transcripts(usage);
        self.primed = true;
    }

    fn brain_dirs(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.home_dir.iter().flat_map(|home| {
            PRODUCT_DIRS
                .into_iter()
                .map(move |name| home.join(name).join("brain"))
                .filter(|d| d.is_dir())
        })
    }

    fn poll_status(&mut self, usage: &mut Usage) {
        let Some(dir) = self.status_dir.clone() else {
            return;
        };
        for f in self.status_files.values_mut() {
            f.misses = f.misses.saturating_add(1);
        }
        let Ok(rd) = fs::read_dir(&dir) else {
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
            let state = self.status_files.entry(key).or_insert_with(|| StatusFile {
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
        self.status_files.retain(|_, f| f.misses < 2);
        changed.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
        for (_, _, _, key, len, mut file) in changed {
            let Some(state) = self.status_files.get_mut(&key) else {
                continue;
            };
            state.tail.read_file(&mut file, len, &mut self.buf, |doc| {
                read_quota(doc, usage);
            });
        }
        if !rotated.is_empty()
            && let Some(_lock) = try_lock_dir(&dir)
        {
            for (key, path, len) in rotated {
                if self
                    .status_files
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
                        self.status_files.remove(&key);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        self.status_files.remove(&key);
                    }
                    Err(_) => {}
                }
            }
        }
        self.prune_status(&dir, newest);
    }

    fn prune_status(&mut self, dir: &Path, newest: Option<SystemTime>) {
        let Some(newest) = newest else { return };
        let has_stale = self.status_files.values().any(|f| {
            f.misses == 0
                && newest
                    .duration_since(f.mtime)
                    .is_ok_and(|d| d > KEEP_BEHIND_NEWEST)
        });
        if !has_stale {
            return;
        }
        let Some(_lock) = try_lock_dir(dir) else {
            return;
        };
        self.status_files.retain(|&key, f| {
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

    fn poll_transcripts(&mut self, usage: &mut Usage) {
        let brain_dirs: Vec<PathBuf> = self.brain_dirs().collect();
        if brain_dirs.is_empty() {
            return;
        }
        for f in self.transcripts.values_mut() {
            f.seen = false;
        }
        let mut changed: Vec<(SystemTime, PathBuf, u64, File)> = Vec::new();
        for brain in brain_dirs {
            let Ok(rd) = fs::read_dir(&brain) else {
                continue;
            };
            for entry in rd.flatten() {
                let path = entry.path().join(TRANSCRIPT_SUFFIX);
                let Some((file, key, mtime, len)) = open_file(&path) else {
                    continue;
                };
                let primed = self.primed;
                let state =
                    self.transcripts
                        .entry(path.clone())
                        .or_insert_with(|| TranscriptFile {
                            key,
                            tail: if primed {
                                Tail::from_start()
                            } else {
                                Tail::from_end(len)
                            },
                            mtime,
                            max_step: None,
                            seen: false,
                        });
                if state.key != key {
                    state.key = key;
                    state.tail = Tail::from_start();
                } else if state.mtime != mtime && !state.tail.pending(len) {
                    state.tail = Tail::from_start();
                }
                state.mtime = mtime;
                state.seen = true;
                if state.tail.pending(len) {
                    changed.push((mtime, path, len, file));
                }
            }
        }
        self.transcripts.retain(|path, f| {
            f.seen
                || !matches!(
                    fs::metadata(path),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound
                )
        });
        changed.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let count_tokens = self.primed;
        for (_, path, len, mut file) in changed {
            let Some(state) = self.transcripts.get_mut(&path) else {
                continue;
            };
            let max_step = &mut state.max_step;
            state.tail.read_file(&mut file, len, &mut self.buf, |line| {
                read_transcript_line(line, max_step, count_tokens, usage);
            });
        }
    }
}

fn read_quota(doc: &[u8], usage: &mut Usage) {
    let Some(quota) = json::value(doc, "quota") else {
        return;
    };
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

fn read_transcript_line(
    line: &[u8],
    max_step: &mut Option<i64>,
    count_tokens: bool,
    usage: &mut Usage,
) {
    let Some(step) = json::integer(line, "step_index") else {
        return;
    };
    let is_new = max_step.is_none_or(|prev| step > prev);
    if !is_new {
        return;
    }
    let done = json::string(line, "status").is_none_or(|s| s == b"DONE");
    if !done {
        return;
    }
    *max_step = Some(step);
    if !count_tokens || json::string(line, "type") != Some(b"PLANNER_RESPONSE") {
        return;
    }
    let count = |k| json::integer(line, k).unwrap_or(0).max(0) as u64;
    let input = count("input_tokens") + count("cache_read_tokens") + count("cache_creation_tokens");
    let output = count("output_tokens");
    if input > 0 || output > 0 {
        usage.add_tokens(input, output);
    }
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

    fn planner_line(step: i64, input: u64, cache_read: u64, output: u64) -> String {
        format!(
            r#"{{"step_index":{step},"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-29T13:44:04Z","model":"gemini-4-neon-high","input_tokens":{input},"cache_read_tokens":{cache_read},"output_tokens":{output},"content":"ok"}}"#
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
        let mut t = Tracker::new(
            Some(&fixture("antigravity")),
            Some(&fixture("antigravity-home")),
        );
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
    fn counts_transcript_responses_and_updates_quota() {
        let status_dir = Scratch::copy_of("antigravity");
        let home_dir = Scratch::copy_of("antigravity-home");
        let mut t = Tracker::new(Some(&status_dir.0), Some(&home_dir.0));
        let mut u = Usage::default();
        t.poll(&mut u);

        let existing = home_dir
            .0
            .join("antigravity-cli/brain/37c7776a-fixture")
            .join(TRANSCRIPT_SUFFIX);
        let mut f = fs::OpenOptions::new().append(true).open(&existing).unwrap();
        writeln!(
            f,
            r#"{{"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","content":"tool output with \"type\":\"PLANNER_RESPONSE\" and \"input_tokens\":999"}}"#
        )
        .unwrap();
        writeln!(f, "{}", planner_line(5, 2_000, 10_000, 40)).unwrap();

        let new_conv = home_dir
            .0
            .join("antigravity-cli/brain/new-conv")
            .join(TRANSCRIPT_SUFFIX);
        fs::create_dir_all(new_conv.parent().unwrap()).unwrap();
        fs::write(
            &new_conv,
            format!(
                "{}\n{}\n",
                planner_line(1, 5_000, 0, 60),
                planner_line(1, 5_000, 0, 60)
            ),
        )
        .unwrap();

        fs::write(
            status_dir.0.join("quota.jsonl"),
            r#"{"quota":{"gemini-5h":{"remaining_fraction":0.7,"reset_time":"2026-11-29T18:00:00Z"},"disabled-bucket":{"remaining_fraction":0.1,"disabled":true}}}
"#,
        )
        .unwrap();

        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (17_000, 100));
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
    fn ignores_rewritten_transcript_history_already_seen() {
        let home_dir = Scratch::copy_of("antigravity-home");
        let mut t = Tracker::new(None, Some(&home_dir.0));
        let mut u = Usage::default();
        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (0, 0));

        let path = home_dir
            .0
            .join("antigravity-cli/brain/37c7776a-fixture")
            .join(TRANSCRIPT_SUFFIX);
        fs::write(
            &path,
            format!(
                "{}\n{}\n",
                planner_line(3, 2_218, 9_470, 11),
                planner_line(4, 1_000, 5_000, 25)
            ),
        )
        .unwrap();
        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (6_000, 25));

        let replacement = path.with_extension("tmp");
        fs::write(
            &replacement,
            format!(
                "{}\n{}\n",
                planner_line(4, 1_000, 5_000, 25),
                planner_line(5, 300, 700, 10)
            ),
        )
        .unwrap();
        fs::rename(&replacement, &path).unwrap();
        t.poll(&mut u);
        assert_eq!((u.input_tokens, u.output_tokens), (7_000, 35));
    }

    #[test]
    fn counts_first_usage_when_dirs_appear_after_startup() {
        let base =
            std::env::temp_dir().join(format!("opto-antigravity-late-dirs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let status_dir = base.join("state");
        let home_dir = base.join("gemini");
        let mut t = Tracker::new(Some(&status_dir), Some(&home_dir));
        let mut u = Usage::default();
        t.poll(&mut u);
        assert!(!t.active());

        let transcript = home_dir
            .join("antigravity-cli/brain/c1")
            .join(TRANSCRIPT_SUFFIX);
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, format!("{}\n", planner_line(1, 11_527, 0, 77))).unwrap();

        t.poll(&mut u);
        assert!(t.active());
        assert_eq!((u.input_tokens, u.output_tokens), (11_527, 77));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rotated_quota_log_drains_before_replacement() {
        let status_dir = Scratch::copy_of("antigravity");
        let mut t = Tracker::new(Some(&status_dir.0), None);
        let mut u = Usage::default();
        t.poll(&mut u);

        let active = status_dir.0.join("quota.jsonl");
        let old = status_dir.0.join("quota.old.jsonl");
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&active)
            .unwrap();
        writeln!(
            f,
            r#"{{"quota":{{"gemini-5h":{{"remaining_fraction":0.8,"reset_time":"2026-11-29T18:00:00Z"}}}}}}"#
        )
        .unwrap();
        t.poll(&mut u);

        writeln!(
            f,
            r#"{{"quota":{{"3p-5h":{{"remaining_fraction":0.6,"reset_time":"2026-11-29T18:00:00Z"}}}}}}"#
        )
        .unwrap();
        drop(f);
        fs::rename(&active, &old).unwrap();
        fs::write(
            &active,
            r#"{"quota":{"gemini-5h":{"remaining_fraction":0.7,"reset_time":"2026-11-29T18:00:00Z"}}}
"#,
        )
        .unwrap();

        t.poll(&mut u);
        assert_eq!(
            windows(&u),
            vec![
                ("3p 5h", 40.0),
                ("3p 7d", 0.0),
                ("gemini 5h", 30.0),
                ("gemini 7d", 8.5),
            ]
        );
        assert!(!old.exists());
    }

    #[test]
    fn missing_dirs_are_inactive_and_harmless() {
        let mut t = Tracker::new(
            Some(Path::new("/nonexistent/opto/antigravity")),
            Some(Path::new("/nonexistent/gemini")),
        );
        assert!(!t.active());
        let mut u = Usage::default();
        t.poll(&mut u);
        assert_eq!(u, Usage::default());
    }
}
