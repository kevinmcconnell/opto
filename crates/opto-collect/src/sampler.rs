use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use opto_core::SensorKind;

use crate::agents::Agents;
use crate::discover::{Discovery, Reading, discover};
use crate::parse::{self, CpuTimes, PidStat};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sample {
    pub ts: i64,
    pub dt_ms: i64,
    pub cpu_busy: Option<f64>,
    pub cpu_iowait: Option<f64>,
    pub load1: f64,
    pub mem_used: i64,
    pub mem_total: i64,
    pub swap_used: i64,
    pub net_rx: Option<i64>,
    pub net_tx: Option<i64>,
    pub disk_read: Option<i64>,
    pub disk_write: Option<i64>,
    /// (index into `Discovery::sensors`, value)
    pub sensors: Vec<(usize, f64)>,
}

pub fn cpu_percentages(prev: CpuTimes, cur: CpuTimes) -> Option<(f64, f64)> {
    let total = cur.total.checked_sub(prev.total)?;
    let idle = cur.idle.checked_sub(prev.idle)?;
    let iowait = cur.iowait.checked_sub(prev.iowait)?;
    if total == 0 {
        return None;
    }
    let busy = total.saturating_sub(idle + iowait);
    Some((
        busy as f64 * 100.0 / total as f64,
        iowait as f64 * 100.0 / total as f64,
    ))
}

/// A core that is idle when its clock speed is read reports the minimum speed.
const BUSY_CORE_PERCENT: f64 = 90.0;

/// (busy-weighted mean of the busy cores, fastest) in MHz, from the (kHz, busy percent) of
/// each physical core. A core with no reading has 0 kHz.
pub fn core_frequencies(cores: impl Iterator<Item = (f64, f64)>) -> (Option<f64>, Option<f64>) {
    let (mut weighted, mut busy, mut fastest) = (0.0, 0.0, None::<f64>);
    for (khz, percent) in cores.filter(|c| c.0 > 0.0) {
        if percent >= BUSY_CORE_PERCENT {
            weighted += khz * percent;
            busy += percent;
        }
        fastest = Some(fastest.map_or(khz, |f| f.max(khz)));
    }
    (
        (busy > 0.0).then(|| weighted / busy / 1000.0),
        fastest.map(|f| f / 1000.0),
    )
}

/// Byte counters for a set of named devices, summed into one delta per sample.
#[derive(Debug, Default)]
pub struct PairCounters {
    names: Vec<String>,
    prev: Vec<Option<(u64, u64)>>,
    cur: Vec<Option<(u64, u64)>>,
}

impl PairCounters {
    pub fn set_names(&mut self, names: &[String]) {
        let prev = names
            .iter()
            .map(|n| {
                self.names
                    .iter()
                    .position(|o| o == n)
                    .and_then(|i| self.prev[i])
            })
            .collect();
        self.names = names.to_vec();
        self.prev = prev;
        self.cur = vec![None; names.len()];
    }

    pub fn reset(&mut self) {
        self.prev.fill(None);
    }

    pub fn record(&mut self, name: &[u8], a: u64, b: u64) {
        if let Some(i) = self.names.iter().position(|n| n.as_bytes() == name) {
            self.cur[i] = Some((a, b));
        }
    }

    /// None when no device has a baseline, or when any counter went backwards.
    pub fn finish(&mut self) -> Option<(u64, u64)> {
        let mut total = (0u64, 0u64);
        let mut paired = false;
        let mut reset = false;
        for (p, c) in self.prev.iter().zip(&self.cur) {
            if let (Some(p), Some(c)) = (p, c) {
                match (c.0.checked_sub(p.0), c.1.checked_sub(p.1)) {
                    (Some(da), Some(db)) => {
                        total.0 += da;
                        total.1 += db;
                        paired = true;
                    }
                    _ => reset = true,
                }
            }
        }
        std::mem::swap(&mut self.prev, &mut self.cur);
        self.cur.fill(None);
        (paired && !reset).then_some(total)
    }
}

/// Kernel worker names carry a per-thread id and workqueue suffix; group them as one.
pub fn process_name(comm: &[u8]) -> &[u8] {
    if comm.starts_with(b"kworker/") {
        b"kworker"
    } else {
        comm
    }
}

const TOP_MEM_PROCS: usize = 20;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcSample {
    pub ticks: u64,
    pub rss_bytes: u64,
}

#[derive(Debug, Default)]
pub struct ProcTracker {
    seen: HashMap<(u32, u64), (u64, u32)>,
    generation: u32,
    prev_uptime_ticks: Option<u64>,
    pub totals: HashMap<Box<[u8]>, ProcSample>,
    rss_scratch: Vec<u64>,
    rss_cutoff: u64,
}

