//! Monitoring engine: rolling per-application write windows + threshold detection.
//!
//! Every tick the engine reads each process's cumulative write counter, turns
//! it into a delta against the previous tick and adds the delta to a per-name
//! ("application") history of time buckets. The volume an application wrote
//! during the configured interval is the sum of its buckets inside the window.
//!
//! Keeping the history per name (not per PID) means writes from processes that
//! have already exited still count, so an app that spawns many short-lived
//! writers is caught, and a process that stopped writing ages out of the window.
//! Within each name the biggest writing processes are kept too, to tell what
//! they were and who started them.

use crate::config::Config;
use crate::etw::WriteTrace;
use crate::monitor::{list_processes, sample_processes, ProcEntry, ProcSample};
use crate::procinfo::{Proc, Table};
use anyhow::Result;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Number of buckets the measurement window is split into.
const BUCKETS_PER_WINDOW: u32 = 120;
/// Writing processes kept per application. More only if they all write at once.
const MAX_WRITERS: usize = 50;

/// Per-application (process-name) write stats over the measurement window.
#[derive(Debug, Clone)]
pub struct AppStat {
    pub name: String,
    /// Live processes with this name.
    pub pid_count: usize,
    /// Bytes written during the current window.
    pub volume_bytes: u64,
    /// Average write rate over the window (bytes/sec).
    pub bytes_per_sec: f64,
    /// Write rate since the previous tick (bytes/sec).
    pub current_bps: f64,
    pub exceeded: bool,
    pub whitelisted: bool,
    /// The processes behind it, biggest writer first.
    pub writers: Vec<WriterStat>,
    /// There were more, smaller ones.
    pub more_writers: bool,
}

/// What one process wrote during the current window.
#[derive(Debug, Clone)]
pub struct WriterStat {
    pub proc: Arc<Proc>,
    pub volume_bytes: u64,
}

impl AppStat {
    /// Names of the programs that started this one, the one whose processes
    /// wrote most first.
    pub fn starters(&self) -> Vec<&str> {
        let mut by_name: Vec<(&str, u64)> = Vec::new();
        for w in &self.writers {
            let Some(s) = w.proc.starter() else { continue };
            match by_name.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(&s.name)) {
                Some((_, bytes)) => *bytes += w.volume_bytes,
                None => by_name.push((&s.name, w.volume_bytes)),
            }
        }
        by_name.sort_by_key(|&(_, bytes)| std::cmp::Reverse(bytes));
        by_name.into_iter().map(|(n, _)| n).collect()
    }
}

/// Result of one monitoring tick.
#[derive(Debug, Clone)]
pub struct TickResult {
    /// Apps with writes inside the window, sorted by volume desc.
    pub apps: Vec<AppStat>,
    /// Apps that breached the threshold (not whitelisted, past cooldown).
    pub breaches: Vec<AppStat>,
    pub total_processes: usize,
    /// Length of the window actually covered so far (shorter than the
    /// configured interval right after start).
    pub window: Duration,
    /// Write rate of all readable processes since the previous tick (bytes/sec).
    pub total_bps: f64,
}

/// Last observed counter of one process.
struct ProcState {
    name: String,
    write_bytes: Option<u64>,
}

/// Bytes written, in buckets of (bucket start, bytes).
#[derive(Default)]
struct Buckets(VecDeque<(Instant, u64)>);

impl Buckets {
    fn add(&mut self, now: Instant, bucket_len: Duration, delta: u64) {
        match self.0.back_mut() {
            Some((start, bytes)) if now.duration_since(*start) < bucket_len => {
                *bytes = bytes.saturating_add(delta);
            }
            _ => self.0.push_back((now, delta)),
        }
    }

    /// Drop what was written before `cutoff`; false if nothing is left.
    fn expire(&mut self, cutoff: Option<Instant>) -> bool {
        while self.0.front().is_some_and(|(t, _)| cutoff.is_some_and(|c| *t < c)) {
            self.0.pop_front();
        }
        !self.0.is_empty()
    }

    fn sum(&self) -> u64 {
        self.0.iter().fold(0, |a, (_, b)| a.saturating_add(*b))
    }
}

/// The processes that wrote under one application name.
#[derive(Default)]
struct Writers {
    list: Vec<Writer>,
    dropped: bool,
}

