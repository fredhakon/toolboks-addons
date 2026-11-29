//! Broker-side safety guards, run from the 1 s tick so they work while the window is hidden.
//! - Stall guard: a running job that used almost no CPU and whose log did not grow for `stall_minutes` is marked
//!   stalled (in `/status` and the UI) and toasted once. A job that only waits in its shells (a lane wait) never is.
//!   The same pass reads the jest logs into `Core::progress`.
//! - RAM guard: when free RAM falls under `ram_kill_free_gb`, the newest non-gate job is stopped, preferring one
//!   whose client can rerun it (`requeue_ok`); see docs/PHASE2.md "RAM requeue". At most one stop per minute.
use crate::notify;
use crate::progress::{JobProgress, Tracker};
use crate::scheduler::{Kind, Secs, Ticket};
use crate::state::{AppState, JobLoad};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, SystemTime};

/// At most one RAM-guard stop per this many seconds: freed memory takes a moment to show in the free RAM figure.
const RAM_KILL_SPACING_SECS: Secs = 60.0;
/// The RAM guard only stops jobs granted at least this long ago: a fresh grant has not started its work yet, so
/// stopping it frees nothing and its client would run the whole command before it learns of the requeue.
const RAM_MIN_AGE_SECS: Secs = 10.0;
/// A stalled job averaged less than this many cores over the stall time. Not zero: the client's heartbeat loop (a
/// `sleep` and a `curl` every 5 s) runs in the job and uses some CPU of its own.
const STALL_CPU_CORES: f64 = 0.02;

#[derive(Default)]
pub struct Guard {
    tracker: Tracker,
    activity: HashMap<Ticket, Activity>,
    /// Tickets already toasted as stalled.
    toasted: HashSet<Ticket>,
    last_ram_kill: Option<Secs>,
    /// The gate already toasted as asking.
    asked: Option<Ticket>,
}

/// (time, job CPU seconds) samples since the log last grew, trimmed to the stall time.
#[derive(Default)]
struct Activity {
    log_len: u64,
    samples: VecDeque<(Secs, f64)>,
}

impl Activity {
    /// Takes one sample; true when the job did nothing for `window` seconds.
    fn stalled(&mut self, now: Secs, load: &JobLoad, log_len: u64, window: Secs) -> bool {
        // Growth of the log is work; a job with only shells in it waits, it does not hang.
        if log_len != self.log_len || !load.native {
            self.log_len = log_len;
            self.samples.clear();
        }
        self.samples.push_back((now, load.cpu_secs));
        while self.samples.get(1).is_some_and(|s| now - s.0 >= window) {
            self.samples.pop_front();
        }
        let (since, cpu) = self.samples[0];
        load.native
            && window > 0.0
            && now - since >= window
            && load.cpu_secs - cpu < STALL_CPU_CORES * window
    }
}

struct Job {
    ticket: Ticket,
    kind: Kind,
    command: String,
    log_glob: Option<String>,
    requester: String,
    granted_at: Secs,
    requeue_ok: bool,
    /// The client reports that it waits for a database lane.
    lane_wait: bool,
}

