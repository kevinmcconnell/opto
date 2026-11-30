//! Usage reported by AI coding agents: rate-limit windows and tokens per response.
//!
//! Codex writes a quota snapshot and a token record to its session log on every API
//! response, and Claude Code and Antigravity CLI write the tokens of each response to
//! their transcripts. Their quota reaches only a status line command, which opto ships as
//! scripts that drop the JSON into a state directory. All are tailed here.

mod antigravity;
mod claude;
mod claude_transcripts;
mod codex;
mod json;
mod tail;
mod time;

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use opto_core::SensorKind;
use tail::Tail;

use crate::discover::{Reading, SensorSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    Antigravity,
}

impl Agent {
    const ALL: [Agent; 3] = [Agent::Claude, Agent::Codex, Agent::Antigravity];

    pub fn as_str(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Antigravity => "antigravity",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Input,
    Output,
}

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::Input => "input",
            Direction::Output => "output",
        }
    }
}

/// The latest report for one rate-limit window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quota {
    pub used_percent: f64,
    pub resets_at: Option<i64>,
}

/// What one agent has reported: its windows in the order first seen, the tokens of the
/// responses observed since the last sample, and the responses made while the collector
/// was stopped.
#[derive(Debug, Default, PartialEq)]
pub struct Usage {
    pub windows: Vec<(String, Quota)>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub missed: Vec<Response>,
}

/// An agent's token rate at a sample time the collector missed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MissedSample {
    pub ts: i64,
    pub agent: Agent,
    pub direction: Direction,
    pub tokens_per_min: f64,
}

/// The tokens of one response, and when it was made, in Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Response {
    pub at: i64,
    pub input: u64,
    pub output: u64,
}

/// How a reader counts the responses it reads: not at all, only those made after the
/// collector stopped at the given time, or all of them, as they arrive.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Counting {
    Nothing,
    After(i64),
    Live,
}

impl Counting {
    fn startup(stopped_at: Option<i64>) -> Self {
        stopped_at.map_or(Counting::Nothing, Counting::After)
    }

    /// Where to start a file first seen now: at its start once live, or when it changed
    /// after the collector stopped, and at `otherwise` before that.
    fn first_tail(self, mtime: SystemTime, otherwise: Tail) -> Tail {
        match self {
            Counting::Live => Tail::from_start(),
            Counting::After(stopped_at) if unix_secs(mtime) > stopped_at => Tail::from_start(),
            _ => otherwise,
        }
    }

    fn count(self, usage: &mut Usage, at: impl FnOnce() -> Option<i64>, input: u64, output: u64) {
        match self {
            Counting::Nothing => {}
            Counting::Live => usage.add_tokens(input, output),
            Counting::After(stopped_at) => {
                if let Some(at) = at().filter(|&at| at > stopped_at) {
                    usage.missed.push(Response { at, input, output });
                }
            }
        }
    }
}

fn unix_secs(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Usage {
    fn set_quota(&mut self, label: &str, quota: Quota) {
        match self.windows.iter_mut().find(|w| w.0 == label) {
            Some(w) => w.1 = quota,
            None => self.windows.push((label.to_string(), quota)),
        }
    }

    fn add_tokens(&mut self, input: u64, output: u64) {
        self.input_tokens += input;
        self.output_tokens += output;
    }
}

/// Where each agent leaves its data; `None` disables that agent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentDirs {
    pub claude: Option<PathBuf>,
    pub claude_projects: Option<PathBuf>,
    pub codex: Option<PathBuf>,
    pub antigravity: Option<PathBuf>,
    pub antigravity_home: Option<PathBuf>,
}