impl ProcTracker {
    pub fn begin(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.totals.values_mut().for_each(|v| {
            v.ticks = 0;
            v.rss_bytes = 0;
        });
        self.rss_cutoff = 1;
    }

    pub fn observe(&mut self, pid: u32, stat: &PidStat, page_size: u64) {
        let generation = self.generation;
        let delta = match self.seen.get_mut(&(pid, stat.starttime)) {
            Some(entry) => {
                let d = stat.ticks.saturating_sub(entry.0);
                *entry = (stat.ticks, generation);
                d
            }
            None => {
                self.seen
                    .insert((pid, stat.starttime), (stat.ticks, generation));
                match self.prev_uptime_ticks {
                    Some(prev) if stat.starttime >= prev => stat.ticks,
                    _ => 0,
                }
            }
        };
        let rss_bytes = stat.rss_pages.saturating_mul(page_size);
        if delta == 0 && rss_bytes == 0 {
            return;
        }
        let name = process_name(stat.comm);
        match self.totals.get_mut(name) {
            Some(v) => {
                v.ticks += delta;
                v.rss_bytes = v.rss_bytes.saturating_add(rss_bytes);
            }
            None => {
                self.totals.insert(
                    name.into(),
                    ProcSample {
                        ticks: delta,
                        rss_bytes,
                    },
                );
            }
        }
    }

    pub fn finish(&mut self, uptime_ticks_at_begin: u64) {
        let generation = self.generation;
        self.seen.retain(|_, v| v.1 == generation);
        self.prev_uptime_ticks = Some(uptime_ticks_at_begin);
        self.rss_scratch.clear();
        self.rss_scratch
            .extend(self.totals.values().map(|v| v.rss_bytes).filter(|&r| r > 0));
        self.rss_cutoff = if self.rss_scratch.len() > TOP_MEM_PROCS {
            let (_, &mut kth, _) = self
                .rss_scratch
                .select_nth_unstable_by(TOP_MEM_PROCS - 1, |a, b| b.cmp(a));
            kth.max(1)
        } else {
            1
        };
    }

    pub fn reset(&mut self) {
        self.seen.clear();
        self.prev_uptime_ticks = None;
    }

    pub fn nonzero(&self) -> impl Iterator<Item = (&[u8], ProcSample)> {
        let cutoff = self.rss_cutoff;
        self.totals
            .iter()
            .filter(move |(_, v)| v.ticks > 0 || v.rss_bytes >= cutoff)
            .map(|(k, v)| (&**k, *v))
    }
}

pub struct Sampler {
    root: PathBuf,
    proc_dir: PathBuf,
    stat_path: PathBuf,
    loadavg_path: PathBuf,
    meminfo_path: PathBuf,
    net_dev_path: PathBuf,
    diskstats_path: PathBuf,
    uptime_path: PathBuf,
    buf: Vec<u8>,
    pid_path: String,
    clk_tck: u64,
    page_size: u64,
    cpu_prev: Option<CpuTimes>,
    core_prev: Vec<Option<CpuTimes>>,
    core_busy: Vec<f64>,
    physical_cores: Vec<(f64, f64)>,
    net: PairCounters,
    disk: PairCounters,
    agents: Agents,
    agent_sources: usize,
    tokens_since: Option<i64>,
    interval: Option<i64>,
    fan_last_nonzero: HashMap<(String, String), i64>,
    fan_retention: Option<i64>,
    sensors_changed: bool,
    pub discovery: Discovery,
    pub procs: ProcTracker,
    pub sample: Sample,
}

pub fn read_into(path: &Path, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.clear();
    File::open(path)?.read_to_end(buf)?;
    Ok(())
}

impl Sampler {
    pub fn new(root: &Path, clk_tck: u64, page_size: u64, agents: Agents) -> Self {
        let proc_dir = root.join("proc");
        let mut s = Sampler {
            root: root.to_path_buf(),
            stat_path: proc_dir.join("stat"),
            loadavg_path: proc_dir.join("loadavg"),
            meminfo_path: proc_dir.join("meminfo"),
            net_dev_path: proc_dir.join("net/dev"),
            diskstats_path: proc_dir.join("diskstats"),
            uptime_path: proc_dir.join("uptime"),
            proc_dir,
            buf: Vec::with_capacity(16 * 1024),
            pid_path: String::with_capacity(64),
            clk_tck,
            page_size,
            cpu_prev: None,
            core_prev: Vec::new(),
            core_busy: Vec::new(),
            physical_cores: Vec::new(),
            net: PairCounters::default(),
            disk: PairCounters::default(),
            agents,
            agent_sources: 0,
            tokens_since: None,
            interval: None,
            fan_last_nonzero: HashMap::new(),
            fan_retention: None,
            sensors_changed: false,
            discovery: Discovery::default(),
            procs: ProcTracker::default(),
            sample: Sample::default(),
        };
        s.rediscover();
        s
    }