struct Writer {
    proc: Arc<Proc>,
    buckets: Buckets,
    last: Instant,
}

impl Writers {
    fn add(&mut self, now: Instant, bucket_len: Duration, proc: &Arc<Proc>, delta: u64) {
        let i = self.list.iter().position(|w| Arc::ptr_eq(&w.proc, proc)).unwrap_or_else(|| {
            self.list.push(Writer { proc: proc.clone(), buckets: Buckets::default(), last: now });
            self.list.len() - 1
        });
        self.list[i].last = now;
        self.list[i].buckets.add(now, bucket_len, delta);
    }

    /// Forget the smallest writers over the maximum, except those writing now.
    fn trim(&mut self, now: Instant) {
        while self.list.len() > MAX_WRITERS {
            let idle = self.list.iter().enumerate().filter(|(_, w)| w.last != now);
            let Some((i, _)) = idle.min_by_key(|(_, w)| w.buckets.sum()) else { return };
            self.list.swap_remove(i);
            self.dropped = true;
        }
    }

    fn stats(&self) -> Vec<WriterStat> {
        let mut out: Vec<WriterStat> = self
            .list
            .iter()
            .map(|w| WriterStat { proc: w.proc.clone(), volume_bytes: w.buckets.sum() })
            .collect();
        out.sort_by_key(|w| std::cmp::Reverse(w.volume_bytes));
        out
    }
}

pub struct Engine {
    config: Config,
    started: Instant,
    /// pid -> last observed state, for every process in the previous snapshot.
    procs: HashMap<u32, ProcState>,
    /// Who the processes are, while the counters are in use (the trace has
    /// its own table).
    table: Table,
    /// app name -> bytes written.
    history: HashMap<String, Buckets>,
    /// app name -> processes that wrote them.
    writers: HashMap<String, Writers>,
    /// app name -> last alert instant (cooldown).
    last_alert: HashMap<String, Instant>,
    /// Time of the previous tick (None before the first).
    last_tick: Option<Instant>,
    primed: bool,
    /// Alerts are paused: report no breaches and start no cooldowns.
    paused: bool,
}

impl Engine {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            started: Instant::now(),
            procs: HashMap::new(),
            table: Table::default(),
            history: HashMap::new(),
            writers: HashMap::new(),
            last_alert: HashMap::new(),
            last_tick: None,
            primed: false,
            paused: false,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn update_config(&mut self, config: Config) {
        self.config = config;
    }

    /// Pause or resume alerts. An app still over the limit on resuming is
    /// reported right away, unless its last real alert is within the cooldown.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// Take one sample and evaluate thresholds.
    pub fn tick(&mut self) -> Result<TickResult> {
        let list = list_processes()?;
        let samples = sample_processes(&list);
        self.table.sync(&list);
        Ok(self.process(Instant::now(), &samples))
    }

    /// Like `tick`, with the writes a trace counted since the last call.
    pub fn tick_trace(&mut self, trace: &WriteTrace) -> Result<TickResult> {
        let list = list_processes()?;
        let writes = trace.drain();
        // Counter baselines go stale while tracing: start afresh on return.
        self.procs.clear();
        self.table = Table::default();
        self.primed = false;
        Ok(self.process_writes(Instant::now(), &writes, &list))
    }

    /// Feed the writes counted per process up to `now`, and who is running.
    fn process_writes(&mut self, now: Instant, writes: &[(Arc<Proc>, u64)], list: &[ProcEntry]) -> TickResult {
        let mut live: HashMap<String, usize> = HashMap::new();
        for e in list {
            *live.entry(e.name.clone()).or_default() += 1;
        }
        let mut deltas: HashMap<String, u64> = HashMap::new();
        for (proc, bytes) in writes {
            *deltas.entry(proc.id.name.clone()).or_default() += bytes;
        }
        self.account(now, deltas, writes, live, list.len())
    }