impl AgentDirs {
    pub fn from_env() -> Self {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let env_dir = |var: &str| {
            std::env::var_os(var)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let state_home = env_dir("XDG_STATE_HOME").unwrap_or_else(|| home.join(".local/state"));
        AgentDirs {
            claude: Some(state_home.join("opto/claude")),
            claude_projects: Some(
                env_dir("CLAUDE_CONFIG_DIR")
                    .unwrap_or_else(|| home.join(".claude"))
                    .join("projects"),
            ),
            codex: Some(env_dir("CODEX_HOME").unwrap_or_else(|| home.join(".codex"))),
            antigravity: Some(state_home.join("opto/antigravity")),
            antigravity_home: Some(home.join(".gemini")),
        }
    }
}

pub struct Agents {
    claude: Option<claude::Tracker>,
    claude_transcripts: Option<claude_transcripts::Tracker>,
    codex: Option<codex::Tracker>,
    antigravity: Option<antigravity::Tracker>,
    usage: [Usage; 3],
}

impl Agents {
    /// Trackers for the agents in `dirs`. Responses made after `stopped_at`, when the
    /// collector last took a sample, are kept for `missed_samples`.
    pub fn new(dirs: &AgentDirs, stopped_at: Option<i64>) -> Self {
        let antigravity =
            (dirs.antigravity.is_some() || dirs.antigravity_home.is_some()).then(|| {
                antigravity::Tracker::new(
                    dirs.antigravity.as_deref(),
                    dirs.antigravity_home.as_deref(),
                    stopped_at,
                )
            });
        let mut agents = Agents {
            claude: dirs.claude.as_deref().map(claude::Tracker::new),
            claude_transcripts: dirs
                .claude_projects
                .as_deref()
                .map(|d| claude_transcripts::Tracker::new(d, stopped_at)),
            codex: dirs
                .codex
                .as_deref()
                .map(|d| codex::Tracker::new(d, stopped_at)),
            antigravity,
            usage: Default::default(),
        };
        agents.poll();
        agents.end_sample();
        agents
    }

    fn present(&self, agent: Agent) -> bool {
        match agent {
            Agent::Claude => {
                self.claude.as_ref().is_some_and(|t| t.active())
                    || self.claude_transcripts.as_ref().is_some_and(|t| t.active())
            }
            Agent::Codex => self.codex.as_ref().is_some_and(|t| t.active()),
            Agent::Antigravity => self.antigravity.as_ref().is_some_and(|t| t.active()),
        }
    }

    pub fn usage(&self, agent: Agent) -> &Usage {
        &self.usage[agent as usize]
    }

    pub fn describe(&self, agent: Agent, kind: SensorKind) -> Option<String> {
        match agent {
            Agent::Claude => {
                let found: Vec<String> = [
                    self.claude.as_ref().map(|t| t.describe()),
                    self.claude_transcripts.as_ref().map(|t| t.describe()),
                ]
                .into_iter()
                .flatten()
                .collect();
                (!found.is_empty()).then(|| found.join(" and "))
            }
            Agent::Codex => self.codex.as_ref().map(|t| t.describe()),
            Agent::Antigravity => self.antigravity.as_ref().map(|t| t.describe(kind)),
        }
    }

    /// Quota sensors for every window seen so far, then token rates, per present agent.
    pub fn sources(&self) -> Vec<SensorSource> {
        let mut out = Vec::new();
        for agent in Agent::ALL.into_iter().filter(|a| self.present(*a)) {
            let source = |kind, label: &str, reading| SensorSource {
                kind,
                chip: agent.as_str().into(),
                label: label.into(),
                reading,
            };
            for (window, (label, _)) in self.usage(agent).windows.iter().enumerate() {
                out.push(source(
                    SensorKind::Quota,
                    label,
                    Reading::Quota { agent, window },
                ));
            }
            for direction in [Direction::Input, Direction::Output] {
                out.push(source(
                    SensorKind::Tokens,
                    direction.as_str(),
                    Reading::Tokens { agent, direction },
                ));
            }
        }
        out
    }

    /// How many sensors `sources` would return; it grows when an agent reports a new window.
    pub fn source_count(&self) -> usize {
        Agent::ALL
            .into_iter()
            .filter(|a| self.present(*a))
            .map(|a| self.usage(a).windows.len() + 2)
            .sum()
    }

    /// Reads whatever the agents have written since the last poll.
    pub fn poll(&mut self) {
        if let Some(t) = &mut self.claude {
            t.poll(&mut self.usage[Agent::Claude as usize]);
        }
        if let Some(t) = &mut self.claude_transcripts {
            t.poll(&mut self.usage[Agent::Claude as usize]);
        }
        if let Some(t) = &mut self.codex {
            t.poll(&mut self.usage[Agent::Codex as usize]);
        }
        if let Some(t) = &mut self.antigravity {
            t.poll(&mut self.usage[Agent::Antigravity as usize]);
        }
    }