    pub fn rediscover(&mut self) {
        self.rediscover_at(None);
    }

    pub fn rediscover_at(&mut self, now: Option<i64>) {
        self.discovery = discover(&self.root);
        if let Some(ts) = now {
            for src in &self.discovery.sensors {
                if src.kind == SensorKind::Fan {
                    record_fan_nonzero(&mut self.fan_last_nonzero, &src.chip, &src.label, ts);
                }
            }
            if let Some(retention) = self.fan_retention {
                self.fan_last_nonzero
                    .retain(|_, last| ts.saturating_sub(*last) < retention);
            }
        }
        self.promote_active_fans(now);
        self.discovery.sensors.extend(self.agents.sources());
        self.agent_sources = self.agents.source_count();
        self.sensors_changed = true;
        let freqs = &self.discovery.core_freqs;
        let cpus = freqs.iter().map(|c| c.cpu + 1).max().unwrap_or(0);
        let cores = freqs.iter().map(|c| c.core + 1).max().unwrap_or(0);
        self.core_prev.resize(cpus, None);
        self.core_busy.resize(cpus, 0.0);
        self.physical_cores.resize(cores, (0.0, 0.0));
        self.net.set_names(&self.discovery.net_ifaces);
        self.disk.set_names(&self.discovery.disks);
        self.procs.totals.clear();
    }

    pub fn set_fan_retention(&mut self, secs: i64) {
        self.fan_retention = Some(secs);
    }

    pub fn seed_fans(&mut self, fans: HashMap<(String, String), i64>, now: i64) {
        for (key, ts) in fans {
            self.fan_last_nonzero
                .entry(key)
                .and_modify(|prev| *prev = (*prev).max(ts))
                .or_insert(ts);
        }
        for src in &self.discovery.sensors {
            if src.kind == SensorKind::Fan {
                record_fan_nonzero(&mut self.fan_last_nonzero, &src.chip, &src.label, now);
            }
        }
        self.promote_active_fans(Some(now));
    }

    pub fn sensors_changed(&self) -> bool {
        self.sensors_changed
    }

    pub fn clear_sensors_changed(&mut self) {
        self.sensors_changed = false;
    }

    fn promote_active_fans(&mut self, now: Option<i64>) {
        let mut i = 0;
        while i < self.discovery.dormant_fans.len() {
            let active = {
                let src = &self.discovery.dormant_fans[i];
                match now {
                    Some(ts) => fan_active(
                        &self.fan_last_nonzero,
                        self.fan_retention,
                        &src.chip,
                        &src.label,
                        ts,
                    ),
                    None => self
                        .fan_last_nonzero
                        .contains_key(&(src.chip.clone(), src.label.clone())),
                }
            };
            if active {
                let src = self.discovery.dormant_fans.remove(i);
                self.discovery.sensors.push(src);
                self.sensors_changed = true;
            } else {
                i += 1;
            }
        }
    }

    /// The seconds between samples. Agent tokens read after a longer gap, such as a
    /// suspend, were made within the last of them.
    pub fn set_interval(&mut self, secs: i64) {
        self.interval = Some(secs);
    }

    /// Token rates, as `(ts, sensor index, value)`, for the sample times after `after` up
    /// to `through` that the collector missed while it was stopped.
    pub fn missed_token_samples(
        &mut self,
        after: i64,
        through: i64,
        interval: i64,
    ) -> Vec<(i64, usize, f64)> {
        let sensors: Vec<_> = self
            .discovery
            .sensors
            .iter()
            .enumerate()
            .filter_map(|(i, s)| match s.reading {
                Reading::Tokens { agent, direction } => Some((agent, direction, i)),
                _ => None,
            })
            .collect();
        self.tokens_since = Some(through);
        self.agents
            .missed_samples(after, through, interval)
            .into_iter()
            .filter_map(|m| {
                sensors
                    .iter()
                    .find(|&&(agent, direction, _)| agent == m.agent && direction == m.direction)
                    .map(|&(_, _, i)| (m.ts, i, m.tokens_per_min))
            })
            .collect()
    }

    /// An agent has reported a rate-limit window that has no sensor yet.
    pub fn has_new_sources(&self) -> bool {
        self.agents.source_count() != self.agent_sources
    }

