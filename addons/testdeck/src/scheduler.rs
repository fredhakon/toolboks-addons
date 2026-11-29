//! Pure queue and admission logic. No IO and no clock: callers pass the time (`Secs` on their own monotonic
//! clock) and the machine load in, so every admission rule stays deterministic. A job starts when its cores fit in
//! the free cores and its RAM fits above the reserve; `Scheduler::capacity` answers every "what is free" question.
use crate::config::Config;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

pub type Ticket = u64;
pub type Secs = f64;

/// A queued ticket that is not re-polled for this long is dropped (the client is gone).
pub const QUEUE_POLL_TIMEOUT: Secs = 30.0;
/// A head that waited this long is granted the fewest workers although other programs keep the CPU busy; with
/// nothing running, whatever the load.
pub const STARVATION_SECS: Secs = 120.0;
/// A job reserves its granted workers' cores until it has run this long (counted again from the "run" phase, and
/// without limit while it waits for a lane), then what it is measured to use.
pub const CORE_RESERVE_SECS: Secs = 20.0;
/// A job's expected RAM that it does not use yet stays reserved this long.
pub const RAM_PROMISE_SECS: Secs = 60.0;
/// Safety cap on jobs running at once, whatever is free.
pub const MAX_RUNNING: u32 = 12;
/// Cores a running job reserves at least, also while it does next to nothing.
const MIN_JOB_CORES: f32 = 0.5;
/// `jt.sh` never starts jest with more workers than this unless the client says otherwise (`max_workers`).
const CLIENT_WORKER_CAP: u32 = 8;
/// A running ticket whose Windows pid is dead is released once its heartbeats are this late (clients beat every
/// 5 s, so two beats may be lost or slow).
pub const DEAD_PID_GRACE_SECS: Secs = 12.0;
/// "Later" on the gate ask holds the gate this long.
pub const GATE_SNOOZE_SECS: Secs = 1800.0;
/// How long a cancelled ticket still answers "cancelled" to a re-poll.
const CANCEL_MEMORY_SECS: Secs = 120.0;