    /// Percent of a window still available, or all of it once the window has reset.
    pub fn quota(&self, agent: Agent, window: usize, now: i64) -> Option<f64> {
        let (_, q) = self.usage(agent).windows.get(window)?;
        Some(match q.resets_at {
            Some(reset) if reset <= now => 100.0,
            _ => (100.0 - q.used_percent).max(0.0),
        })
    }

    /// Tokens per minute over the interval that ended with this sample.
    pub fn tokens(&self, agent: Agent, direction: Direction, dt_ms: i64) -> Option<f64> {
        if dt_ms <= 0 {
            return None;
        }
        let u = self.usage(agent);
        let n = match direction {
            Direction::Input => u.input_tokens,
            Direction::Output => u.output_tokens,
        };
        Some(n as f64 * 60_000.0 / dt_ms as f64)
    }

    /// Token rates for every sample time after `after` up to `through`, `interval`
    /// seconds apart, from the responses made while the collector was stopped. Each
    /// response counts toward the first sample at or after it was made, as it would have
    /// live, and toward the last one if it was made later still.
    pub fn missed_samples(&mut self, after: i64, through: i64, interval: i64) -> Vec<MissedSample> {
        let first = (after.div_euclid(interval) + 1) * interval;
        let ticks = ((through - first).div_euclid(interval) + 1).max(0) as usize;
        let mut out = Vec::new();
        let present: Vec<Agent> = Agent::ALL
            .into_iter()
            .filter(|a| self.present(*a))
            .collect();
        for agent in present {
            let usage = &mut self.usage[agent as usize];
            let mut tokens = vec![(0, 0); ticks];
            for r in std::mem::take(&mut usage.missed) {
                let tick = (r.at - first + interval - 1).div_euclid(interval).max(0) as usize;
                if let Some(t) = tokens.get_mut(tick.min(ticks.saturating_sub(1))) {
                    *t = (t.0 + r.input, t.1 + r.output);
                }
            }
            for (i, (input, output)) in tokens.into_iter().enumerate() {
                let ts = first + i as i64 * interval;
                for (direction, n) in [(Direction::Input, input), (Direction::Output, output)] {
                    out.push(MissedSample {
                        ts,
                        agent,
                        direction,
                        tokens_per_min: n as f64 * 60.0 / interval as f64,
                    });
                }
            }
        }
        out
    }

