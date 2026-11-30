//! Claude Code writes each session's transcript to `projects/<project>/<session>.jsonl`
//! under its config directory, and its subagents' to `<session>/subagents/*.jsonl` beside
//! it. Every assistant message carries the usage of the API response it came from; a
//! response with several content blocks repeats it on one line per block.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::tail::Tail;
use super::{Counting, Usage, json, modified, time};

const RECENT_RESPONSES: usize = 16;
const IN_USE: Duration = Duration::from_secs(600);
const INPUT_KEYS: [&[u8]; 3] = [
    b"input_tokens",
    b"cache_creation_input_tokens",
    b"cache_read_input_tokens",
];

pub struct Tracker {
    projects: PathBuf,
    files: HashMap<PathBuf, FileState>,
    buf: Vec<u8>,
    startup: Counting,
    primed: bool,
}

struct FileState {
    tail: Tail,
    recent: VecDeque<Box<[u8]>>,
    seen: bool,
}

impl Tracker {
    pub fn new(projects: &Path, stopped_at: Option<i64>) -> Self {
        Tracker {
            projects: projects.to_path_buf(),
            files: HashMap::new(),
            buf: Vec::new(),
            startup: Counting::startup(stopped_at),
            primed: false,
        }
    }

    pub fn active(&self) -> bool {
        self.projects.is_dir()
    }

    pub fn describe(&self) -> String {
        format!("{}/*/*.jsonl", self.projects.display())
    }

    pub fn poll(&mut self, usage: &mut Usage) {
        for f in self.files.values_mut() {
            f.seen = false;
        }
        let counting = if self.primed {
            Counting::Live
        } else {
            self.startup
        };
        let now = SystemTime::now();
        let mut changed = Vec::new();
        for path in transcripts(&self.projects) {
            let Some((mtime, len)) = modified(&path) else {
                continue;
            };
            let state = self.files.entry(path.clone()).or_insert_with(|| {
                let in_use = now.duration_since(mtime).is_ok_and(|age| age < IN_USE);
                FileState {
                    tail: counting.first_tail(
                        mtime,
                        if in_use {
                            Tail::from_end(len)
                        } else {
                            Tail::at_end(len)
                        },
                    ),
                    recent: VecDeque::with_capacity(RECENT_RESPONSES),
                    seen: false,
                }
            });
            state.seen = true;
            if state.tail.pending(len) {
                changed.push((mtime, path, len));
            }
        }
        self.files.retain(|path, f| f.seen || path.exists());
        changed.sort();
        for (_, path, len) in changed {
            let Some(state) = self.files.get_mut(&path) else {
                continue;
            };
            let recent = &mut state.recent;
            state.tail.read_through(&path, len, &mut self.buf, |line| {
                process_line(line, usage, recent, counting)
            });
        }
        self.primed = true;
    }
}

fn transcripts(projects: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for project in entries(projects) {
        for path in entries(&project) {
            if is_jsonl(&path) {
                out.push(path);
            } else {
                out.extend(
                    entries(&path.join("subagents"))
                        .into_iter()
                        .filter(|p| is_jsonl(p)),
                );
            }
        }
    }
    out
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten().map(|e| e.path()).collect()
}

fn is_jsonl(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "jsonl")
}

fn process_line(
    line: &[u8],
    usage: &mut Usage,
    recent: &mut VecDeque<Box<[u8]>>,
    counting: Counting,
) {
    let (mut kind, mut message, mut timestamp) = (None, None, None);
    json::object_entries(line, |key, value| match key {
        b"type" => kind = Some(value),
        b"message" => message = Some(value),
        b"timestamp" => timestamp = Some(value),
        _ => {}
    });
    if kind != Some(b"\"assistant\"") {
        return;
    }
    let Some(message) = message else { return };
    let (mut id, mut tokens) = (None, None);
    json::object_entries(message, |key, value| match key {
        b"id" => id = Some(value),
        b"usage" => tokens = Some(value),
        _ => {}
    });
    let (Some(id), Some((input, output))) = (id, tokens.and_then(counts)) else {
        return;
    };
    if recent.iter().any(|r| **r == *id) {
        return;
    }
    if recent.len() == RECENT_RESPONSES {
        recent.pop_front();
    }
    recent.push_back(id.into());
    let at = || {
        timestamp
            .and_then(|t| t.strip_prefix(b"\"")?.strip_suffix(b"\""))
            .and_then(time::parse_rfc3339_ceil)
    };
    counting.count(usage, at, input, output);
}