    pub fn reset_baselines(&mut self) {
        self.cpu_prev = None;
        self.core_prev.fill(None);
        self.net.reset();
        self.disk.reset();
        self.procs.reset();
    }

    pub fn take(&mut self, ts: i64, dt_ms: i64) -> io::Result<()> {
        let s = &mut self.sample;
        s.ts = ts;
        s.dt_ms = dt_ms;

        read_into(&self.stat_path, &mut self.buf)?;
        let cpu = parse::parse_cpu_stat(&self.buf);
        let pcts = self
            .cpu_prev
            .zip(cpu)
            .and_then(|(p, c)| cpu_percentages(p, c));
        s.cpu_busy = pcts.map(|p| p.0);
        s.cpu_iowait = pcts.map(|p| p.1);
        self.cpu_prev = cpu;

        self.core_busy.fill(0.0);
        let (core_prev, core_busy) = (&mut self.core_prev, &mut self.core_busy);
        parse::parse_core_stats(&self.buf, |core, cur| {
            if let (Some(prev), Some(busy)) = (core_prev.get_mut(core), core_busy.get_mut(core)) {
                *busy = prev
                    .and_then(|p| cpu_percentages(p, cur))
                    .map_or(0.0, |p| p.0);
                *prev = Some(cur);
            }
        });

        read_into(&self.loadavg_path, &mut self.buf)?;
        s.load1 = parse::parse_loadavg(&self.buf).unwrap_or(0.0);

        read_into(&self.meminfo_path, &mut self.buf)?;
        let mem = parse::parse_meminfo(&self.buf).unwrap_or_default();
        s.mem_total = mem.total as i64;
        s.mem_used = mem.total.saturating_sub(mem.available) as i64;
        s.swap_used = mem.swap_total.saturating_sub(mem.swap_free) as i64;

        read_into(&self.net_dev_path, &mut self.buf)?;
        parse::parse_net_dev(&self.buf, |name, rx, tx| self.net.record(name, rx, tx));
        let net = self.net.finish();
        s.net_rx = net.map(|n| n.0 as i64);
        s.net_tx = net.map(|n| n.1 as i64);

        read_into(&self.diskstats_path, &mut self.buf)?;
        parse::parse_diskstats(&self.buf, |name, r, w| self.disk.record(name, r, w));
        let disk = self.disk.finish();
        s.disk_read = disk.map(|d| d.0 as i64);
        s.disk_write = disk.map(|d| d.1 as i64);

        self.physical_cores.fill((0.0, 0.0));
        for f in &self.discovery.core_freqs {
            if read_into(&f.path, &mut self.buf).is_ok()
                && let Some(khz) = parse::parse_u64(parse::trim(&self.buf))
            {
                let (core_khz, core_busy) = &mut self.physical_cores[f.core];
                *core_khz = core_khz.max(khz as f64);
                *core_busy = core_busy.max(self.core_busy[f.cpu]);
            }
        }
        let (busy_freq, fastest_freq) = core_frequencies(self.physical_cores.iter().copied());

        self.agents.poll();
        let token_ms = self
            .tokens_since
            .filter(|&since| ts > since)
            .map(|since| (ts - since).min(self.interval.unwrap_or(i64::MAX)) * 1000);
        s.sensors.clear();
        for (i, src) in self.discovery.sensors.iter().enumerate() {
            let value = match &src.reading {
                Reading::File { path, scale } => read_into(path, &mut self.buf)
                    .ok()
                    .and_then(|()| parse::parse_i64(parse::trim(&self.buf)))
                    .map(|v| v as f64 * scale),
                Reading::BusyFreq => busy_freq,
                Reading::FastestFreq => fastest_freq,
                Reading::Quota { agent, window } => self.agents.quota(*agent, *window, ts),
                Reading::Tokens { agent, direction } => {
                    token_ms.and_then(|ms| self.agents.tokens(*agent, *direction, ms))
                }
            };
            if let Some(v) = value {
                if src.kind == SensorKind::Fan {
                    if v > 0.0 {
                        record_fan_nonzero(&mut self.fan_last_nonzero, &src.chip, &src.label, ts);
                        s.sensors.push((i, v));
                    } else if v == 0.0
                        && (self.fan_retention.is_none()
                            || fan_active(
                                &self.fan_last_nonzero,
                                self.fan_retention,
                                &src.chip,
                                &src.label,
                                ts,
                            ))
                    {
                        s.sensors.push((i, 0.0));
                    }
                } else {
                    s.sensors.push((i, v));
                }
            }
        }
        let mut i = 0;
        while i < self.discovery.dormant_fans.len() {
            let value = match &self.discovery.dormant_fans[i].reading {
                Reading::File { path, scale } => read_into(path, &mut self.buf)
                    .ok()
                    .and_then(|()| parse::parse_i64(parse::trim(&self.buf)))
                    .map(|v| v as f64 * scale),
                _ => None,
            };
            if let Some(v) = value
                && v > 0.0
            {
                let src = self.discovery.dormant_fans.remove(i);
                record_fan_nonzero(&mut self.fan_last_nonzero, &src.chip, &src.label, ts);
                let idx = self.discovery.sensors.len();
                self.discovery.sensors.push(src);
                s.sensors.push((idx, v));
                self.sensors_changed = true;
            } else {
                i += 1;
            }
        }
        if token_ms.is_some() {
            self.agents.end_sample();
        }
        self.tokens_since = self.tokens_since.max(Some(ts));

        self.sample_procs()
    }