/// Whether `now_min` (local minutes after midnight) lies in the window `start`..`end` ("HH:MM"), which may cross
/// midnight. An unparsable or empty (start == end) window counts as open, so a typo never parks gates forever.
pub fn in_window(now_min: u32, start: &str, end: &str) -> bool {
    let parse = |s: &str| {
        let (h, m) = s.trim().split_once(':')?;
        let (h, m) = (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    };
    match (parse(start), parse(end)) {
        (Some(s), Some(e)) if s < e => (s..e).contains(&now_min),
        (Some(s), Some(e)) if s > e => now_min >= s || now_min < e,
        _ => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Jest,
    Build,
    Tsc,
    Lint,
    Gate,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub kind: Kind,
    pub cwd: String,
    pub command: String,
    pub requester: String,
    pub priority: i32,
    pub log_glob: Option<String>,
    /// MSYS pid of the holding shell; written to the mirrored slot dir for the `kill -0` check of old scripts.
    pub shell_pid: Option<u32>,
    /// Windows pid used for liveness, priority and kill.
    pub win_pid: Option<u32>,
    /// The client can rerun its command, so the RAM guard may stop it and ask it to requeue (docs/PHASE2.md).
    #[serde(default)]
    pub requeue_ok: bool,
    /// This request replaces a ticket that was stopped for low RAM; it goes to the queue head.
    #[serde(default)]
    pub requeue_of: Option<Ticket>,
    /// Test files the run names; it gets no more workers than that.
    #[serde(default)]
    pub suites: Option<u32>,
    /// The client's own worker cap.
    #[serde(default)]
    pub max_workers: Option<u32>,
    /// Short name of the work; history averages durations by it.
    #[serde(default)]
    pub label: Option<String>,
    /// The run uses a real-database lane.
    #[serde(default)]
    pub rdb: bool,
    /// When the process under `win_pid` started, read by the broker when the pid was named; None = unreadable.
    #[serde(skip)]
    pub pid_start: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Queued {
    pub ticket: Ticket,
    pub req: Request,
    pub seq: u64,
    pub enqueued_at: Secs,
    pub last_poll: Secs,
    /// Why it has not started, in plain words (set by `admit`).
    pub why: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Running {
    pub ticket: Ticket,
    pub req: Request,
    pub workers: u32,
    pub granted_at: Secs,
    pub last_heartbeat: Secs,
    /// The job was limited to BELOW_NORMAL priority (user mode).
    pub below_normal: bool,
    /// Almost no CPU use and no log output for `stall_minutes` (set by the guard each tick).
    pub stalled: bool,
    /// CPU cores the job object is limited to (bit n = core n); 0 = no limit.
    pub cpu_mask: u64,
    /// Smoothed cores in use, from the job object (set by the tick); None until measured.
    pub used_cores: Option<f32>,
    /// RAM of the job's processes at the last tick.
    pub ram_gb: f32,
    /// What the client last reported at `/started`: "lane-wait", "lane-start", "run".
    pub phase: Option<String>,
    /// The database lane it reported.
    pub lane: Option<String>,
    /// When the phase last changed to "run": the cores are reserved afresh from then.
    pub run_since: Option<Secs>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndReason {
    Released,
    Stale,
    Killed,
    /// Stopped by the RAM guard; the client reruns it with `requeue_of`.
    Requeued,
}

#[derive(Clone, Debug)]
pub struct Finished {
    pub run: Running,
    pub ended_at: Secs,
    pub exit_code: Option<i32>,
    pub reason: EndReason,
}

/// What admission needs to know about the machine right now.
#[derive(Clone, Copy, Debug, Default)]
pub struct Env {
    pub now: Secs,
    pub cpu_avg: f32,
    pub ram_free_gb: f32,
    pub user_mode: bool,
    /// Slot dirs held by scripts that do not know the broker.
    pub foreign_busy: u32,
    /// Ended jobs that lost their heartbeat and still have processes: they count as running jobs.
    pub stale_jobs: u32,
    /// Night window on and now outside it: queued gates are skipped.
    pub gates_held: bool,
    /// User mode with `gate_ask_in_user_mode`: a gate that could start waits for Allow.
    pub gate_ask: bool,
    /// Logical CPU cores of this PC.
    pub cores: u32,
}

/// What is free right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Capacity {
    /// Cores kept for the owner.
    pub cores_owner: u32,
    /// All cores but those.
    pub cores_usable: u32,
    /// Cores the Testdeck jobs reserve.
    pub cores_jobs: f32,
    /// Cores other programs keep busy.
    pub cores_other: f32,
    pub cores_free: f32,
    /// RAM reserved for young jobs that they do not use yet.
    pub ram_promised_gb: f32,
    /// Free RAM above the reserve and the promises; negative when short.
    pub ram_free_gb: f32,
    /// Jobs that count towards `MAX_RUNNING`.
    pub jobs: u32,
    /// Whole cores a new test run could get now; 0 below the 2 it needs to start, or when the queue is closed to
    /// it whatever its size. (A run of a single test file needs only 1.)
    pub free_cores: u32,
}

/// Cores kept free for the owner (more in user mode), never so many that fewer than 2 are left.
pub fn owner_cores(cfg: &Config, user_mode: bool, cores: u32) -> u32 {
    let keep = if user_mode {
        cfg.cores_reserved.max(cfg.cores_reserved_user)
    } else {
        cfg.cores_reserved
    };
    keep.min(cores.saturating_sub(2))
}

/// Type checks and builds need a flat amount of RAM; the other kinds need it per worker.
fn flat_ram(kind: Kind) -> bool {
    matches!(kind, Kind::Tsc | Kind::Build)
}

/// The most workers a request can use.
fn worker_cap(cfg: &Config, req: &Request) -> u32 {
    if req.kind == Kind::Tsc {
        return 1;
    }
    let suites = req.suites.filter(|_| req.kind == Kind::Jest);
    cfg.max_workers_per_job
        .min(req.max_workers.unwrap_or(CLIENT_WORKER_CAP))
        .min(suites.unwrap_or(u32::MAX))
        .max(1)
}

fn reserved_cores(r: &Running, now: Secs) -> f32 {
    let used = r.used_cores.unwrap_or(0.0).max(MIN_JOB_CORES);
    let young = now - r.run_since.unwrap_or(r.granted_at) < CORE_RESERVE_SECS;
    if young || r.phase.as_deref() == Some("lane-wait") {
        used.max(r.workers as f32)
    } else {
        used
    }
}

fn promised_ram(cfg: &Config, r: &Running, now: Secs) -> f32 {
    if now - r.granted_at >= RAM_PROMISE_SECS {
        return 0.0;
    }
    let need = if flat_ram(r.req.kind) {
        cfg.ram_flat_gb
    } else {
        r.workers as f32 * cfg.ram_per_worker_gb
    };
    (need - r.ram_gb).max(0.0)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Poll {
    Granted { workers: u32 },
    Waiting { position: usize, why: String },
    Cancelled { reason: String },
    Unknown,
}

#[derive(Debug, Default)]
pub struct Scheduler {
    /// In grant order; index 0 is the head.
    pub queue: Vec<Queued>,
    pub running: Vec<Running>,
    pub paused: bool,
    next_ticket: Ticket,
    next_seq: u64,
    cancelled: HashMap<Ticket, (String, Secs)>,
    /// Tickets stopped for low RAM; their heartbeat answers "requeue" for a while.
    requeued: HashMap<Ticket, Secs>,
    /// Gates pushed back with "Later", until the given time.
    pub gate_snooze: HashMap<Ticket, Secs>,
    /// Gates the user allowed through the gate ask.
    pub gate_allowed: HashSet<Ticket>,
    /// The gate that could start and waits for Allow / Later (set by `admit`).
    pub gate_asking: Option<Ticket>,
}

impl Scheduler {
    pub fn new() -> Self {
        Self {
            next_ticket: 1,
            ..Self::default()
        }
    }

    fn rank(gate_first: bool, q: &Queued) -> (bool, i32, Reverse<u64>) {
        (
            gate_first && q.req.kind == Kind::Gate,
            q.req.priority,
            Reverse(q.seq),
        )
    }

    /// Inserts before the first entry that ranks lower, so manual reorders of the others stay as they are.
    fn insert(&mut self, q: Queued, gate_first: bool) {
        let r = Self::rank(gate_first, &q);
        let i = self
            .queue
            .iter()
            .position(|e| r > Self::rank(gate_first, e))
            .unwrap_or(self.queue.len());
        self.queue.insert(i, q);
    }

    pub fn enqueue(&mut self, req: Request, now: Secs, gate_first: bool) -> Ticket {
        let ticket = self.next_ticket.max(1);
        self.next_ticket = ticket + 1;
        let seq = self.next_seq;
        self.next_seq += 1;
        let q = Queued {
            ticket,
            req,
            seq,
            enqueued_at: now,
            last_poll: now,
            why: String::new(),
        };
        if q.req.requeue_of.is_some() {
            self.queue.insert(0, q);
        } else {
            self.insert(q, gate_first);
        }
        ticket
    }

    fn index(&self, t: Ticket) -> Option<usize> {
        self.queue.iter().position(|q| q.ticket == t)
    }

    /// 1-based queue position.
    pub fn position(&self, t: Ticket) -> Option<usize> {
        self.index(t).map(|i| i + 1)
    }

    /// Answers a client poll; a poll keeps a queued ticket alive.
    pub fn poll(&mut self, t: Ticket, now: Secs) -> Poll {
        if let Some(r) = self.running.iter().find(|r| r.ticket == t) {
            return Poll::Granted { workers: r.workers };
        }
        if let Some(i) = self.index(t) {
            self.queue[i].last_poll = now;
            return Poll::Waiting {
                position: i + 1,
                why: self.queue[i].why.clone(),
            };
        }
        match self.cancelled.get(&t) {
            Some((reason, _)) => Poll::Cancelled {
                reason: reason.clone(),
            },
            None => Poll::Unknown,
        }
    }

    /// What is free right now. Cores: all but the owner's, minus what the jobs reserve, minus what other programs
    /// keep busy (the machine's average minus the measured jobs). RAM: free, minus the reserve and the promises.
    pub fn capacity(&self, cfg: &Config, env: &Env) -> Capacity {
        let cores_owner = owner_cores(cfg, env.user_mode, env.cores);
        let cores_usable = env.cores - cores_owner;
        let reserved: f32 = self
            .running
            .iter()
            .map(|r| reserved_cores(r, env.now))
            .sum();
        let cores_jobs = reserved + env.stale_jobs as f32 * MIN_JOB_CORES;
        let measured: f32 = self.running.iter().filter_map(|r| r.used_cores).sum();
        let busy = env.cpu_avg / 100.0 * env.cores as f32;
        let cores_other = (busy - measured).max(0.0);
        let cores_free = (cores_usable as f32 - cores_jobs - cores_other).max(0.0);
        let ram_promised_gb: f32 = self
            .running
            .iter()
            .map(|r| promised_ram(cfg, r, env.now))
            .sum();
        let ram_free_gb = env.ram_free_gb - cfg.ram_free_min_gb - ram_promised_gb;
        let jobs = (self.running.len() as u32)
            .saturating_add(env.stale_jobs)
            .saturating_add(env.foreign_busy);
        let closed = self.paused
            || self.gate_runs_alone(cfg)
            || jobs >= MAX_RUNNING
            || env.cpu_avg >= cfg.cpu_threshold
            || ram_free_gb < 2.0 * cfg.ram_per_worker_gb;
        Capacity {
            cores_owner,
            cores_usable,
            cores_jobs,
            cores_other,
            cores_free,
            ram_promised_gb,
            ram_free_gb,
            jobs,
            free_cores: if closed || cores_free < 2.0 {
                0
            } else {
                cores_free as u32
            },
        }
    }

    fn gate_runs_alone(&self, cfg: &Config) -> bool {
        cfg.gate_exclusive && self.running.iter().any(|r| r.req.kind == Kind::Gate)
    }

    /// The workers `q` would start with now, or why it cannot start.
    fn fit(&self, cfg: &Config, env: &Env, q: &Queued) -> Result<u32, String> {
        let free = self.capacity(cfg, env);
        if self.gate_runs_alone(cfg) {
            return Err("Waits for the gate to finish.".into());
        }
        if env.foreign_busy >= crate::mirror::FOREIGN_EXCL_WEIGHT {
            return Err("An old script holds the whole PC.".into());
        }
        let kind = q.req.kind;
        let cap = worker_cap(cfg, &q.req);
        let per_worker = cfg.ram_per_worker_gb.max(0.1);
        let ram_workers = if flat_ram(kind) {
            cap
        } else {
            (free.ram_free_gb / per_worker).max(0.0) as u32
        };
        if cfg.gate_exclusive && kind == Kind::Gate {
            // The gate ignores load: it only waits for the PC to drain.
            let busy = self.running.len() as u32 + env.foreign_busy;
            if busy > 0 {
                return Err(format!("Waits for the whole PC: {busy} job(s) still run."));
            }
            // It is no jest run, so no per-job cap applies: `gate.sh` divides the usable cores among its lanes.
            let by_ram = (free.ram_free_gb / per_worker).max(0.0) as u32;
            return Ok(free.cores_usable.min(by_ram).max(1));
        }
        if free.jobs >= MAX_RUNNING {
            return Err(format!(
                "{} jobs run already; {MAX_RUNNING} is the most at once.",
                free.jobs
            ));
        }
        let min = cap.min(2);
        let ram_need = if flat_ram(kind) {
            cfg.ram_flat_gb
        } else {
            min as f32 * per_worker
        };
        let ram_fits = free.ram_free_gb >= ram_need;
        let cpu_ok = env.cpu_avg < cfg.cpu_threshold;
        if ram_fits && cpu_ok && free.cores_free >= min as f32 {
            return Ok(cap.min(free.cores_free as u32).min(ram_workers).max(1));
        }
        // Starvation: other programs cannot hold the queue for ever. With jobs running, their own reservations and
        // the RAM rule still count, and one such grant is made per `STARVATION_SECS`.
        let starving = env.now - q.enqueued_at >= STARVATION_SECS
            && (self.running.is_empty()
                || (ram_fits
                    && free.cores_jobs + min as f32 <= free.cores_usable as f32
                    && self
                        .running
                        .iter()
                        .all(|r| env.now - r.granted_at >= STARVATION_SECS)));
        if starving {
            return Ok(min);
        }
        Err(if !ram_fits {
            format!(
                "Needs {ram_need:.1} GB of RAM above the {:.1} GB reserve; {:.1} GB is free for it.",
                cfg.ram_free_min_gb,
                free.ram_free_gb.max(0.0)
            )
        } else if !cpu_ok {
            format!(
                "CPU is at {:.0} %; new jobs wait from {:.0} %.",
                env.cpu_avg, cfg.cpu_threshold
            )
        } else {
            format!("Needs {min} free cores; {:.1} are free.", free.cores_free)
        })
    }

    /// Grants from the head of the queue while the next job fits; returns (ticket, workers) per grant and leaves
    /// every job still queued with the reason it waits.
    pub fn admit(&mut self, cfg: &Config, env: &Env) -> Vec<(Ticket, u32)> {
        let mut grants = Vec::new();
        self.gate_asking = None;
        let mut blocked = None;
        // Held gates (outside the night window, or snoozed with Later) neither sit at the head nor block others.
        while let Some(i) = (!self.paused)
            .then(|| self.queue.iter().position(|q| !self.gate_held(q, env)))
            .flatten()
        {
            let head = &self.queue[i];
            let workers = match self.fit(cfg, env, head) {
                Ok(workers) => workers,
                Err(why) => {
                    blocked = Some((head.ticket, why));
                    break;
                }
            };
            if self.must_ask(head, env) {
                self.gate_asking = Some(head.ticket);
                break;
            }
            let q = self.queue.remove(i);
            grants.push((q.ticket, workers));
            self.running.push(Running {
                ticket: q.ticket,
                req: q.req,
                workers,
                granted_at: env.now,
                last_heartbeat: env.now,
                below_normal: false,
                stalled: false,
                cpu_mask: 0,
                used_cores: None,
                ram_gb: 0.0,
                phase: None,
                lane: None,
                run_since: None,
            });
        }
        self.explain(cfg, env, blocked);
        grants
    }

    /// Writes the wait reason of every queued job; `blocked` is the head that does not fit and why.
    fn explain(&mut self, cfg: &Config, env: &Env, blocked: Option<(Ticket, String)>) {
        let mut ahead = 0;
        let whys: Vec<String> = self
            .queue
            .iter()
            .map(|q| {
                let held = self.gate_held(q, env);
                let why = if self.paused {
                    "The queue is paused.".to_string()
                } else if held && env.gates_held {
                    format!("Waits for the night window ({}).", cfg.night_start)
                } else if held {
                    "Held by Later.".to_string()
                } else if self.gate_asking == Some(q.ticket) {
                    "Waits for Allow: you are using the PC.".to_string()
                } else {
                    match &blocked {
                        Some((t, why)) if *t == q.ticket => why.clone(),
                        _ => format!("Waits behind {ahead} job(s) ahead in the queue."),
                    }
                };
                ahead += u32::from(!held);
                why
            })
            .collect();
        for (q, why) in self.queue.iter_mut().zip(whys) {
            q.why = why;
        }
    }

    fn gate_held(&self, q: &Queued, env: &Env) -> bool {
        q.req.kind == Kind::Gate
            && (env.gates_held
                || self
                    .gate_snooze
                    .get(&q.ticket)
                    .is_some_and(|&until| env.now < until))
    }

    fn must_ask(&self, q: &Queued, env: &Env) -> bool {
        q.req.kind == Kind::Gate && env.gate_ask && !self.gate_allowed.contains(&q.ticket)
    }

    /// Gate ask "Allow": the queued gate may start.
    pub fn allow_gate(&mut self, t: Ticket) -> bool {
        if self.index(t).is_none() {
            return false;
        }
        self.gate_snooze.remove(&t);
        self.gate_allowed.insert(t)
    }

    /// Gate ask "Later": the queued gate is held for `GATE_SNOOZE_SECS`.
    pub fn snooze_gate(&mut self, t: Ticket, now: Secs) -> bool {
        if self.index(t).is_none() {
            return false;
        }
        self.gate_allowed.remove(&t);
        self.gate_snooze.insert(t, now + GATE_SNOOZE_SECS);
        true
    }

    /// The client started its command; also counts as a heartbeat. `None` fields keep their value.
    pub fn started(
        &mut self,
        t: Ticket,
        win_pid: Option<u32>,
        log_glob: Option<String>,
        now: Secs,
    ) -> bool {
        let Some(r) = self.running.iter_mut().find(|r| r.ticket == t) else {
            return false;
        };
        if win_pid.is_some() {
            r.req.win_pid = win_pid;
        }
        if log_glob.is_some() {
            r.req.log_glob = log_glob;
        }
        r.last_heartbeat = now;
        true
    }

    pub fn heartbeat(&mut self, t: Ticket, now: Secs) -> bool {
        self.started(t, None, None, now)
    }

    fn end(
        &mut self,
        t: Ticket,
        now: Secs,
        exit_code: Option<i32>,
        reason: EndReason,
    ) -> Option<Finished> {
        let i = self.running.iter().position(|r| r.ticket == t)?;
        Some(Finished {
            run: self.running.remove(i),
            ended_at: now,
            exit_code,
            reason,
        })
    }

    pub fn release(&mut self, t: Ticket, exit_code: Option<i32>, now: Secs) -> Option<Finished> {
        self.end(t, now, exit_code, EndReason::Released)
    }

    /// Ends a running ticket as killed; the caller kills its processes.
    pub fn kill(&mut self, t: Ticket, now: Secs) -> Option<Finished> {
        self.end(t, now, None, EndReason::Killed)
    }

    /// Ends a running ticket as stopped for low RAM; the caller kills its descendants.
    pub fn requeue(&mut self, t: Ticket, now: Secs) -> Option<Finished> {
        let f = self.end(t, now, None, EndReason::Requeued)?;
        self.requeued.insert(t, now);
        Some(f)
    }

    /// Marks a running ticket as being stopped for low RAM, before its processes are killed: from now on its
    /// heartbeat answers "requeue", so the client that sees jest die is never told "ok". False when it does not run.
    pub fn mark_requeue_pending(&mut self, t: Ticket, now: Secs) -> bool {
        let running = self.running.iter().any(|r| r.ticket == t);
        if running {
            self.requeued.insert(t, now);
        }
        running
    }

    pub fn is_requeued(&self, t: Ticket) -> bool {
        self.requeued.contains_key(&t)
    }

    /// The client releases a ticket the RAM guard already ended as requeued (history has it): stop answering
    /// "requeue", so its heartbeat loop gets 404 and ends.
    pub fn forget_requeued(&mut self, t: Ticket) -> bool {
        self.requeued.remove(&t).is_some()
    }

    /// Cancels a queued ticket; its next poll answers `Cancelled`. Running tickets are not cancelled (use kill).
    pub fn cancel(&mut self, t: Ticket, reason: &str, now: Secs) -> bool {
        let Some(i) = self.index(t) else { return false };
        self.queue.remove(i);
        self.cancelled.insert(t, (reason.to_string(), now));
        true
    }

    /// Drops queued tickets nobody polls and releases running ones whose process is gone or that miss heartbeats.
    pub fn reap(
        &mut self,
        now: Secs,
        heartbeat_timeout: Secs,
        alive: &dyn Fn(u32) -> bool,
    ) -> Vec<Finished> {
        self.queue
            .retain(|q| now - q.last_poll <= QUEUE_POLL_TIMEOUT);
        self.cancelled
            .retain(|_, (_, at)| now - *at <= CANCEL_MEMORY_SECS);
        self.requeued
            .retain(|_, at| now - *at <= CANCEL_MEMORY_SECS);
        let queued: HashSet<Ticket> = self.queue.iter().map(|q| q.ticket).collect();
        self.gate_snooze.retain(|t, _| queued.contains(t));
        self.gate_allowed.retain(|t| queued.contains(t));
        let stale: Vec<Ticket> = self
            .running
            .iter()
            .filter(|r| {
                let silent = now - r.last_heartbeat;
                // A dead Windows pid alone proves nothing: after `exec` (rdb-lock.sh, gate.sh) Git Bash runs the
                // workload in a new Windows process, while the heartbeat subshell still sees the MSYS pid alive.
                silent > heartbeat_timeout
                    || (silent > DEAD_PID_GRACE_SECS && r.req.win_pid.is_some_and(|p| !alive(p)))
            })
            .map(|r| r.ticket)
            .collect();
        stale
            .into_iter()
            .filter_map(|t| self.end(t, now, None, EndReason::Stale))
            .collect()
    }

    /// Moves a queued ticket one place up or down.
    pub fn move_ticket(&mut self, t: Ticket, up: bool) -> bool {
        let Some(i) = self.index(t) else { return false };
        let j = match up {
            true if i > 0 => i - 1,
            false if i + 1 < self.queue.len() => i + 1,
            _ => return false,
        };
        self.queue.swap(i, j);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 32 threads, 2 kept for the owner, at most 8 workers.
    fn cfg() -> Config {
        Config {
            cpu_threshold: 95.0,
            ram_free_min_gb: 3.0,
            ..Config::default()
        }
    }

    fn env(now: Secs, cpu_avg: f32, ram_free_gb: f32) -> Env {
        Env {
            now,
            cpu_avg,
            ram_free_gb,
            cores: 32,
            ..Env::default()
        }
    }

    fn req(kind: Kind) -> Request {
        Request {
            kind,
            cwd: String::new(),
            command: "jest".into(),
            requester: "test".into(),
            priority: 0,
            log_glob: None,
            shell_pid: None,
            win_pid: None,
            requeue_ok: false,
            requeue_of: None,
            suites: None,
            max_workers: None,
            label: None,
            rdb: false,
            pid_start: None,
        }
    }

    fn queued(kinds: &[Kind]) -> Scheduler {
        let mut s = Scheduler::new();
        for &k in kinds {
            s.enqueue(req(k), 1000.0, true);
        }
        s
    }

    fn workers(s: &mut Scheduler, cfg: &Config, env: &Env) -> Vec<u32> {
        s.admit(cfg, env).iter().map(|g| g.1).collect()
    }

    #[test]
    fn jobs_start_while_their_cores_fit_and_the_last_gets_what_is_left() {
        let mut s = queued(&[Kind::Jest; 5]);
        // 30 usable: 8 + 8 + 8, then 6, then nothing.
        assert_eq!(
            workers(&mut s, &cfg(), &env(1000.0, 0.0, 100.0)),
            [8, 8, 8, 6]
        );
        assert_eq!(s.queue[0].why, "Needs 2 free cores; 0.0 are free.");
    }

    #[test]
    fn after_20_seconds_a_job_reserves_what_it_is_measured_to_use() {
        let mut s = queued(&[Kind::Jest; 4]);
        s.admit(&cfg(), &env(1000.0, 0.0, 100.0));
        s.enqueue(req(Kind::Jest), 1001.0, true);
        for (r, used) in s.running.iter_mut().zip([1.0, 0.0, 12.0, 1.0]) {
            r.used_cores = Some(used);
        }
        // Young: 8 + 8 + 12 (it uses more than granted) + 6. 14 measured of 16 busy: 2 belong to other programs.
        let young = s.capacity(&cfg(), &env(1019.0, 50.0, 100.0));
        assert_eq!((young.cores_jobs, young.cores_other), (34.0, 2.0));
        assert!(s.admit(&cfg(), &env(1019.0, 50.0, 100.0)).is_empty());
        // Floor 0.5 for the idle one: 1 + 0.5 + 12 + 1.
        let old = s.capacity(&cfg(), &env(1020.0, 50.0, 100.0));
        assert_eq!((old.cores_jobs, old.cores_free), (14.5, 13.5));
        assert_eq!(workers(&mut s, &cfg(), &env(1020.0, 50.0, 100.0)), [8]);
    }

    #[test]
    fn a_lane_wait_keeps_the_cores_and_the_run_reserves_them_again() {
        let mut s = queued(&[Kind::Jest]);
        s.admit(&cfg(), &env(1000.0, 0.0, 100.0));
        let held = |s: &Scheduler, now| s.capacity(&cfg(), &env(now, 0.0, 100.0)).cores_jobs;
        s.running[0].phase = Some("lane-wait".into());
        assert_eq!(held(&s, 2000.0), 8.0);
        s.running[0].phase = Some("run".into());
        s.running[0].run_since = Some(2000.0);
        assert_eq!((held(&s, 2019.0), held(&s, 2020.0)), (8.0, 0.5));
    }

    #[test]
    fn free_cores_is_0_below_the_2_a_run_needs() {
        let free = |cpu| {
            Scheduler::new()
                .capacity(&cfg(), &env(1000.0, cpu, 100.0))
                .free_cores
        };
        // 30 usable: 29 busy elsewhere leave 1, 28 leave 2.
        assert_eq!((free(90.625), free(87.5)), (0, 2));
    }

    #[test]
    fn other_programs_and_the_cpu_limit_hold_new_jobs() {
        let mut s = queued(&[Kind::Jest]);
        // 29 of 32 cores busy elsewhere: 1 free, 2 needed.
        assert!(s.admit(&cfg(), &env(1000.0, 90.625, 100.0)).is_empty());
        assert_eq!(s.queue[0].why, "Needs 2 free cores; 1.0 are free.");
        let c = Config {
            cpu_threshold: 50.0,
            ..cfg()
        };
        assert!(s.admit(&c, &env(1000.0, 60.0, 100.0)).is_empty());
        assert_eq!(s.queue[0].why, "CPU is at 60 %; new jobs wait from 50 %.");
        assert_eq!(s.capacity(&c, &env(1000.0, 60.0, 100.0)).free_cores, 0);
    }

    #[test]
    fn two_grants_never_count_the_same_free_ram() {
        let mut s = queued(&[Kind::Jest; 3]);
        // 10.5 GB: 7.5 above the reserve. 8 workers take 6, the next gets 2 workers from the 1.5 left.
        assert_eq!(workers(&mut s, &cfg(), &env(1000.0, 0.0, 10.5)), [8, 2]);
        assert!(s.queue[0].why.contains("RAM"), "{}", s.queue[0].why);
        // What a job uses already is gone from the free RAM, so it is no longer promised.
        s.running[0].ram_gb = 6.0;
        let promised =
            |s: &Scheduler, now| s.capacity(&cfg(), &env(now, 0.0, 10.5)).ram_promised_gb;
        assert_eq!(promised(&s, 1001.0), 1.5);
        // After 60 s nothing is promised.
        assert_eq!(promised(&s, 1060.0), 0.0);
    }

    #[test]
    fn type_checks_and_builds_reserve_a_flat_amount_of_ram() {
        let mut s = queued(&[Kind::Tsc, Kind::Build, Kind::Tsc]);
        // 9 GB: 6 above the reserve, 3 each.
        assert_eq!(workers(&mut s, &cfg(), &env(1000.0, 0.0, 9.0)), [1, 8]);
        assert_eq!(s.queue.len(), 1);
    }

    #[test]
    fn workers_follow_the_suites_the_client_cap_and_the_setting() {
        let first = |c: &Config, r: Request| {
            let mut s = Scheduler::new();
            s.enqueue(r, 1000.0, true);
            workers(&mut s, c, &env(1000.0, 0.0, 100.0))[0]
        };
        let with = |suites, max_workers| Request {
            suites,
            max_workers,
            ..req(Kind::Jest)
        };
        assert_eq!(first(&cfg(), with(None, None)), 8);
        assert_eq!(first(&cfg(), with(Some(3), None)), 3);
        assert_eq!(first(&cfg(), with(Some(20), Some(5))), 5);
        let high = Config {
            max_workers_per_job: 16,
            ..cfg()
        };
        assert_eq!(first(&high, with(None, None)), 8, "an old jt.sh runs 8");
        assert_eq!(first(&high, with(None, Some(12))), 12);
        let low = Config {
            max_workers_per_job: 4,
            ..cfg()
        };
        assert_eq!(first(&low, with(None, Some(12))), 4);
    }

    #[test]
    fn user_mode_keeps_4_cores_free_and_still_runs_several_jobs() {
        let mut s = queued(&[Kind::Jest; 5]);
        let user = Env {
            user_mode: true,
            ..env(1000.0, 0.0, 100.0)
        };
        assert_eq!(workers(&mut s, &cfg(), &user), [8, 8, 8, 4]);
        assert_eq!(owner_cores(&cfg(), true, 4), 2, "a small PC keeps 2 usable");
    }

    #[test]
    fn never_more_than_12_jobs() {
        let mut s = queued(&[Kind::Tsc; 14]);
        assert_eq!(s.admit(&cfg(), &env(1000.0, 0.0, 100.0)).len(), 12);
        assert_eq!(
            s.queue[0].why,
            "12 jobs run already; 12 is the most at once."
        );
        let mut s = queued(&[Kind::Tsc]);
        let old_gate = Env {
            foreign_busy: crate::mirror::FOREIGN_EXCL_WEIGHT,
            ..env(1000.0, 0.0, 100.0)
        };
        assert!(s.admit(&cfg(), &old_gate).is_empty());
        assert_eq!(s.queue[0].why, "An old script holds the whole PC.");
        let mut s = queued(&[Kind::Tsc; 3]);
        let e = Env {
            stale_jobs: 1,
            foreign_busy: 10,
            ..env(1000.0, 0.0, 100.0)
        };
        assert_eq!(s.admit(&cfg(), &e).len(), 1);
    }

    #[test]
    fn a_starving_head_ignores_other_programs() {
        // Nothing runs: granted whatever the load, with the fewest workers.
        let mut s = queued(&[Kind::Jest]);
        assert!(s.admit(&cfg(), &env(1119.0, 100.0, 100.0)).is_empty());
        assert_eq!(workers(&mut s, &cfg(), &env(1120.0, 100.0, 1.0)), [2]);
        // Beside a job that has run for a while: one per 120 s, and only when the RAM allows.
        s.enqueue(req(Kind::Jest), 1120.0, true);
        s.enqueue(req(Kind::Jest), 1120.0, true);
        assert!(s.admit(&cfg(), &env(1239.0, 100.0, 100.0)).is_empty());
        assert!(s.admit(&cfg(), &env(1240.0, 100.0, 3.0)).is_empty());
        assert_eq!(workers(&mut s, &cfg(), &env(1240.0, 100.0, 100.0)), [2]);
        // The jobs' own reservations still count.
        for r in &mut s.running {
            r.used_cores = Some(15.0);
        }
        assert!(s.admit(&cfg(), &env(1400.0, 100.0, 100.0)).is_empty());
    }

    #[test]
    fn an_exclusive_gate_drains_the_pc_and_runs_alone() {
        let mut s = queued(&[Kind::Jest]);
        s.admit(&cfg(), &env(1000.0, 0.0, 100.0));
        s.enqueue(req(Kind::Jest), 1000.0, true);
        s.enqueue(req(Kind::Gate), 1000.0, true);
        assert!(s.admit(&cfg(), &env(1001.0, 0.0, 100.0)).is_empty());
        assert_eq!(
            s.queue[0].why,
            "Waits for the whole PC: 1 job(s) still run."
        );
        assert_eq!(s.queue[1].why, "Waits behind 1 job(s) ahead in the queue.");
        let first = s.running[0].ticket;
        s.release(first, None, 1002.0);
        // The gate ignores the load.
        assert_eq!(workers(&mut s, &cfg(), &env(1002.0, 100.0, 100.0)), [30]);
        assert!(s.admit(&cfg(), &env(2000.0, 0.0, 100.0)).is_empty());
        assert_eq!(s.queue[0].why, "Waits for the gate to finish.");
        assert_eq!(s.capacity(&cfg(), &env(2000.0, 0.0, 100.0)).free_cores, 0);
    }

    #[test]
    fn an_exclusive_gate_gets_the_usable_cores_within_the_ram_and_no_per_job_cap() {
        let first = |c: &Config, e: Env| {
            let mut s = Scheduler::new();
            let r = Request {
                max_workers: Some(8),
                suites: Some(3),
                ..req(Kind::Gate)
            };
            s.enqueue(r, 1000.0, true);
            workers(&mut s, c, &e)[0]
        };
        let low = Config {
            max_workers_per_job: 4,
            ..cfg()
        };
        assert_eq!(first(&low, env(1000.0, 0.0, 100.0)), 30);
        let user = Env {
            user_mode: true,
            gate_ask: false,
            ..env(1000.0, 0.0, 100.0)
        };
        assert_eq!(first(&low, user), 28);
        // 10.5 GB: 7.5 above the reserve, 0.75 per worker.
        assert_eq!(first(&low, env(1000.0, 0.0, 10.5)), 10);
        // Beside other jobs (not exclusive) the per-job cap holds.
        let shared = Config {
            gate_exclusive: false,
            ..low
        };
        assert_eq!(first(&shared, env(1000.0, 0.0, 100.0)), 4);
    }

    #[test]
    fn held_gates_let_others_pass_and_say_why() {
        let mut s = queued(&[Kind::Gate, Kind::Jest]);
        let night = Env {
            gates_held: true,
            ..env(1000.0, 0.0, 100.0)
        };
        assert_eq!(s.admit(&cfg(), &night).len(), 1);
        assert_eq!(s.queue[0].why, "Waits for the night window (22:00).");
        let gate = s.queue[0].ticket;
        s.snooze_gate(gate, 1000.0);
        s.admit(&cfg(), &env(1001.0, 0.0, 100.0));
        assert_eq!(s.queue[0].why, "Held by Later.");
        let first = s.running[0].ticket;
        s.release(first, None, 1002.0);
        s.gate_snooze.clear();
        s.paused = true;
        let ask = Env {
            gate_ask: true,
            ..env(1003.0, 0.0, 100.0)
        };
        assert!(s.admit(&cfg(), &ask).is_empty());
        assert_eq!(s.queue[0].why, "The queue is paused.");
        assert_eq!(s.capacity(&cfg(), &ask).free_cores, 0);
        s.paused = false;
        assert!(s.admit(&cfg(), &ask).is_empty());
        assert_eq!(s.queue[0].why, "Waits for Allow: you are using the PC.");
        s.allow_gate(gate);
        assert_eq!(s.admit(&cfg(), &ask).len(), 1);
    }
}