pub fn tick(s: &AppState, now: Secs) {
    let (jobs, loads, stall_minutes, ram_kill, ram_free) = {
        let c = s.lock();
        let jobs: Vec<Job> = c
            .sched
            .running
            .iter()
            .map(|r| Job {
                ticket: r.ticket,
                kind: r.req.kind,
                command: r.req.command.clone(),
                log_glob: r.req.log_glob.clone(),
                requester: r.req.requester.clone(),
                granted_at: r.granted_at,
                requeue_ok: r.req.requeue_ok,
                lane_wait: r.phase.as_deref() == Some("lane-wait"),
            })
            .collect();
        (
            jobs,
            c.load.per_ticket.clone(),
            c.config.stall_minutes,
            c.config.ram_kill_free_gb,
            c.load.ram_free_gb,
        )
    };
    let asking = s.gate_asking();
    let mut guard = s.guard.lock().unwrap_or_else(|e| e.into_inner());
    let g = &mut *guard;
    // Gate ask: a plain toast; Allow / Later live in the window banner and the tray menu (see notify.rs).
    if let Some((t, who)) = asking.filter(|(t, _)| g.asked != Some(*t)) {
        g.asked = Some(t);
        let body = format!("{who}'s gate can start now. Open Testdeck or the tray menu to Allow it, or Later (30 min).");
        notify::toast("Testdeck: a gate waits for you", &body);
    }
    let live: HashSet<Ticket> = jobs.iter().map(|j| j.ticket).collect();
    g.activity.retain(|t, _| live.contains(t));
    g.toasted.retain(|t| live.contains(t));
    g.tracker.retain(&live);

    let progress: HashMap<Ticket, JobProgress> = jobs
        .iter()
        .filter(|j| j.kind == Kind::Jest)
        .map(|j| {
            let granted = SystemTime::UNIX_EPOCH + Duration::from_secs_f64(s.to_unix(j.granted_at));
            let p = g
                .tracker
                .poll(j.ticket, j.log_glob.as_deref(), granted, || {
                    s.sink.last_suite_total(&j.command)
                });
            (j.ticket, p)
        })
        .collect();

    // Stall guard (0 minutes = off). A job without a job object cannot be judged.
    let window = f64::from(stall_minutes) * 60.0;
    let mut stalled = HashSet::new();
    for j in &jobs {
        let Some(load) = loads.get(&j.ticket) else {
            continue;
        };
        let log_len = progress.get(&j.ticket).map_or(0, |p| p.log_len);
        let a = g.activity.entry(j.ticket).or_default();
        // A job that waits for a lane has nothing to do yet, whatever runs in it: it counts as only shells.
        let mut load = *load;
        load.native &= !j.lane_wait;
        if a.stalled(now, &load, log_len, window) {
            stalled.insert(j.ticket);
            if g.toasted.insert(j.ticket) {
                let body = format!(
                    "{}: almost no CPU use and no log output for {stall_minutes} min. Open Testdeck to kill it.",
                    j.requester
                );
                eprintln!("testdeck: ticket {} stalled ({body})", j.ticket);
                s.lock().log_guard(format!(
                    "Marked {} as stalled after {stall_minutes} min without CPU use or log output.",
                    j.requester
                ));
                notify::toast("Testdeck: a job stalled", &body);
            }
        }
    }
    {
        let mut c = s.lock();
        for r in c.sched.running.iter_mut() {
            r.stalled = stalled.contains(&r.ticket);
        }
        c.progress = progress;
    }

    // RAM guard (0 = off; a zero reading means no sample yet).
    let low = ram_kill > 0.0 && ram_free > 0.0 && ram_free < ram_kill;
    if !low
        || g.last_ram_kill
            .is_some_and(|t| now - t < RAM_KILL_SPACING_SECS)
    {
        return;
    }
    // Candidates: requeue_ok jobs newest first, then the others newest first. A requeue_ok job with no native work
    // (nothing to stop) is skipped, never killed whole; only a real stop counts for the 60 s spacing.
    let mut cands: Vec<&Job> = jobs
        .iter()
        .filter(|j| j.kind != Kind::Gate && now - j.granted_at >= RAM_MIN_AGE_SECS)
        .collect();
    cands.sort_by(|a, b| {
        b.requeue_ok
            .cmp(&a.requeue_ok)
            .then(b.granted_at.total_cmp(&a.granted_at))
    });
    drop(guard);
    let mut stopped = None;
    for j in cands {
        if !j.requeue_ok || s.requeue(j.ticket) {
            stopped = Some(j);
            break;
        }
    }
    let Some(j) = stopped else { return };
    s.guard
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last_ram_kill = Some(now);
    let (title, body) = if j.requeue_ok {
        let body = format!(
            "{}: stopped the {} run at {ram_free:.1} GB free RAM; it is requeued at the head of the queue.",
            j.requester,
            crate::history::kind_str(j.kind)
        );
        ("Testdeck: low RAM, job requeued", body)
    } else {
        s.kill(j.ticket);
        let body = format!(
            "{}: killed the {} run at {ram_free:.1} GB free RAM. Its client cannot rerun it, so this is final.",
            j.requester,
            crate::history::kind_str(j.kind)
        );
        ("Testdeck: low RAM, job killed", body)
    };
    s.lock().log_guard(body.clone());
    s.repaint();
    eprintln!("testdeck: RAM guard, ticket {}: {body}", j.ticket);
    notify::toast(title, &body);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::scheduler::{Request, Running};
    use crate::state::{AppState, Deps, ProcCtl, Shared};
    use std::sync::{Arc, Mutex};

    /// Records the tickets whose descendants or whole job were killed. `native` is what `kill_descendants` reports.
    struct Stopper {
        native: usize,
        descendants: Mutex<Vec<u32>>,
        killed: Mutex<Vec<u32>>,
    }
    impl ProcCtl for Stopper {
        fn is_alive(&self, _win_pid: u32) -> bool {
            true
        }
        fn kill(&self, t: Ticket) {
            self.killed.lock().unwrap().push(t as u32);
        }
        fn kill_descendants(&self, t: Ticket) -> usize {
            self.descendants.lock().unwrap().push(t as u32);
            self.native
        }
    }

    /// Running jobs, ticket = pid: (ticket, kind, requeue_ok, granted_at). Free RAM is 1 GB, under the 2 GB kill line.
    fn setup(native: usize, jobs: &[(u32, Kind, bool, Secs)]) -> (Arc<Stopper>, Shared) {
        let ctl = Arc::new(Stopper {
            native,
            descendants: Mutex::default(),
            killed: Mutex::default(),
        });
        let mut deps = Deps::fake();
        deps.proc_ctl = ctl.clone();
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let config = Config {
            mirror_dir: std::env::temp_dir()
                .join(format!(
                    "td-guard-test-{}-{}",
                    std::process::id(),
                    N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ))
                .to_string_lossy()
                .into_owned(),
            ..Config::default()
        };
        let s = AppState::new(config, None, deps);
        {
            let mut c = s.lock();
            c.load.ram_free_gb = 1.0;
            for &(pid, kind, requeue_ok, granted_at) in jobs {
                c.sched.running.push(Running {
                    ticket: pid.into(),
                    req: Request {
                        kind,
                        cwd: String::new(),
                        command: "jest".into(),
                        requester: "test".into(),
                        priority: 0,
                        log_glob: None,
                        shell_pid: None,
                        win_pid: Some(pid),
                        requeue_ok,
                        requeue_of: None,
                        suites: None,
                        max_workers: None,
                        label: None,
                        rdb: false,
                    },
                    workers: 1,
                    granted_at,
                    last_heartbeat: granted_at,
                    below_normal: false,
                    stalled: false,
                    cpu_mask: 0,
                    used_cores: None,
                    ram_gb: 0.0,
                    phase: None,
                    lane: None,
                });
            }
        }
        (ctl, s)
    }

    fn running(s: &Shared) -> Vec<Ticket> {
        let mut v: Vec<Ticket> = s.lock().sched.running.iter().map(|r| r.ticket).collect();
        v.sort();
        v
    }

    /// Runs the guard once a minute for 25 minutes; `sample` gives (job CPU seconds, native work) at each minute.
    /// Returns the first minute the job was marked stalled (10 minute setting).
    fn first_stall(
        kind: Kind,
        log: Option<&str>,
        sample: impl Fn(u32) -> (f64, bool),
    ) -> Option<u32> {
        let (_, s) = setup(0, &[(10, kind, false, 0.0)]);
        {
            let mut c = s.lock();
            c.load.ram_free_gb = 8.0;
            c.sched.running[0].req.log_glob = log.map(String::from);
        }
        (0..=25).find(|&minute| {
            let (cpu_secs, native) = sample(minute);
            let load = JobLoad {
                cpu_secs,
                native,
                ..Default::default()
            };
            s.lock().load.per_ticket.insert(10, load);
            tick(&s, f64::from(minute) * 60.0);
            let stalled = s.lock().sched.running[0].stalled;
            stalled
        })
    }

    #[test]
    fn a_job_with_no_cpu_and_no_log_growth_stalls_whatever_its_kind() {
        // The heartbeat loop's trickle (0.3 s a minute) does not count as work.
        let idle = |m: u32| (f64::from(m) * 0.3, true);
        assert_eq!(first_stall(Kind::Jest, None, idle), Some(10));
        assert_eq!(first_stall(Kind::Build, None, idle), Some(10));
        // Work until minute 5, then nothing.
        let stops = |m: u32| (f64::from(m.min(5)) * 30.0, true);
        assert_eq!(first_stall(Kind::Tsc, None, stops), Some(15));
    }

    #[test]
    fn a_working_single_suite_run_and_a_lane_wait_never_stall() {
        // One real-DB suite: no PASS line for 25 minutes, but a tenth of a core in use.
        let busy = |m: u32| (f64::from(m) * 6.0, true);
        assert_eq!(first_stall(Kind::Jest, None, busy), None);
        // A lane wait: only shells in the job.
        assert_eq!(first_stall(Kind::Jest, None, |_| (0.0, false)), None);
    }

    #[test]
    fn a_job_waiting_for_a_lane_is_never_marked_stalled() {
        let (_, s) = setup(0, &[(10, Kind::Jest, false, 0.0)]);
        {
            let mut c = s.lock();
            c.load.ram_free_gb = 8.0;
            c.sched.running[0].phase = Some("lane-wait".into());
        }
        // A native process with no CPU use and no log: stalled in any other phase.
        let load = JobLoad {
            native: true,
            ..Default::default()
        };
        let minute = |m: u32| {
            s.lock().load.per_ticket.insert(10, load);
            tick(&s, f64::from(m) * 60.0);
            let stalled = s.lock().sched.running[0].stalled;
            stalled
        };
        for m in 0..=25 {
            assert!(!minute(m), "stalled at minute {m} while waiting for a lane");
        }
        s.lock().sched.running[0].phase = Some("run".into());
        // The stall time counts from the end of the wait, not from the grant.
        assert!(!minute(26));
        assert!((27..=40).any(minute));
        assert!(s.lock().guard_log[0].1.contains("stalled"));
    }

    #[test]
    fn a_growing_log_is_work() {
        let log = std::env::temp_dir().join(format!("td-guard-log-{}.log", std::process::id()));
        std::fs::write(&log, "").unwrap();
        let first = first_stall(Kind::Jest, log.to_str(), |m| {
            std::fs::write(&log, "x".repeat(m as usize + 1)).unwrap();
            (0.0, true)
        });
        let _ = std::fs::remove_file(&log);
        assert_eq!(first, None);
    }

    #[test]
    fn enough_free_ram_stops_nothing() {
        let (ctl, s) = setup(1, &[(10, Kind::Jest, true, 0.0)]);
        s.lock().load.ram_free_gb = 8.0;
        tick(&s, 100.0);
        assert!(
            ctl.descendants.lock().unwrap().is_empty() && ctl.killed.lock().unwrap().is_empty()
        );
        assert_eq!(running(&s), vec![10]);
    }

    #[test]
    fn the_guard_off_stops_nothing() {
        let (ctl, s) = setup(1, &[(10, Kind::Jest, true, 0.0)]);
        s.lock().config.ram_kill_free_gb = 0.0;
        tick(&s, 100.0);
        assert!(ctl.descendants.lock().unwrap().is_empty());
    }

    #[test]
    fn low_ram_requeues_the_newest_rerunnable_job_old_enough_and_never_the_gate() {
        let (ctl, s) = setup(
            1,
            &[
                (10, Kind::Jest, true, 0.0),
                (20, Kind::Jest, true, 50.0), // newest rerunnable job that is old enough
                (30, Kind::Jest, false, 90.0), // newer, but the client cannot rerun it
                (40, Kind::Jest, true, 95.0), // newer still, but granted 5 s ago: it has freed nothing yet
                (50, Kind::Gate, true, 99.0),
            ],
        );
        tick(&s, 100.0);
        assert_eq!(*ctl.descendants.lock().unwrap(), vec![20]);
        assert!(
            ctl.killed.lock().unwrap().is_empty(),
            "a requeue never kills the whole tree"
        );
        assert_eq!(running(&s), vec![10, 30, 40, 50]);
        assert!(s.lock().sched.is_requeued(20));
    }

    #[test]
    fn a_ram_stop_is_written_to_the_guard_log() {
        let (_, s) = setup(1, &[(10, Kind::Jest, true, 0.0)]);
        tick(&s, 100.0);
        let c = s.lock();
        assert!(c.guard_log[0].1.contains("requeued"), "{:?}", c.guard_log);
    }

    #[test]
    fn at_most_one_stop_per_minute() {
        let (ctl, s) = setup(
            1,
            &[(10, Kind::Jest, true, 0.0), (20, Kind::Jest, true, 5.0)],
        );
        tick(&s, 100.0);
        tick(&s, 130.0);
        assert_eq!(*ctl.descendants.lock().unwrap(), vec![20], "spaced by 60 s");
        tick(&s, 161.0);
        assert_eq!(*ctl.descendants.lock().unwrap(), vec![20, 10]);
        assert!(running(&s).is_empty());
    }

    #[test]
    fn a_rerunnable_job_with_no_native_work_is_skipped_and_a_final_one_is_killed_instead() {
        let (ctl, s) = setup(
            0, // nothing native to stop anywhere (every job still waits for a lane)
            &[
                (10, Kind::Jest, true, 0.0),
                (20, Kind::Jest, true, 5.0),
                (30, Kind::Jest, false, 90.0),
            ],
        );
        tick(&s, 100.0);
        assert_eq!(
            *ctl.descendants.lock().unwrap(),
            vec![20, 10],
            "both tried, newest first"
        );
        assert_eq!(*ctl.killed.lock().unwrap(), vec![30]);
        assert_eq!(
            running(&s),
            vec![10, 20],
            "the rerunnable jobs stay, unmarked"
        );
        assert!(!s.lock().sched.is_requeued(20));
    }

    #[test]
    fn with_only_rerunnable_jobs_without_native_work_nothing_is_killed_and_the_spacing_is_not_used()
    {
        let (ctl, s) = setup(0, &[(10, Kind::Jest, true, 0.0)]);
        tick(&s, 100.0);
        tick(&s, 101.0);
        assert_eq!(
            *ctl.descendants.lock().unwrap(),
            vec![10, 10],
            "tried again at once"
        );
        assert!(ctl.killed.lock().unwrap().is_empty());
        assert_eq!(running(&s), vec![10]);
    }
}