    /// Feed one snapshot taken at `now` (split out from `tick` for testing).
    pub fn process(&mut self, now: Instant, samples: &[ProcSample]) -> TickResult {
        // 1. Per-PID deltas, summed per name.
        let mut deltas: HashMap<String, u64> = HashMap::new();
        let mut writes = Vec::new();
        let mut live: HashMap<String, usize> = HashMap::new();
        let mut next_procs = HashMap::with_capacity(samples.len());
        for s in samples {
            *live.entry(s.name.clone()).or_default() += 1;
            let Some(now_bytes) = s.write_bytes else {
                // Unreadable: remember the PID so a later successful read is
                // treated as a new baseline, not as one huge burst.
                next_procs.insert(s.pid, ProcState { name: s.name.clone(), write_bytes: None });
                continue;
            };
            let delta = match self.procs.get(&s.pid) {
                // Same process as last tick: counter growth since then.
                Some(ProcState { name, write_bytes: Some(prev) })
                    if *name == s.name && now_bytes >= *prev =>
                {
                    now_bytes - prev
                }
                // Same PID, but a different process (PID reuse) or a counter we
                // could not read before: start a new baseline, count nothing.
                Some(_) => 0,
                // A PID that was not there last tick started since then, so
                // everything it has written happened inside this sample period.
                // On the very first tick we cannot know, so it is the baseline.
                None if self.primed => now_bytes,
                None => 0,
            };
            if delta > 0 {
                *deltas.entry(s.name.clone()).or_default() += delta;
                if let Some(p) = self.table.get(s.pid) {
                    self.table.want_details(&p);
                    writes.push((p, delta));
                }
            }
            next_procs.insert(
                s.pid,
                ProcState {
                    name: s.name.clone(),
                    write_bytes: s.write_bytes,
                },
            );
        }
        self.procs = next_procs;
        self.primed = true;
        self.account(now, deltas, &writes, live, samples.len())
    }