    fn sample_procs(&mut self) -> io::Result<()> {
        read_into(&self.uptime_path, &mut self.buf)?;
        let uptime = parse::parse_uptime_secs(&self.buf).unwrap_or(0.0);
        let uptime_ticks = (uptime * self.clk_tck as f64) as u64;

        self.procs.begin();
        let root_len = {
            self.pid_path.clear();
            self.pid_path.push_str(&self.proc_dir.to_string_lossy());
            self.pid_path.len()
        };
        for entry in fs::read_dir(&self.proc_dir)?.flatten() {
            let name = entry.file_name();
            let Some(pid) = parse::parse_u64(name.as_encoded_bytes()) else {
                continue;
            };
            self.pid_path.truncate(root_len);
            let _ = write!(self.pid_path, "/{pid}/stat");
            if read_into(Path::new(&self.pid_path), &mut self.buf).is_err() {
                continue;
            }
            if let Some(stat) = parse::parse_pid_stat(&self.buf) {
                self.procs.observe(pid as u32, &stat, self.page_size);
            }
        }
        self.procs.finish(uptime_ticks);
        Ok(())
    }
}

fn record_fan_nonzero(fans: &mut HashMap<(String, String), i64>, chip: &str, label: &str, ts: i64) {
    let key = (chip.to_string(), label.to_string());
    fans.entry(key)
        .and_modify(|prev| *prev = (*prev).max(ts))
        .or_insert(ts);
}