    pub fn end_sample(&mut self) {
        for u in &mut self.usage {
            u.input_tokens = 0;
            u.output_tokens = 0;
        }
    }
}

fn modified(path: &Path) -> Option<(SystemTime, u64)> {
    let md = std::fs::metadata(path).ok()?;
    Some((md.modified().ok()?, md.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    pub fn fixture(agent: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/agents")
            .join(agent)
    }

    /// A writable copy of a fixture tree, removed on drop.
    pub struct Scratch(pub PathBuf);

    impl Scratch {
        pub fn copy_of(agent: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "opto-agents-{}-{}-{}",
                agent,
                std::process::id(),
                std::thread::current()
                    .name()
                    .unwrap_or("t")
                    .replace("::", "-")
            ));
            let _ = fs::remove_dir_all(&dir);
            copy_tree(&fixture(agent), &dir);
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn copy_tree(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for e in fs::read_dir(from).unwrap().flatten() {
            let target = to.join(e.file_name());
            if e.path().is_dir() {
                copy_tree(&e.path(), &target);
            } else {
                fs::copy(e.path(), target).unwrap();
            }
        }
    }

    fn labels(sources: &[SensorSource]) -> Vec<(SensorKind, String, String)> {
        sources
            .iter()
            .map(|s| (s.kind, s.chip.clone(), s.label.clone()))
            .collect()
    }

    #[test]
    fn fixture_agents_report_quota_and_no_startup_tokens() {
        let agents = Agents::new(
            &AgentDirs {
                claude: Some(fixture("claude")),
                claude_projects: Some(fixture("claude-projects")),
                codex: Some(fixture("codex")),
                antigravity: Some(fixture("antigravity")),
                antigravity_home: Some(fixture("antigravity-home")),
            },
            None,
        );
        let q = |agent, w| agents.quota(agent, w, 0).unwrap();
        assert_eq!(q(Agent::Codex, 0), 90.0);
        assert_eq!(q(Agent::Codex, 1), 72.0);
        assert_eq!(q(Agent::Claude, 0), 76.5);
        assert_eq!(q(Agent::Claude, 1), 58.8);
        assert_eq!(q(Agent::Antigravity, 0), 100.0);
        assert_eq!(q(Agent::Antigravity, 2), 82.5);
        assert!((q(Agent::Antigravity, 3) - 91.5).abs() < 1e-9);
        assert_eq!(
            agents.quota(Agent::Antigravity, 2, 1_795_975_200),
            Some(100.0),
        );
        assert_eq!(
            agents.quota(Agent::Codex, 0, 1_790_887_470),
            Some(100.0),
            "a window is whole again once it has reset"
        );
        assert_eq!(
            agents.tokens(Agent::Codex, Direction::Input, 5000),
            Some(0.0)
        );
        assert_eq!(agents.tokens(Agent::Codex, Direction::Input, 0), None);

        let s = |k, c: &str, l: &str| (k, c.to_string(), l.to_string());
        assert_eq!(
            labels(&agents.sources()),
            vec![
                s(SensorKind::Quota, "claude", "5h"),
                s(SensorKind::Quota, "claude", "7d"),
                s(SensorKind::Tokens, "claude", "input"),
                s(SensorKind::Tokens, "claude", "output"),
                s(SensorKind::Quota, "codex", "5h"),
                s(SensorKind::Quota, "codex", "7d"),
                s(SensorKind::Tokens, "codex", "input"),
                s(SensorKind::Tokens, "codex", "output"),
                s(SensorKind::Quota, "antigravity", "3p 5h"),
                s(SensorKind::Quota, "antigravity", "3p 7d"),
                s(SensorKind::Quota, "antigravity", "gemini 5h"),
                s(SensorKind::Quota, "antigravity", "gemini 7d"),
                s(SensorKind::Tokens, "antigravity", "input"),
                s(SensorKind::Tokens, "antigravity", "output"),
            ]
        );
    }

    #[test]
    fn a_new_window_changes_the_source_count() {
        let scratch = Scratch::copy_of("codex");
        let mut agents = Agents::new(
            &AgentDirs {
                claude: None,
                claude_projects: None,
                codex: Some(scratch.0.clone()),
                antigravity: None,
                antigravity_home: None,
            },
            None,
        );
        assert_eq!(agents.source_count(), 4);
        assert_eq!(agents.sources().len(), 4);
        let day = scratch.0.join("sessions/2026/10/01");
        fs::write(
            day.join("rollout-extra.jsonl"),
            r#"{"timestamp":"t","ordinal":0,"type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"primary":{"used_percent":1.0,"window_minutes":1440,"resets_at":9}}}}
"#,
        )
        .unwrap();
        agents.poll();
        assert_eq!(agents.source_count(), 5);
        assert_eq!(agents.sources()[2].label, "1d");
    }

    #[test]
    fn missed_responses_fill_every_missed_sample() {
        let scratch = Scratch::copy_of("codex");
        let mut agents = Agents::new(
            &AgentDirs {
                codex: Some(scratch.0.clone()),
                ..Default::default()
            },
            None,
        );
        let missed = &mut agents.usage[Agent::Codex as usize].missed;
        for (at, input) in [(101, 10), (105, 20), (106, 40), (999, 80)] {
            missed.push(Response {
                at,
                input,
                output: 1,
            });
        }
        let inputs: Vec<(i64, f64)> = agents
            .missed_samples(100, 115, 5)
            .into_iter()
            .filter(|m| m.agent == Agent::Codex && m.direction == Direction::Input)
            .map(|m| (m.ts, m.tokens_per_min))
            .collect();
        assert_eq!(
            inputs,
            vec![(105, 360.0), (110, 480.0), (115, 960.0)],
            "each response counts toward the sample after it, a late one toward the last"
        );
        assert!(agents.usage(Agent::Codex).missed.is_empty());
    }

    #[test]
    fn missing_dirs_give_no_sources() {
        let agents = Agents::new(
            &AgentDirs {
                claude: Some("/nonexistent/claude".into()),
                claude_projects: Some("/nonexistent/claude/projects".into()),
                codex: None,
                antigravity: Some("/nonexistent/antigravity".into()),
                antigravity_home: Some("/nonexistent/gemini".into()),
            },
            None,
        );
        assert!(agents.sources().is_empty());
        assert!(
            Agents::new(&AgentDirs::default(), None)
                .sources()
                .is_empty()
        );
    }
}