    /// Add per-app write deltas taken at `now` and evaluate thresholds.
    fn account(
        &mut self,
        now: Instant,
        deltas: HashMap<String, u64>,
        writes: &[(Arc<Proc>, u64)],
        live: HashMap<String, usize>,
        total_processes: usize,
    ) -> TickResult {
        let interval = Duration::from_secs(self.config.interval_secs());
        let bucket_len = (interval / BUCKETS_PER_WINDOW)
            .max(Duration::from_secs(self.config.sample_secs()));

        let tick_secs = self
            .last_tick
            .replace(now)
            .map(|t| now.duration_since(t).as_secs_f64())
            .filter(|s| *s > 0.0);
        let rate = |bytes: u64| tick_secs.map_or(0.0, |s| bytes as f64 / s);
        let total_bps = rate(deltas.values().sum());

        // 2. Add deltas into time buckets.
        for (name, &delta) in &deltas {
            self.history.entry(name.clone()).or_default().add(now, bucket_len, delta);
        }
        for (proc, delta) in writes.iter().filter(|(_, d)| *d > 0) {
            self.writers.entry(proc.id.name.clone()).or_default().add(now, bucket_len, proc, *delta);
        }

        // 3. Drop buckets that left the window, and apps with nothing left.
        let cutoff = now.checked_sub(interval);
        self.history.retain(|_, b| b.expire(cutoff));
        let history = &self.history;
        self.writers.retain(|name, w| {
            w.list.retain_mut(|w| w.buckets.expire(cutoff));
            w.trim(now);
            history.contains_key(name)
        });

        // 4. Per-app stats.
        let window = now.duration_since(self.started).min(interval);
        let window_secs = window.as_secs_f64().max(1.0);
        let threshold = self.config.threshold_bytes();
        let mut apps: Vec<AppStat> = self
            .history
            .iter()
            .map(|(name, buckets)| {
                let volume = buckets.sum();
                let writers = self.writers.get(name);
                let whitelisted = self.config.is_whitelisted(name);
                AppStat {
                    name: name.clone(),
                    pid_count: live.get(name.as_str()).copied().unwrap_or(0),
                    volume_bytes: volume,
                    bytes_per_sec: volume as f64 / window_secs,
                    current_bps: rate(deltas.get(name.as_str()).copied().unwrap_or(0)),
                    exceeded: self.config.alert.enabled
                        && !whitelisted
                        && threshold > 0
                        && volume >= threshold,
                    whitelisted,
                    writers: writers.map(Writers::stats).unwrap_or_default(),
                    more_writers: writers.is_some_and(|w| w.dropped),
                }
            })
            .filter(|a| a.volume_bytes > 0)
            .collect();
        apps.sort_by(|a, b| b.volume_bytes.cmp(&a.volume_bytes).then(a.name.cmp(&b.name)));

        // 5. Breaches, respecting the cooldown.
        let cooldown = Duration::from_secs(self.config.cooldown_secs());
        let mut breaches = Vec::new();
        for app in apps.iter().filter(|a| a.exceeded && !self.paused) {
            let cooled_down = self
                .last_alert
                .get(&app.name)
                .is_none_or(|&t| now.duration_since(t) >= cooldown);
            if cooled_down {
                self.last_alert.insert(app.name.clone(), now);
                breaches.push(app.clone());
            }
        }

        TickResult {
            apps,
            breaches,
            total_processes,
            window,
            total_bps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GIB;

    fn cfg(amount_gib: f64, interval_minutes: u64) -> Config {
        let mut c = Config::default();
        c.alert.amount_gib = amount_gib;
        c.alert.interval_minutes = interval_minutes;
        c.alert.cooldown_minutes = 15;
        c
    }

    fn p(pid: u32, name: &str, write_bytes: u64) -> ProcSample {
        ProcSample {
            pid,
            name: name.into(),
            write_bytes: Some(write_bytes),
        }
    }

    #[test]
    fn first_tick_is_baseline() {
        let mut e = Engine::new(cfg(1.0, 60));
        let r = e.process(Instant::now(), &[p(1, "a.exe", 100 * GIB)]);
        assert!(r.apps.is_empty());
        assert!(r.breaches.is_empty());
    }

    #[test]
    fn breach_then_cooldown_then_ages_out() {
        let mut e = Engine::new(cfg(1.0, 60));
        let t0 = Instant::now();
        e.process(t0, &[p(1, "a.exe", 0)]);
        let r = e.process(t0 + Duration::from_secs(2), &[p(1, "a.exe", 2 * GIB)]);
        assert_eq!(r.breaches.len(), 1);
        assert_eq!(r.apps[0].volume_bytes, 2 * GIB);

        // Still over threshold, but inside the cooldown: no new alert.
        let r = e.process(t0 + Duration::from_secs(60), &[p(1, "a.exe", 2 * GIB)]);
        assert!(r.breaches.is_empty());
        assert!(r.apps[0].exceeded);

        // The process stopped writing: once the window has passed, the volume
        // is gone and no further alerts fire.
        let r = e.process(t0 + Duration::from_secs(61 * 60), &[p(1, "a.exe", 2 * GIB)]);
        assert!(r.apps.is_empty());
        assert!(r.breaches.is_empty());
    }

    #[test]
    fn short_lived_processes_accumulate() {
        let mut e = Engine::new(cfg(1.0, 60));
        let t0 = Instant::now();
        e.process(t0, &[]);
        // Three processes of the same app, each writing 400 MiB and exiting.
        let mut total = None;
        for i in 0..3u32 {
            let t = t0 + Duration::from_secs(2 + i as u64 * 4);
            e.process(t, &[p(10 + i, "cc.exe", 400 * 1024 * 1024)]);
            total = Some(e.process(t + Duration::from_secs(2), &[]));
        }
        let r = total.unwrap();
        assert_eq!(r.apps[0].volume_bytes, 1200 * 1024 * 1024);
        assert!(r.apps[0].exceeded);
    }

    #[test]
    fn pid_reuse_does_not_count_old_counter() {
        let mut e = Engine::new(cfg(1.0, 60));
        let t0 = Instant::now();
        e.process(t0, &[p(5, "a.exe", 10 * GIB)]);
        let r = e.process(t0 + Duration::from_secs(2), &[p(5, "b.exe", 5 * GIB)]);
        assert!(r.apps.is_empty());
    }

    #[test]
    fn unreadable_then_readable_is_baseline() {
        let mut e = Engine::new(cfg(1.0, 60));
        let t0 = Instant::now();
        e.process(t0, &[]);
        let mut hidden = p(7, "sys.exe", 0);
        hidden.write_bytes = None;
        e.process(t0 + Duration::from_secs(2), &[hidden]);
        let r = e.process(t0 + Duration::from_secs(4), &[p(7, "sys.exe", 90 * GIB)]);
        assert!(r.apps.is_empty());
    }

    #[test]
    fn current_rate_is_per_tick() {
        let mut e = Engine::new(cfg(100.0, 60));
        let t0 = Instant::now();
        e.process(t0, &[p(1, "a.exe", 0)]);
        let r = e.process(t0 + Duration::from_secs(2), &[p(1, "a.exe", 200)]);
        assert_eq!(r.apps[0].current_bps, 100.0);
        assert_eq!(r.total_bps, 100.0);
        let r = e.process(t0 + Duration::from_secs(4), &[p(1, "a.exe", 200)]);
        assert_eq!(r.apps[0].current_bps, 0.0);
        assert_eq!(r.apps[0].volume_bytes, 200);
    }

    #[test]
    fn pausing_does_not_start_the_cooldown() {
        let mut e = Engine::new(cfg(1.0, 60));
        let t0 = Instant::now();
        e.process(t0, &[p(1, "a.exe", 0)]);
        e.set_paused(true);
        let r = e.process(t0 + Duration::from_secs(2), &[p(1, "a.exe", 5 * GIB)]);
        assert!(r.breaches.is_empty());
        assert!(r.apps[0].exceeded);
        e.set_paused(false);
        let r = e.process(t0 + Duration::from_secs(4), &[p(1, "a.exe", 5 * GIB)]);
        assert_eq!(r.breaches.len(), 1);
        let r = e.process(t0 + Duration::from_secs(6), &[p(1, "a.exe", 5 * GIB)]);
        assert!(r.breaches.is_empty());
    }

    #[test]
    fn writers_are_kept_after_their_exit() {
        let mut e = Engine::new(cfg(1.0, 60));
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let a = Proc::for_test(1, "setup.exe", &["a.exe", "explorer.exe"]);
        let b = Proc::for_test(2, "setup.exe", &["b.exe"]);
        e.process_writes(at(0), &[(a.clone(), 100), (b.clone(), 10)], &[]);
        let r = e.process_writes(at(1800), &[(b, 40)], &[]);
        let app = &r.apps[0];
        assert_eq!((app.volume_bytes, app.pid_count), (150, 0));
        assert_eq!(app.writers.iter().map(|w| w.volume_bytes).collect::<Vec<_>>(), [100, 50]);
        assert_eq!(app.starters(), ["a.exe", "b.exe"]);
        assert!(!app.more_writers);
        // The first writes leave the window, and `a` with them.
        let r = e.process_writes(at(3700), &[], &[]);
        assert_eq!(r.apps[0].writers.len(), 1);
        assert_eq!(r.apps[0].writers[0].volume_bytes, 40);
        assert_eq!(r.apps[0].starters(), ["b.exe"]);
        assert!(e.process_writes(at(9000), &[], &[]).apps.is_empty());
        assert!(e.writers.is_empty());
    }

    #[test]
    fn only_the_biggest_writers_are_kept() {
        let mut e = Engine::new(cfg(1.0, 60));
        let t0 = Instant::now();
        let n = 3 * MAX_WRITERS as u64;
        let mut last = None;
        for i in 0..n {
            // The biggest comes first.
            let p = Proc::for_test(i as u32, "cc.exe", &["make.exe"]);
            last = Some(e.process_writes(t0 + Duration::from_secs(i), &[(p, 1000 - i)], &[]));
        }
        let app = last.unwrap().apps.remove(0);
        assert_eq!(app.writers.len(), MAX_WRITERS);
        assert_eq!(app.writers[0].volume_bytes, 1000);
        assert_eq!(app.volume_bytes, (0..n).map(|i| 1000 - i).sum::<u64>());
        assert!(app.more_writers);
    }

    #[test]
    fn whitelist_suppresses() {
        let mut c = cfg(1.0, 60);
        c.whitelist = vec!["A.exe".into()];
        let mut e = Engine::new(c);
        let t0 = Instant::now();
        e.process(t0, &[p(1, "a.exe", 0)]);
        let r = e.process(t0 + Duration::from_secs(2), &[p(1, "a.exe", 5 * GIB)]);
        assert!(r.breaches.is_empty());
        assert!(r.apps[0].whitelisted);
    }
}