/// Input and output tokens of a `usage` object, or `None` when it reports neither.
fn counts(tokens: &[u8]) -> Option<(u64, u64)> {
    let (mut input, mut output) = (None, None);
    json::object_entries(tokens, |key, value| {
        let Some(n) = std::str::from_utf8(value)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        else {
            return;
        };
        if INPUT_KEYS.contains(&key) {
            *input.get_or_insert(0) += n;
        } else if key == b"output_tokens" {
            output = Some(n);
        }
    });
    (input.is_some() || output.is_some()).then(|| (input.unwrap_or(0), output.unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::super::Response;
    use super::super::tests::{Scratch, fixture};
    use super::*;
    use std::io::Write;

    fn tokens(u: &Usage) -> (u64, u64) {
        (u.input_tokens, u.output_tokens)
    }

    fn append(path: &Path, line: &str) {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        writeln!(f, "{line}").unwrap();
    }

    fn assistant(id: &str, input: u64, output: u64) -> String {
        format!(
            r#"{{"isSidechain":false,"message":{{"id":"{id}","type":"message","role":"assistant","content":[],"usage":{{"input_tokens":{input},"cache_read_input_tokens":100,"output_tokens":{output}}}}},"type":"assistant"}}"#
        )
    }

    #[test]
    fn startup_counts_nothing_already_written() {
        let mut t = Tracker::new(&fixture("claude-projects"), None);
        assert!(t.active());
        let mut u = Usage::default();
        t.poll(&mut u);
        t.poll(&mut u);
        assert_eq!(tokens(&u), (0, 0));
    }

    #[test]
    fn counts_each_response_once_with_its_cache_tokens() {
        let scratch = Scratch::copy_of("claude-projects");
        let mut t = Tracker::new(&scratch.0, None);
        let mut u = Usage::default();
        t.poll(&mut u);

        let session = scratch.0.join("-home-u-proj/s1.jsonl");
        append(&session, &assistant("msg_c", 5, 20));
        append(&session, &assistant("msg_c", 5, 20));
        append(
            &session,
            r#"{"type":"user","message":{"role":"user","content":"more"}}"#,
        );
        t.poll(&mut u);
        assert_eq!(
            tokens(&u),
            (105, 20),
            "repeated lines of one response count once"
        );

        append(
            &scratch.0.join("-home-u-proj/s1/subagents/agent-x.jsonl"),
            &assistant("msg_d", 1, 2),
        );
        t.poll(&mut u);
        assert_eq!(tokens(&u), (206, 22), "subagents count too");
    }

    #[test]
    fn a_new_transcript_is_read_from_its_start() {
        let scratch = Scratch::copy_of("claude-projects");
        let mut t = Tracker::new(&scratch.0, None);
        let mut u = Usage::default();
        t.poll(&mut u);

        let project = scratch.0.join("-home-u-other");
        fs::create_dir_all(project.join("s2/subagents")).unwrap();
        fs::copy(
            scratch.0.join("-home-u-proj/s1.jsonl"),
            project.join("s2.jsonl"),
        )
        .unwrap();
        fs::copy(
            scratch.0.join("-home-u-proj/s1/subagents/agent-x.jsonl"),
            project.join("s2/subagents/agent-y.jsonl"),
        )
        .unwrap();
        t.poll(&mut u);
        assert_eq!(
            tokens(&u),
            (1302 + 10, 40 + 5),
            "only the message's own usage counts, not keys in its content"
        );
    }

    #[test]
    fn a_response_already_begun_at_startup_does_not_count_again() {
        let scratch = Scratch::copy_of("claude-projects");
        let session = scratch.0.join("-home-u-proj/s1.jsonl");
        append(&session, &assistant("msg_e", 7, 3));
        let mut t = Tracker::new(&scratch.0, None);
        let mut u = Usage::default();
        t.poll(&mut u);

        append(&session, &assistant("msg_e", 7, 3));
        append(&session, &assistant("msg_f", 1, 1));
        t.poll(&mut u);
        assert_eq!(tokens(&u), (101, 1));
    }

    #[test]
    fn a_block_without_usage_does_not_hide_a_later_one() {
        let mut recent = VecDeque::new();
        let mut u = Usage::default();
        let no_usage = r#"{"message":{"id":"msg_g","usage":null},"type":"assistant"}"#;
        process_line(no_usage.as_bytes(), &mut u, &mut recent, Counting::Live);
        process_line(
            assistant("msg_g", 4, 2).as_bytes(),
            &mut u,
            &mut recent,
            Counting::Live,
        );
        assert_eq!(tokens(&u), (104, 2));
    }

    #[test]
    fn startup_keeps_the_responses_made_after_the_collector_stopped() {
        let scratch = Scratch::copy_of("claude-projects");
        let session = scratch.0.join("-home-u-proj/s1.jsonl");
        let at = |id: &str, time: &str, input| {
            assistant(id, input, 1).replacen('{', &format!(r#"{{"timestamp":"{time}","#), 1)
        };
        append(&session, &at("msg_h", "2026-11-30T16:00:00.000Z", 1));
        append(&session, &at("msg_i", "2026-11-30T16:00:07.500Z", 2));
        append(&session, &at("msg_i", "2026-11-30T16:00:07.500Z", 2));
        let mut t = Tracker::new(&scratch.0, Some(1_796_054_405));
        let mut u = Usage::default();
        t.poll(&mut u);
        assert_eq!(
            u.missed,
            vec![Response {
                at: 1_796_054_408,
                input: 102,
                output: 1
            }]
        );
        assert_eq!(tokens(&u), (0, 0));

        append(&session, &at("msg_i", "2026-11-30T16:00:07.500Z", 2));
        append(&session, &at("msg_j", "2026-11-30T16:01:00.000Z", 3));
        t.poll(&mut u);
        assert_eq!(tokens(&u), (103, 1), "later responses count live, once");
        assert_eq!(u.missed.len(), 1);
    }

    #[test]
    fn missing_dir_is_inactive_and_harmless() {
        let mut t = Tracker::new(Path::new("/nonexistent/claude/projects"), None);
        assert!(!t.active());
        let mut u = Usage::default();
        t.poll(&mut u);
        assert_eq!(u, Usage::default());
    }
}