fn fan_active(
    fans: &HashMap<(String, String), i64>,
    retention: Option<i64>,
    chip: &str,
    label: &str,
    now: i64,
) -> bool {
    let Some(&last) = fans.get(&(chip.to_string(), label.to_string())) else {
        return false;
    };
    retention.is_none_or(|r| now.saturating_sub(last) < r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(comm: &[u8], ticks: u64, starttime: u64) -> PidStat<'_> {
        stat_rss(comm, ticks, starttime, 0)
    }

    fn stat_rss(comm: &[u8], ticks: u64, starttime: u64, rss_pages: u64) -> PidStat<'_> {
        PidStat {
            comm,
            ticks,
            starttime,
            rss_pages,
        }
    }

    fn totals(t: &ProcTracker) -> Vec<(String, u64)> {
        let mut v: Vec<_> = t
            .nonzero()
            .map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), v.ticks))
            .collect();
        v.sort();
        v
    }

    fn proc_totals(t: &ProcTracker) -> Vec<(String, ProcSample)> {
        let mut v: Vec<_> = t
            .nonzero()
            .map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), v))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    #[test]
    fn cpu_percent() {
        let p = CpuTimes {
            total: 1000,
            idle: 800,
            iowait: 50,
        };
        let c = CpuTimes {
            total: 2000,
            idle: 1600,
            iowait: 100,
        };
        assert_eq!(cpu_percentages(p, c), Some((15.0, 5.0)));
        assert_eq!(cpu_percentages(p, p), None);
        assert_eq!(cpu_percentages(c, p), None);
    }

    #[test]
    fn core_frequencies_weigh_busy_cores() {
        let cores = [
            (5_000_000.0, 100.0),
            (4_000_000.0, 100.0),
            (600_000.0, 89.0),
            (0.0, 100.0),
        ];
        assert_eq!(
            core_frequencies(cores.into_iter()),
            (Some(4500.0), Some(5000.0))
        );
        let idle = [(600_000.0, 0.0), (5_000_000.0, 10.0)];
        assert_eq!(core_frequencies(idle.into_iter()), (None, Some(5000.0)));
        assert_eq!(core_frequencies(std::iter::empty()), (None, None));
    }

    #[test]
    fn counters_sum_and_detect_reset() {
        let mut c = PairCounters::default();
        c.set_names(&["eth0".into(), "wlan0".into()]);
        c.record(b"eth0", 100, 10);
        c.record(b"lo", 999, 999);
        assert_eq!(c.finish(), None);

        c.record(b"eth0", 150, 20);
        c.record(b"wlan0", 5, 5);
        assert_eq!(c.finish(), Some((50, 10)));

        c.record(b"eth0", 10, 25);
        c.record(b"wlan0", 6, 6);
        assert_eq!(c.finish(), None, "counter reset");

        c.record(b"eth0", 20, 30);
        c.record(b"wlan0", 8, 8);
        assert_eq!(c.finish(), Some((12, 7)));
    }

    #[test]
    fn counters_keep_baselines_across_rediscovery() {
        let mut c = PairCounters::default();
        c.set_names(&["eth0".into()]);
        c.record(b"eth0", 100, 100);
        c.finish();
        c.set_names(&["usb0".into(), "eth0".into()]);
        c.record(b"eth0", 200, 300);
        c.record(b"usb0", 1, 1);
        assert_eq!(c.finish(), Some((100, 200)));
    }

    #[test]
    fn counters_reset_after_gap() {
        let mut c = PairCounters::default();
        c.set_names(&["eth0".into()]);
        c.record(b"eth0", 100, 100);
        c.finish();
        c.reset();
        c.record(b"eth0", 200, 200);
        assert_eq!(c.finish(), None);
    }

    #[test]
    fn procs_baseline_then_deltas() {
        let mut t = ProcTracker::default();
        t.begin();
        t.observe(1, &stat(b"firefox", 1000, 50), 4096);
        t.observe(2, &stat(b"firefox", 500, 60), 4096);
        t.finish(10_000);
        assert!(totals(&t).is_empty(), "first sample only records baselines");

        t.begin();
        t.observe(1, &stat(b"firefox", 1100, 50), 4096);
        t.observe(2, &stat(b"firefox", 530, 60), 4096);
        t.finish(10_500);
        assert_eq!(totals(&t), vec![("firefox".into(), 130)]);
    }

    #[test]
    fn procs_started_mid_interval_count_fully() {
        let mut t = ProcTracker::default();
        t.begin();
        t.finish(10_000);
        t.begin();
        t.observe(7, &stat(b"rustc", 300, 10_200), 4096);
        t.observe(8, &stat(b"old", 900, 9_000), 4096);
        t.finish(10_500);
        assert_eq!(totals(&t), vec![("rustc".into(), 300)]);
    }

    #[test]
    fn procs_pid_reuse_is_a_new_process() {
        let mut t = ProcTracker::default();
        t.begin();
        t.observe(42, &stat(b"make", 5000, 100), 4096);
        t.finish(10_000);

        t.begin();
        t.observe(42, &stat(b"sh", 20, 10_100), 4096);
        t.finish(10_500);
        assert_eq!(totals(&t), vec![("sh".into(), 20)]);

        t.begin();
        t.observe(42, &stat(b"sh", 25, 10_100), 4096);
        t.finish(11_000);
        assert_eq!(totals(&t), vec![("sh".into(), 5)]);
        assert_eq!(t.seen.len(), 1, "exited process dropped");
    }

    #[test]
    fn kworkers_are_grouped() {
        let mut t = ProcTracker::default();
        t.begin();
        t.finish(0);
        t.begin();
        t.observe(1, &stat(b"kworker/u129:8-blkcg_punt_bio", 3, 10), 4096);
        t.observe(2, &stat(b"kworker/3:1H-kblockd", 4, 10), 4096);
        t.finish(100);
        assert_eq!(totals(&t), vec![("kworker".into(), 7)]);
    }

    #[test]
    fn procs_reset_after_gap_only_baselines() {
        let mut t = ProcTracker::default();
        t.begin();
        t.observe(1, &stat(b"a", 100, 50), 4096);
        t.finish(10_000);
        t.reset();
        t.begin();
        t.observe(1, &stat(b"a", 900, 50), 4096);
        t.observe(2, &stat(b"b", 900, 20_000), 4096);
        t.finish(30_000);
        assert!(totals(&t).is_empty());
    }

    #[test]
    fn procs_sum_rss_including_idle_and_first_sample() {
        let mut t = ProcTracker::default();
        t.begin();
        t.observe(1, &stat_rss(b"chrome", 1000, 50, 100), 4096);
        t.observe(2, &stat_rss(b"chrome", 500, 60, 250), 4096);
        t.observe(3, &stat_rss(b"kworker/0:0", 10, 1, 0), 4096);
        t.finish(10_000);
        assert_eq!(
            proc_totals(&t),
            vec![(
                "chrome".into(),
                ProcSample {
                    ticks: 0,
                    rss_bytes: 350 * 4096,
                }
            )]
        );
    }

    #[test]
    fn procs_keep_top_memory_plus_cpu_active() {
        let mut t = ProcTracker::default();
        t.begin();
        t.finish(10_000);

        t.begin();
        for i in 1..=(TOP_MEM_PROCS as u64 + 5) {
            let name = format!("idle-{i:02}");
            t.observe(i as u32, &stat_rss(name.as_bytes(), 0, 100, i * 10), 4096);
        }
        t.observe(999, &stat_rss(b"busy-tiny", 50, 10_100, 1), 4096);
        t.finish(10_500);

        let kept = proc_totals(&t);
        assert_eq!(kept.len(), TOP_MEM_PROCS + 1);
        assert!(kept.iter().any(|(n, v)| n == "busy-tiny" && v.ticks == 50));
        assert!(kept.iter().any(|(n, _)| n == "idle-25"));
        assert!(kept.iter().any(|(n, _)| n == "idle-06"));
        assert!(!kept.iter().any(|(n, _)| n == "idle-05"));
    }

    #[test]
    fn tokens_read_after_a_suspend_are_rated_over_one_interval() {
        let dir = std::env::temp_dir().join(format!("opto-sampler-suspend-{}", std::process::id()));
        let day = dir.join("sessions/2026/11/30");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&day).unwrap();
        let log = day.join("rollout-a.jsonl");
        std::fs::write(&log, "").unwrap();
        let agents = Agents::new(
            &crate::agents::AgentDirs {
                codex: Some(dir.clone()),
                ..Default::default()
            },
            None,
        );
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut s = Sampler::new(&fixtures.join("amd"), 100, 4096, agents);
        s.set_interval(5);
        s.take(1000, 0).unwrap();
        s.take(1005, 5000).unwrap();

        std::fs::write(
            &log,
            r#"{"timestamp":"2026-11-30T16:00:00Z","type":"token_usage_record","payload":{"response_id":"r","usage":{"input_tokens":50,"output_tokens":5}}}
"#,
        )
        .unwrap();
        s.take(4605, 3_600_000).unwrap();
        let input = s
            .discovery
            .sensors
            .iter()
            .position(|x| x.chip == "codex" && x.label == "input")
            .unwrap();
        assert!(s.sample.sensors.contains(&(input, 600.0)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sampler_reads_fixture_tree() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let agents = Agents::new(
            &crate::agents::AgentDirs {
                claude: Some(fixtures.join("agents/claude")),
                claude_projects: Some(fixtures.join("agents/claude-projects")),
                codex: Some(fixtures.join("agents/codex")),
            },
            None,
        );
        let mut s = Sampler::new(&fixtures.join("amd"), 100, 4096, agents);
        s.take(1000, 0).unwrap();
        let first = s.sample.clone();
        assert_eq!(
            proc_totals(&s.procs),
            vec![
                (
                    "Web Content) (x".into(),
                    ProcSample {
                        ticks: 0,
                        rss_bytes: 545 * 4096,
                    }
                ),
                (
                    "cat".into(),
                    ProcSample {
                        ticks: 0,
                        rss_bytes: 545 * 4096,
                    }
                ),
            ]
        );
        assert_eq!(first.cpu_busy, None);
        assert_eq!(first.net_rx, None);
        assert_eq!(first.load1, 0.20);
        assert_eq!(first.mem_total, 65456840 * 1024);
        assert_eq!(first.swap_used, 944 * 1024);
        let tctl = s
            .discovery
            .sensors
            .iter()
            .position(|x| x.label == "Tctl")
            .unwrap();
        assert!(first.sensors.contains(&(tctl, 52.125)));
        let freq = |label: &str| {
            s.discovery
                .sensors
                .iter()
                .position(|x| x.label == label)
                .unwrap()
        };
        let (busy, fastest) = (freq("busy cores"), freq("fastest core"));
        assert!(first.sensors.contains(&(fastest, 5585.369)));
        assert!(
            first.sensors.iter().all(|x| x.0 != busy),
            "no busy cores without a cpu delta"
        );
        let agent = |chip: &str, label: &str| {
            s.discovery
                .sensors
                .iter()
                .position(|x| x.chip == chip && x.label == label)
                .unwrap()
        };
        assert!(first.sensors.contains(&(agent("codex", "7d"), 72.0)));
        assert!(first.sensors.contains(&(agent("claude", "5h"), 76.5)));
        assert!(
            first.sensors.iter().all(|x| x.0 != agent("codex", "input")),
            "no token rate without an interval"
        );

        let (codex_input, claude_output) = (agent("codex", "input"), agent("claude", "output"));
        s.take(1005, 5000).unwrap();
        let second = &s.sample;
        assert_eq!(
            second.cpu_busy, None,
            "identical counters give no cpu delta"
        );
        assert_eq!(second.net_rx, Some(0));
        assert_eq!(second.disk_write, Some(0));
        assert!(second.sensors.contains(&(codex_input, 0.0)));
        assert!(second.sensors.contains(&(claude_output, 0.0)));
    }

    fn temp_fan_root(name: &str, rpm: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("opto-fan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proc = root.join("proc");
        std::fs::create_dir_all(proc.join("net")).unwrap();
        std::fs::write(proc.join("stat"), "cpu  1 0 1 10 0 0 0 0 0 0\n").unwrap();
        std::fs::write(proc.join("loadavg"), "0.10 0.10 0.10 1/10 1\n").unwrap();
        std::fs::write(
            proc.join("meminfo"),
            "MemTotal: 1000 kB\nMemAvailable: 500 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
        )
        .unwrap();
        std::fs::write(proc.join("net/dev"), "Inter-|\n face |\n").unwrap();
        std::fs::write(proc.join("diskstats"), "").unwrap();
        std::fs::write(proc.join("uptime"), "100.0 100.0\n").unwrap();

        let hwmon = root.join("sys/class/hwmon/hwmon0");
        std::fs::create_dir_all(&hwmon).unwrap();
        std::fs::write(hwmon.join("name"), "dell_ddv\n").unwrap();
        std::fs::write(hwmon.join("fan1_label"), "CPU Fan\n").unwrap();
        let fan_path = hwmon.join("fan1_input");
        std::fs::write(&fan_path, format!("{rpm}\n")).unwrap();
        (root, fan_path)
    }

    #[test]
    fn dormant_fan_activates_on_nonzero_and_survives_rediscovery_until_expired() {
        let (root, fan_path) = temp_fan_root("lifecycle", "0");
        let mut s = Sampler::new(
            &root,
            100,
            4096,
            Agents::new(&crate::agents::AgentDirs::default(), None),
        );
        s.set_fan_retention(1000);
        s.clear_sensors_changed();

        assert!(s.discovery.sensors.is_empty());
        assert_eq!(s.discovery.dormant_fans.len(), 1);

        s.take(100, 0).unwrap();
        assert!(s.sample.sensors.is_empty());
        assert!(!s.sensors_changed());

        std::fs::write(&fan_path, "3200\n").unwrap();
        s.take(105, 5000).unwrap();
        assert!(s.sensors_changed());
        assert_eq!(s.discovery.sensors.len(), 1);
        assert!(s.discovery.dormant_fans.is_empty());
        assert_eq!(s.sample.sensors, vec![(0, 3200.0)]);
        s.clear_sensors_changed();

        std::fs::write(&fan_path, "0\n").unwrap();
        s.take(110, 5000).unwrap();
        assert_eq!(s.sample.sensors, vec![(0, 0.0)]);

        s.rediscover_at(Some(400));
        assert_eq!(s.discovery.sensors.len(), 1);
        assert!(s.discovery.dormant_fans.is_empty());
        s.take(405, 5000).unwrap();
        assert_eq!(s.sample.sensors, vec![(0, 0.0)]);

        s.take(1105, 5000).unwrap();
        assert!(s.sample.sensors.is_empty());

        s.rediscover_at(Some(1200));
        assert!(s.discovery.sensors.is_empty());
        assert_eq!(s.discovery.dormant_fans.len(), 1);

        std::fs::write(&fan_path, "2800\n").unwrap();
        s.take(1205, 5000).unwrap();
        assert_eq!(s.discovery.sensors.len(), 1);
        assert_eq!(s.sample.sensors, vec![(0, 2800.0)]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn seeded_fan_starts_active_at_zero_rpm() {
        let (root, _) = temp_fan_root("seeded", "0");
        let mut s = Sampler::new(
            &root,
            100,
            4096,
            Agents::new(&crate::agents::AgentDirs::default(), None),
        );
        s.set_fan_retention(1000);
        s.seed_fans(
            HashMap::from([(("dell_ddv".into(), "CPU Fan".into()), 900)]),
            1000,
        );

        assert_eq!(s.discovery.sensors.len(), 1);
        assert!(s.discovery.dormant_fans.is_empty());
        s.take(1005, 0).unwrap();
        assert_eq!(s.sample.sensors, vec![(0, 0.0)]);

        let _ = std::fs::remove_dir_all(&root);
    }
}
