//! Real-DB test lanes. The lanes, their ports and start scripts come from the gate's `team-setup.env`; their state
//! comes from the files `rdb-lock-lanes4.sh` and `lanes-idle.sh` write and from the MySQL handshake greeting. Nothing
//! here speaks to a database, and nothing here ends a process: a lane is started by `lanes-idle.sh start` and stopped
//! by `lanes-idle.sh stop-idle`, so the lane lock, the clean shutdown and the idle rule are the scripts' own.
use crate::scheduler::{Secs, Ticket};
use crate::state::AppState;
use std::collections::{HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POLL_SECS: Secs = 5.0;
/// A page that drew the lanes this recently counts as open.
const VIEW_SECS: Secs = 10.0;
/// After a failed start the lane is not started automatically again for this long.
const BACKOFF_SECS: Secs = 300.0;
/// How far back the mysqld CPU history goes.
const HISTORY_SECS: Secs = 1800.0;
const EVENTS: usize = 20;
/// The scripts' own names and lock folders, in lane order.
const NAMES: [&str; 4] = ["A", "B", "C", "D"];
const LOCKS: [&str; 4] = [".rdb-lock", ".rdb-lock-b", ".rdb-lock-c", ".rdb-lock-d"];
/// The production MySQL port; a lane list that names it is refused.
const FORBIDDEN_PORT: u16 = 3306;
/// The wrapper's exit code when the lane lock is taken.
const LOCK_BUSY: i32 = 3;

/// Runs `lanes-idle.sh start` as the lock script does: under the lane lock, owned by this shell's pid and start time,
/// then makes sure the idle watcher runs. `$1` lock folder, `$2` lanes-idle.sh, `$3` lane index.
const START_UNDER_LOCK: &str = r#"l=$1 s=$2 i=$3
mkdir "$l" 2>/dev/null || exit 3
trap 'rm -rf "$l"' EXIT
echo "$$" > "$l/pid"
st=$(cat "/proc/$$/stat"); st=${st##*) }; set -- $st; echo "${20:-}" > "$l/pidid"
echo "testdeck start" > "$l/cmd"
bash "$s" start "$i" || exit 1
bash "$s" watch
exit 0"#;

/// What answers on a lane's MySQL port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Port {
    Closed,
    /// A MySQL of the lane version.
    Lane,
    /// Something else: never started, never stopped.
    Other,
}

/// The `mysqld.exe` that listens on a lane's port.
#[derive(Clone, Copy, Debug)]
pub struct Mysqld {
    pub pid: u32,
    /// CPU time since it started.
    pub cpu_secs: f64,
    pub ram_bytes: u64,
    pub up_secs: u64,
}

/// Everything outside this process the lanes touch; tests replace it.
pub trait Host: Send + Sync {
    /// The folder of the lane locks, the `.rdb-used-*` files and `.rdb-lanes.log`; None turns the lanes off.
    fn gate(&self) -> Option<PathBuf>;
    fn config_file(&self) -> Option<PathBuf> {
        self.gate().map(|g| g.join("team-setup.env"))
    }
    fn probe(&self, port: u16, version: &str) -> Port;
    fn mysqld(&self, port: u16) -> Option<Mysqld>;
    /// Starts lane `lane` through the starter while holding `lock`; the starter's exit code.
    fn start(&self, lock: &Path, lane: usize) -> Result<i32, String>;
    /// One idle-stop pass of the starter script.
    fn stop_idle(&self) -> Result<i32, String>;
    fn toast(&self, title: &str, body: &str) {
        crate::notify::toast(title, body);
    }
}

/// No lanes: tests of other parts and scratch runs.
pub struct NoLanes;
impl Host for NoLanes {
    fn gate(&self) -> Option<PathBuf> {
        None
    }
    fn probe(&self, _port: u16, _version: &str) -> Port {
        Port::Closed
    }
    fn mysqld(&self, _port: u16) -> Option<Mysqld> {
        None
    }
    fn start(&self, _lock: &Path, _lane: usize) -> Result<i32, String> {
        Err("lanes are off".into())
    }
    fn stop_idle(&self) -> Result<i32, String> {
        Err("lanes are off".into())
    }
}

/// The installed gate scripts, run by Git Bash.
pub struct GateHost;

/// `~/.claude/gate`, where the scripts are installed.
fn install_dir() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".claude").join("gate"))
}

fn slashes(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn run_bash(args: &[&str]) -> Result<i32, String> {
    let bash = crate::scripts::git_bash().ok_or("Git Bash not found under Program Files")?;
    let mut cmd = Command::new(bash);
    cmd.args(args)
        // The scripts' test mode would keep the server a child of this process.
        .env_remove("LANES_DETACH")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    // shortcut: no timeout of our own, the starter bounds its wait (LANES_START_WAIT).
    let status = cmd.status().map_err(|e| format!("cannot run bash: {e}"))?;
    Ok(status.code().unwrap_or(-1))
}

fn start_with(script: &Path, lock: &Path, lane: usize) -> Result<i32, String> {
    let (lock, script, lane) = (slashes(lock), slashes(script), lane.to_string());
    run_bash(&[
        "-c",
        START_UNDER_LOCK,
        "testdeck-lane",
        &lock,
        &script,
        &lane,
    ])
}

fn idle_script() -> Result<PathBuf, String> {
    install_dir()
        .map(|d| d.join("lanes-idle.sh"))
        .filter(|p| p.is_file())
        .ok_or_else(|| "lanes-idle.sh is not installed in ~/.claude/gate".into())
}

impl Host for GateHost {
    /// `RDB_LOCK_ROOT` as the scripts read it, else the install folder.
    fn gate(&self) -> Option<PathBuf> {
        std::env::var_os("RDB_LOCK_ROOT")
            .map(PathBuf::from)
            .or_else(install_dir)
    }
    fn config_file(&self) -> Option<PathBuf> {
        std::env::var_os("TEAM_SETUP_ENV")
            .map(PathBuf::from)
            .or_else(|| install_dir().map(|d| d.join("team-setup.env")))
    }
    fn probe(&self, port: u16, version: &str) -> Port {
        probe(port, version)
    }
    fn mysqld(&self, port: u16) -> Option<Mysqld> {
        crate::winproc::listening_mysqld(port)
    }
    fn start(&self, lock: &Path, lane: usize) -> Result<i32, String> {
        start_with(&idle_script()?, lock, lane)
    }
    fn stop_idle(&self) -> Result<i32, String> {
        run_bash(&[&slashes(&idle_script()?), "stop-idle"])
    }
}

/// A TCP connect that reads the server's greeting and is dropped; nothing is sent.
fn probe(port: u16, version: &str) -> Port {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(200)) else {
        return Port::Closed;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let mut greeting = [0u8; 40];
    let mut read = 0;
    while read < greeting.len() {
        match stream.read(&mut greeting[read..]) {
            Ok(n) if n > 0 => read += n,
            _ => break,
        }
    }
    // 3 bytes length, 1 byte sequence, protocol 10, then the version text.
    let wanted = format!("{version}.");
    let text = greeting[..read].get(5..).unwrap_or_default();
    if greeting[4] == 10 && text.starts_with(wanted.as_bytes()) {
        Port::Lane
    } else {
        Port::Other
    }
}

/// The lane keys of `team-setup.env`.
#[derive(Clone, Debug, PartialEq)]
pub struct Setup {
    /// (MySQL port, Redis port) per lane.
    pub ports: Vec<(u16, u16)>,
    /// Start script per lane; fewer than the lanes (or none) means those cannot be started.
    pub scripts: Vec<String>,
    pub idle_min: u64,
    pub version: String,
    /// `TEAM_RDB_MYSQLADMIN` is set; the stop needs it.
    pub mysqladmin: bool,
}

/// Reads the `KEY=value` lines (`export` and quotes allowed, `$HOME` expanded); the file is never run.
pub fn parse_setup(text: &str) -> Result<Setup, String> {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    let get = |key: &str| {
        text.lines().rev().find_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
            let v = line.strip_prefix(key)?.strip_prefix('=')?;
            let v = match v.chars().next() {
                Some(q @ ('"' | '\'')) => v[1..].split(q).next(),
                _ => v.split([' ', '\t', '#']).next(),
            }?;
            let mut v = v.to_string();
            for name in ["${HOME}", "$HOME", "${USERPROFILE}", "$USERPROFILE"] {
                v = v.replace(name, &home);
            }
            Some(v)
        })
    };
    let lanes = get("TEAM_RDB_LANES").unwrap_or_default();
    let mut ports = Vec::new();
    for pair in lanes.split_whitespace() {
        let parsed = pair
            .split_once(':')
            .and_then(|(m, r)| Some((m.parse::<u16>().ok()?, r.parse::<u16>().ok()?)));
        let Some((mysql, redis)) = parsed else {
            return Err(format!("TEAM_RDB_LANES: \"{pair}\" is not <mysql>:<redis>"));
        };
        if mysql == FORBIDDEN_PORT || redis == FORBIDDEN_PORT {
            return Err(format!(
                "TEAM_RDB_LANES lists port {FORBIDDEN_PORT}, which is never a test lane"
            ));
        }
        ports.push((mysql, redis));
    }
    if ports.is_empty() || ports.len() > NAMES.len() {
        return Err("TEAM_RDB_LANES must list one to four lanes".into());
    }
    Ok(Setup {
        ports,
        scripts: get("TEAM_RDB_LANE_SCRIPTS")
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_string)
            .collect(),
        idle_min: get("TEAM_RDB_IDLE_MIN")
            .and_then(|v| v.parse().ok())
            .unwrap_or(15),
        version: get("RDB_LANE_VERSION")
            .or_else(|| std::env::var("RDB_LANE_VERSION").ok())
            .unwrap_or_else(|| "9.7".into()),
        mysqladmin: get("TEAM_RDB_MYSQLADMIN").is_some_and(|v| !v.is_empty()),
    })
}

/// "/d/x/start.sh" (Git Bash) as a Windows path.
fn windows_path(p: &str) -> PathBuf {
    let b = p.as_bytes();
    if b.len() > 3 && b[0] == b'/' && b[2] == b'/' && b[1].is_ascii_alphabetic() {
        let drive = (b[1] as char).to_ascii_uppercase();
        PathBuf::from(format!("{drive}:{}", &p[2..]))
    } else {
        PathBuf::from(p)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Down,
    /// Being started, by Testdeck or by a run.
    Starting,
    /// Up and free.
    Idle,
    Held,
    /// Down after a start that failed.
    Failed,
    /// The port answers, but not as the lane's MySQL.
    WrongServer,
}

#[derive(Clone, Debug, Default)]
pub struct Holder {
    /// The Git Bash pid of the lock wrapper, as written in the `pid` file.
    pub pid: String,
    pub age_secs: Option<u64>,
    /// "<cwd>: <command>" as recorded; empty while the holder is still starting.
    pub cmd: String,
    /// From the lock's `ticket` file, else the job that reported this lane.
    pub ticket: Option<Ticket>,
    pub requester: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Server {
    pub pid: u32,
    /// Cores in use since the last poll; None at the first one.
    pub cores: Option<f32>,
    pub ram_mb: f32,
    pub up_secs: u64,
}

#[derive(Clone, Debug)]
pub struct Lane {
    pub name: &'static str,
    pub mysql_port: u16,
    pub redis_port: u16,
    pub status: Status,
    pub holder: Option<Holder>,
    pub mysqld: Option<Server>,
    /// mysqld cores per poll over the last 30 minutes, oldest first.
    pub cpu_history: Vec<f32>,
    /// Unix time of the last use (`.rdb-used-<lane>`).
    pub used_unix: Option<u64>,
    /// Seconds until the idle watcher stops this free lane.
    pub stops_in_secs: Option<u64>,
    /// Seconds Testdeck's own start has run.
    pub starting_secs: Option<u64>,
    /// The queued job Testdeck started this lane early for.
    pub started_for: Option<String>,
    /// Average of the last 5 starts by Testdeck.
    pub usual_start_secs: Option<u64>,
    /// Why the last start failed.
    pub failure: Option<String>,
    /// The log of the lane's start script.
    pub log: Option<PathBuf>,
    pub can_start: bool,
    /// Why Stop is refused now; None = it can be stopped.
    pub stop_refused: Option<&'static str>,
}

/// A line of `.rdb-lanes.log`.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// UTC, as logged.
    pub time: String,
    pub lane: Option<char>,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub lanes: Vec<Lane>,
    /// Newest first.
    pub events: Vec<Event>,
    /// Why there are no lanes (no or a refused `team-setup.env`).
    pub error: Option<String>,
    /// Running jobs that report the phase "lane-wait".
    pub waiting: u32,
    pub idle_min: u64,
    /// The `.rdb-lanes.log` the events come from.
    pub log: Option<PathBuf>,
    /// Why the last Stop did not stop its lane.
    pub note: Option<String>,
}

/// What Testdeck itself knows about a lane between polls.
#[derive(Default)]
struct Slot {
    starting: Option<(Instant, Option<String>)>,
    failed: Option<(Secs, String)>,
    /// (pid, CPU seconds, time) of the last sample.
    sample: Option<(u32, f64, Secs)>,
    history: VecDeque<(Secs, f32)>,
    start_secs: VecDeque<u64>,
}

#[derive(Default)]
struct Inner {
    snapshot: Snapshot,
    slots: [Slot; 4],
    viewed: Option<Secs>,
    polled: Option<Secs>,
    /// Queued tickets a lane was already started early for.
    prewarmed: HashSet<Ticket>,
}

/// What the broker's queue and jobs say, copied out under the core lock.
struct Demand {
    prewarm: bool,
    /// Queued real-DB jobs: ticket and requester.
    queued: Vec<(Ticket, String)>,
    /// Running real-DB jobs: ticket, requester, reported lane.
    running: Vec<(Ticket, String, Option<String>)>,
    waiting: u32,
}

impl Demand {
    fn read(s: &AppState) -> Self {
        let c = s.lock();
        let rdb = |r: &crate::scheduler::Request| crate::history::is_rdb(r.rdb, &r.command);
        Self {
            prewarm: c.config.lane_prewarm && !c.sched.paused,
            queued: c
                .sched
                .queue
                .iter()
                .filter(|q| rdb(&q.req))
                .map(|q| (q.ticket, q.req.requester.clone()))
                .collect(),
            running: c
                .sched
                .running
                .iter()
                .filter(|r| rdb(&r.req) || r.lane.is_some() || r.phase.is_some())
                .map(|r| (r.ticket, r.req.requester.clone(), r.lane.clone()))
                .collect(),
            waiting: c
                .sched
                .running
                .iter()
                .filter(|r| r.phase.as_deref() == Some("lane-wait"))
                .count() as u32,
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_trimmed(p: &Path) -> String {
    std::fs::read_to_string(p)
        .map(|t| t.trim().to_string())
        .unwrap_or_default()
}

fn read_holder(dir: &Path) -> Option<Holder> {
    if !dir.is_dir() {
        return None;
    }
    // `since` is written once the lock is taken; before that the directory's own age is the best guide.
    let started = read_trimmed(&dir.join("since"))
        .parse::<u64>()
        .ok()
        .or_else(|| {
            let m = std::fs::metadata(dir).ok()?.modified().ok()?;
            Some(m.duration_since(UNIX_EPOCH).ok()?.as_secs())
        });
    Some(Holder {
        pid: read_trimmed(&dir.join("pid")),
        age_secs: started.map(|s| unix_now().saturating_sub(s)),
        cmd: read_trimmed(&dir.join("cmd")),
        ticket: read_trimmed(&dir.join("ticket")).parse().ok(),
        requester: None,
    })
}

/// The last lines of the lane log, newest first.
fn read_events(log: &Path) -> Vec<Event> {
    const TAIL: u64 = 8 * 1024;
    let mut bytes = Vec::new();
    let Ok(mut f) = std::fs::File::open(log) else {
        return Vec::new();
    };
    let cut = f.metadata().map_or(0, |m| m.len().saturating_sub(TAIL));
    if f.seek(SeekFrom::Start(cut)).is_err() || f.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    // The first line of a cut tail is a fragment.
    let mut events: Vec<Event> = text
        .lines()
        .skip(usize::from(cut > 0))
        .filter_map(|line| {
            let (time, text) = line.trim().split_once(' ')?;
            let lane = text
                .split_once("lane ")
                .and_then(|(_, rest)| rest.chars().next())
                .filter(|c| ('A'..='D').contains(c));
            Some(Event {
                time: time.to_string(),
                lane,
                text: text.to_string(),
            })
        })
        .collect();
    events.reverse();
    events.truncate(EVENTS);
    events
}

/// What one poll read of a lane: its port, mysqld, lock holder and last use.
type Seen = (Port, Option<Mysqld>, Option<Holder>, Option<u64>);

/// One lane as the pages show it; also records the mysqld sample in `slot`.
fn lane_view(
    i: usize,
    setup: &Setup,
    (port, server, mut holder, used): Seen,
    slot: &mut Slot,
    demand: &Demand,
    now: Secs,
) -> Lane {
    let (mysql_port, redis_port) = setup.ports[i];
    if port == Port::Lane {
        slot.failed = None;
    }
    let mysqld = server.map(|m| {
        let cores = slot
            .sample
            .filter(|&(pid, _, at)| pid == m.pid && now > at)
            .map(|(_, cpu, at)| ((m.cpu_secs - cpu) / (now - at)).max(0.0) as f32);
        slot.sample = Some((m.pid, m.cpu_secs, now));
        if let Some(c) = cores {
            slot.history.push_back((now, c));
        }
        Server {
            pid: m.pid,
            cores,
            ram_mb: m.ram_bytes as f32 / (1024.0 * 1024.0),
            up_secs: m.up_secs,
        }
    });
    while slot
        .history
        .front()
        .is_some_and(|&(t, _)| now - t > HISTORY_SECS)
    {
        slot.history.pop_front();
    }
    if let Some(h) = &mut holder {
        let reported = demand
            .running
            .iter()
            .find(|r| r.2.as_deref() == Some(NAMES[i]));
        h.ticket = h.ticket.or(reported.map(|r| r.0));
        h.requester = demand
            .running
            .iter()
            .find(|r| Some(r.0) == h.ticket)
            .map(|r| r.1.clone());
    }
    let status = match (&slot.starting, port, &holder) {
        (Some(_), _, _) => Status::Starting,
        (None, Port::Other, _) => Status::WrongServer,
        (None, Port::Lane, Some(_)) => Status::Held,
        (None, Port::Lane, None) => Status::Idle,
        // A run that holds a closed lane and has no command yet is starting it.
        (None, Port::Closed, Some(h)) if h.cmd.is_empty() => Status::Starting,
        (None, Port::Closed, Some(_)) => Status::Held,
        (None, Port::Closed, None) if slot.failed.is_some() => Status::Failed,
        (None, Port::Closed, None) => Status::Down,
    };
    let script = setup.scripts.get(i);
    Lane {
        name: NAMES[i],
        mysql_port,
        redis_port,
        status,
        mysqld,
        cpu_history: slot.history.iter().map(|&(_, c)| c).collect(),
        used_unix: used,
        stops_in_secs: used
            .filter(|_| status == Status::Idle)
            .map(|u| (u + setup.idle_min * 60).saturating_sub(unix_now())),
        starting_secs: slot.starting.as_ref().map(|(t, _)| t.elapsed().as_secs()),
        started_for: slot.starting.as_ref().and_then(|(_, f)| f.clone()),
        usual_start_secs: (!slot.start_secs.is_empty())
            .then(|| slot.start_secs.iter().sum::<u64>() / slot.start_secs.len() as u64),
        failure: slot.failed.as_ref().map(|(_, m)| m.clone()),
        log: script.map(|s| windows_path(s).with_file_name("mysqld-lane.log")),
        can_start: script.is_some()
            && matches!(status, Status::Down | Status::Failed)
            && holder.is_none(),
        stop_refused: if holder.is_some() {
            Some("A job holds this lane")
        } else if status != Status::Idle {
            Some("The lane is not up")
        } else if !setup.mysqladmin {
            Some("TEAM_RDB_MYSQLADMIN is not set")
        } else {
            None
        },
        holder,
    }
}

pub struct Lanes {
    host: Arc<dyn Host>,
    inner: Mutex<Inner>,
}

impl Lanes {
    pub fn new(host: Arc<dyn Host>) -> Arc<Self> {
        Arc::new(Self {
            host,
            inner: Mutex::default(),
        })
    }

    /// Never held while a file, a socket or a process is touched.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The last poll.
    pub fn snapshot(&self) -> Snapshot {
        self.lock().snapshot.clone()
    }

    /// A snapshot a page test draws.
    #[cfg(test)]
    pub(crate) fn set_snapshot(&self, snapshot: Snapshot) {
        self.lock().snapshot = snapshot;
    }

    /// A page is showing the lanes: keep polling.
    pub fn viewed(&self, now: Secs) {
        self.lock().viewed = Some(now);
    }

    fn setup(&self) -> Result<(PathBuf, Setup), String> {
        let gate = self.host.gate().ok_or("lanes are off in this run")?;
        let file = self.host.config_file().ok_or("no team-setup.env")?;
        let text = std::fs::read_to_string(&file)
            .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        Ok((gate, parse_setup(&text)?))
    }

    /// Called every second by the poller thread. Polls every 5 s, and only while a real-DB job runs or waits, a page
    /// shows the lanes or a start of ours is under way; then starts a lane early when a queued job will need one.
    pub fn tick(self: &Arc<Self>, s: &AppState, now: Secs) {
        let demand = Demand::read(s);
        {
            let mut g = self.lock();
            let wanted = !demand.queued.is_empty()
                || !demand.running.is_empty()
                || g.viewed.is_some_and(|v| now - v < VIEW_SECS)
                || g.slots.iter().any(|l| l.starting.is_some());
            if !wanted || g.polled.is_some_and(|p| now - p < POLL_SECS) {
                return;
            }
            g.polled = Some(now);
        }
        self.poll(&demand, now);
        if demand.prewarm {
            self.prewarm(&demand, now);
        }
    }

    fn poll(&self, demand: &Demand, now: Secs) {
        let (gate, setup) = match self.setup() {
            Ok(x) => x,
            Err(e) => {
                let mut g = self.lock();
                g.snapshot = Snapshot {
                    error: Some(e),
                    ..Snapshot::default()
                };
                return;
            }
        };
        let seen: Vec<_> = setup
            .ports
            .iter()
            .enumerate()
            .map(|(i, &(mysql, _))| {
                let port = self.host.probe(mysql, &setup.version);
                let server = (port == Port::Lane)
                    .then(|| self.host.mysqld(mysql))
                    .flatten();
                let used = read_trimmed(&gate.join(format!(".rdb-used-{}", NAMES[i])))
                    .parse::<u64>()
                    .ok();
                (port, server, read_holder(&gate.join(LOCKS[i])), used)
            })
            .collect();
        let log = gate.join(".rdb-lanes.log");
        let events = read_events(&log);

        let mut g = self.lock();
        let inner = &mut *g;
        let lanes = seen
            .into_iter()
            .enumerate()
            .map(|(i, seen)| lane_view(i, &setup, seen, &mut inner.slots[i], demand, now))
            .collect();
        inner
            .prewarmed
            .retain(|t| demand.queued.iter().any(|q| q.0 == *t));
        inner.snapshot = Snapshot {
            lanes,
            events,
            error: None,
            waiting: demand.waiting,
            idle_min: setup.idle_min,
            log: Some(log),
            note: inner.snapshot.note.take(),
        };
    }

    /// One start per queued real-DB job at most, and only when no lane is free or already on its way.
    fn prewarm(self: &Arc<Self>, demand: &Demand, now: Secs) {
        let pick = {
            let g = self.lock();
            let lanes = &g.snapshot.lanes;
            if lanes
                .iter()
                .any(|l| matches!(l.status, Status::Idle | Status::Starting))
            {
                return;
            }
            let Some(job) = demand.queued.iter().find(|q| !g.prewarmed.contains(&q.0)) else {
                return;
            };
            let backing_off = |i: usize| {
                g.slots[i]
                    .failed
                    .as_ref()
                    .is_some_and(|&(at, _)| now - at < BACKOFF_SECS)
            };
            let Some(i) = (0..lanes.len()).find(|&i| lanes[i].can_start && !backing_off(i)) else {
                return;
            };
            (i, job.clone())
        };
        let (i, (ticket, requester)) = pick;
        let job = format!("{requester}, ticket {ticket} (queued)");
        if self.launch(i, Some(job), now) {
            self.lock().prewarmed.insert(ticket);
        }
    }

    /// The Start button. No file is read here (the UI thread): the start thread reports what is wrong with the setup.
    pub fn start(self: &Arc<Self>, lane: usize, now: Secs) -> Result<(), String> {
        if !self.launch(lane, None, now) {
            return Err("this lane is already starting".into());
        }
        Ok(())
    }

    /// Runs the starter on its own thread; false when a start of this lane already runs.
    fn launch(self: &Arc<Self>, i: usize, job: Option<String>, now: Secs) -> bool {
        let began = Instant::now();
        {
            let mut g = self.lock();
            if g.slots[i].starting.is_some() {
                return false;
            }
            g.slots[i].starting = Some((began, job));
            if let Some(l) = g.snapshot.lanes.get_mut(i) {
                l.status = Status::Starting;
                l.can_start = false;
            }
        }
        let this = Arc::clone(self);
        std::thread::spawn(move || this.run_start(i, began, now));
        true
    }

    fn run_start(&self, i: usize, began: Instant, now: Secs) {
        let result = self.setup().and_then(|(gate, setup)| {
            let Some(&(port, _)) = setup.ports.get(i).filter(|_| i < setup.scripts.len()) else {
                return Err("no start script for this lane (TEAM_RDB_LANE_SCRIPTS)".into());
            };
            match self.host.probe(port, &setup.version) {
                Port::Closed => {}
                // Up since the last poll: nothing to start.
                Port::Lane => return Ok(LOCK_BUSY),
                Port::Other => {
                    return Err(format!(
                        "port {port} answers, but not as MySQL {}",
                        setup.version
                    ))
                }
            }
            let log = setup.scripts.get(i).map(|s| {
                let log = windows_path(s).with_file_name("mysqld-lane.log");
                format!("; see {}", log.display())
            });
            match self.host.start(&gate.join(LOCKS[i]), i) {
                Ok(code @ (0 | LOCK_BUSY)) => Ok(code),
                Ok(code) => Err(format!(
                    "lane {} did not start (exit {code}){}",
                    NAMES[i],
                    log.unwrap_or_default()
                )),
                Err(e) => Err(e),
            }
        });
        let failed = {
            let mut g = self.lock();
            let slot = &mut g.slots[i];
            slot.starting = None;
            // The next tick polls at once.
            let failed = match result {
                Ok(0) => {
                    slot.failed = None;
                    slot.start_secs.push_back(began.elapsed().as_secs());
                    if slot.start_secs.len() > 5 {
                        slot.start_secs.pop_front();
                    }
                    None
                }
                // Somebody else took the lane first: nothing failed.
                Ok(_) => None,
                Err(e) => {
                    slot.failed = Some((now + began.elapsed().as_secs_f64(), e.clone()));
                    Some(e)
                }
            };
            g.polled = None;
            failed
        };
        if let Some(e) = failed {
            eprintln!("testdeck: {e}");
            self.host
                .toast(&format!("Lane {} did not start", NAMES[i]), &e);
        }
    }

    /// The Stop button. Refused while a job holds the lane or when the port is not a lane's MySQL. The lane's last use
    /// is dated back past the idle limit and the script's own idle stop runs: it takes the lane lock (so a run that
    /// came first keeps the lane) and asks the server to shut down. All of it runs on its own thread, so the UI thread
    /// reads no file; a refusal or failure shows as the lanes' note.
    pub fn stop(self: &Arc<Self>, lane: usize) {
        self.lock().snapshot.note = None;
        let this = Arc::clone(self);
        std::thread::spawn(move || {
            let name = NAMES[lane];
            let result = (|| {
                let (gate, setup) = this.setup()?;
                let Some(&(port, _)) = setup.ports.get(lane) else {
                    return Err("no such lane".into());
                };
                if gate.join(LOCKS[lane]).exists() {
                    return Err("A job holds this lane".into());
                }
                if !setup.mysqladmin {
                    return Err("TEAM_RDB_MYSQLADMIN is not set".into());
                }
                if this.host.probe(port, &setup.version) != Port::Lane {
                    return Err(format!(
                        "port {port} does not answer as MySQL {}",
                        setup.version
                    ));
                }
                let used = unix_now().saturating_sub(setup.idle_min * 60 + 1);
                std::fs::write(gate.join(format!(".rdb-used-{name}")), format!("{used}\n"))
                    .map_err(|e| e.to_string())?;
                let code = this.host.stop_idle()?;
                if this.host.probe(port, &setup.version) != Port::Closed {
                    return Err(format!(
                        "it still answers (stop-idle exit {code}); a job may have taken it"
                    ));
                }
                Ok(())
            })();
            let mut g = this.lock();
            g.snapshot.note = result
                .err()
                .map(|e| format!("Lane {name} was not stopped: {e}"));
            g.polled = None;
        });
    }
}

/// The broker's lane poller: its own thread, so no probe or file read runs on the UI or the async workers.
pub fn spawn_poller(shared: crate::state::Shared) {
    std::thread::spawn(move || loop {
        shared.lanes.clone().tick(&shared, shared.now());
        std::thread::sleep(Duration::from_secs(1));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::scheduler::{Kind, Request};
    use crate::state::{Deps, Shared};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, Ordering};

    const SETUP: &str = r#"
# comment
export TEAM_RDB_LANES="13308:16380 13309:16381"
TEAM_RDB_LANE_SCRIPTS="/d/lanes/a/start.sh /d/lanes/b/start.sh"
TEAM_RDB_MYSQLADMIN='C:/mysql/bin/mysqladmin.exe'
TEAM_RDB_IDLE_MIN=20 # minutes
"#;

    struct Fake {
        gate: PathBuf,
        ports: Mutex<HashMap<u16, Port>>,
        /// Exit code of the next starts.
        exit: Mutex<i32>,
        cpu: Mutex<f64>,
        calls: Mutex<Vec<String>>,
    }

    impl Host for Fake {
        fn gate(&self) -> Option<PathBuf> {
            Some(self.gate.clone())
        }
        fn probe(&self, port: u16, _version: &str) -> Port {
            *self
                .ports
                .lock()
                .unwrap()
                .get(&port)
                .unwrap_or(&Port::Closed)
        }
        fn mysqld(&self, port: u16) -> Option<Mysqld> {
            Some(Mysqld {
                pid: u32::from(port),
                cpu_secs: *self.cpu.lock().unwrap(),
                ram_bytes: 780 << 20,
                up_secs: 60,
            })
        }
        fn start(&self, lock: &Path, lane: usize) -> Result<i32, String> {
            let name = lock.file_name().unwrap().to_string_lossy().into_owned();
            self.calls
                .lock()
                .unwrap()
                .push(format!("start {lane} {name}"));
            let code = *self.exit.lock().unwrap();
            if code == 0 {
                let port = 13308 + lane as u16;
                self.ports.lock().unwrap().insert(port, Port::Lane);
            }
            Ok(code)
        }
        fn stop_idle(&self) -> Result<i32, String> {
            let used = read_trimmed(&self.gate.join(".rdb-used-A"));
            let age = unix_now() - used.parse::<u64>().unwrap();
            self.calls
                .lock()
                .unwrap()
                .push(format!("stop-idle idle={}", age > 20 * 60));
            self.ports.lock().unwrap().insert(13308, Port::Closed);
            Ok(0)
        }
        fn toast(&self, title: &str, _body: &str) {
            self.calls.lock().unwrap().push(format!("toast {title}"));
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("td-lanes-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.gate);
        }
    }

    fn setup(tag: &str) -> (Shared, Arc<Fake>) {
        let gate = scratch(tag);
        std::fs::write(gate.join("team-setup.env"), SETUP).unwrap();
        let fake = Arc::new(Fake {
            gate: gate.clone(),
            ports: Mutex::default(),
            exit: Mutex::new(0),
            cpu: Mutex::new(0.0),
            calls: Mutex::default(),
        });
        let mut deps = Deps::fake();
        deps.lanes = fake.clone();
        let config = Config {
            mirror_dir: gate.join("slots").to_string_lossy().into_owned(),
            ..Config::default()
        };
        (AppState::new(config, None, deps), fake)
    }

    fn rdb_job(rdb: bool) -> Request {
        Request {
            kind: Kind::Jest,
            cwd: String::new(),
            command: "jest".into(),
            requester: "wB472".into(),
            priority: 0,
            log_glob: None,
            shell_pid: None,
            win_pid: None,
            requeue_ok: false,
            requeue_of: None,
            suites: None,
            max_workers: Some(1),
            label: None,
            rdb,
            pid_start: None,
        }
    }

    /// A job that stays in the queue: the queue is held by a job of an old script that owns the whole PC.
    fn queue_job(s: &Shared, rdb: bool) -> Ticket {
        s.lock().foreign_busy = crate::mirror::FOREIGN_EXCL_WEIGHT;
        let t = s.acquire(rdb_job(rdb));
        assert_eq!(s.lock().sched.queue.len(), 1, "the job must wait");
        t
    }

    /// Waits until no start runs and the fake saw `n` calls.
    fn settle(s: &Shared, fake: &Fake, n: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let calls = fake.calls.lock().unwrap().clone();
            if calls.len() >= n && s.lanes.lock().slots.iter().all(|l| l.starting.is_none()) {
                return calls;
            }
            assert!(Instant::now() < deadline, "calls so far: {calls:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn e10_lanes_come_from_team_setup_env_and_bad_lists_are_refused() {
        let c = parse_setup(SETUP).unwrap();
        assert_eq!(c.ports, [(13308, 16380), (13309, 16381)]);
        assert_eq!(c.scripts, ["/d/lanes/a/start.sh", "/d/lanes/b/start.sh"]);
        assert_eq!(
            (c.idle_min, c.version.as_str(), c.mysqladmin),
            (20, "9.7", true)
        );
        for bad in [
            "TEAM_RDB_LANES=\"3306:6380\"",
            "TEAM_RDB_LANES=\"3308\"",
            "#TEAM_RDB_LANES=\"3308:6380\"",
        ] {
            assert!(parse_setup(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn e10_no_lane_starts_with_testdeck_only_for_a_queued_real_db_job() {
        let (s, fake) = setup("never");
        s.lanes.tick(&s, 0.0);
        s.lanes.viewed(10.0);
        s.lanes.tick(&s, 10.0);
        assert_eq!(s.lanes.snapshot().lanes[0].status, Status::Down);
        queue_job(&s, false);
        s.lanes.viewed(20.0);
        s.lanes.tick(&s, 20.0);
        // A start would have marked its lane before tick returned.
        assert_eq!(s.lanes.snapshot().lanes[0].status, Status::Down);
        assert!(fake.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn e10_the_poller_rests_without_a_real_db_job_or_an_open_page() {
        let (s, _fake) = setup("rest");
        s.lanes.tick(&s, 0.0);
        assert!(s.lanes.snapshot().lanes.is_empty());
        s.lanes.viewed(1.0);
        s.lanes.tick(&s, 1.0);
        assert_eq!(s.lanes.snapshot().lanes.len(), 2);
    }

    #[test]
    fn e10_a_queued_real_db_job_prewarms_one_lane_once() {
        let (s, fake) = setup("prewarm");
        // A run holds lane A while its server is down.
        std::fs::create_dir(fake.gate.join(".rdb-lock")).unwrap();
        std::fs::write(fake.gate.join(".rdb-lock/cmd"), "x: jest").unwrap();
        queue_job(&s, true);
        s.lanes.tick(&s, 0.0);
        assert_eq!(settle(&s, &fake, 1), ["start 1 .rdb-lock-b"]);
        // Lane B is up and free: nothing more, also after it is stopped again for the same ticket.
        s.lanes.tick(&s, 10.0);
        assert_eq!(s.lanes.snapshot().lanes[1].status, Status::Idle);
        fake.ports.lock().unwrap().clear();
        s.lanes.tick(&s, 20.0);
        assert_eq!(s.lanes.snapshot().lanes[1].status, Status::Down);
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn e10_the_early_start_can_be_turned_off_and_a_paused_queue_starts_nothing() {
        for paused in [false, true] {
            let (s, fake) = setup("off");
            queue_job(&s, true);
            {
                let mut c = s.lock();
                c.sched.paused = paused;
                c.config.lane_prewarm = paused;
            }
            s.lanes.tick(&s, 0.0);
            assert_eq!(s.lanes.snapshot().lanes[0].status, Status::Down);
            assert!(fake.calls.lock().unwrap().is_empty(), "paused {paused}");
        }
    }

    #[test]
    fn e10_a_failed_start_toasts_once_backs_off_and_names_the_log() {
        let (s, fake) = setup("fail");
        *fake.exit.lock().unwrap() = 1;
        queue_job(&s, true);
        s.lanes.tick(&s, 0.0);
        assert_eq!(
            settle(&s, &fake, 2),
            ["start 0 .rdb-lock", "toast Lane A did not start"]
        );
        s.lanes.tick(&s, 10.0);
        let lane = s.lanes.snapshot().lanes[0].clone();
        assert_eq!(lane.status, Status::Failed);
        assert!(lane.failure.unwrap().contains("mysqld-lane.log"));
        // The same ticket never loops; a new one uses another lane while A backs off.
        s.lock().sched.queue[0].ticket = 99;
        s.lanes.tick(&s, 20.0);
        assert_eq!(settle(&s, &fake, 4)[2], "start 1 .rdb-lock-b");
        // After the back-off lane A is tried again.
        s.lock().sched.queue[0].ticket = 100;
        s.lanes.tick(&s, 400.0);
        assert_eq!(settle(&s, &fake, 6)[4], "start 0 .rdb-lock");
    }

    #[test]
    fn e10_a_lane_shows_mysqld_cpu_ram_countdown_holder_and_events() {
        let (s, fake) = setup("show");
        let gate = &fake.gate;
        fake.ports.lock().unwrap().insert(13308, Port::Lane);
        fake.ports.lock().unwrap().insert(13309, Port::Lane);
        std::fs::write(gate.join(".rdb-used-A"), format!("{}\n", unix_now() - 60)).unwrap();
        std::fs::create_dir(gate.join(".rdb-lock-b")).unwrap();
        std::fs::write(gate.join(".rdb-lock-b/cmd"), "x: jest").unwrap();
        std::fs::write(
            gate.join(".rdb-lanes.log"),
            "2026-11-29T13:08:44Z started lane A on demand\r\n\
             2026-11-29T13:31:49Z stopped lane D (MySQL :3311) after 15 min without a run\n",
        )
        .unwrap();
        let t = s.acquire(rdb_job(true));
        assert!(s.started(t, None, None, Some("lane-wait"), None));
        s.lanes.tick(&s, 0.0);
        assert_eq!(s.lanes.snapshot().waiting, 1);
        assert!(s.started(t, None, None, Some("run"), Some("B")));
        *fake.cpu.lock().unwrap() = 5.0;
        s.lanes.tick(&s, 10.0);
        let snap = s.lanes.snapshot();
        let (a, b) = (&snap.lanes[0], &snap.lanes[1]);
        let server = a.mysqld.as_ref().unwrap();
        assert_eq!((server.cores, server.ram_mb), (Some(0.5), 780.0));
        assert_eq!(a.cpu_history, [0.5]);
        let stops = a.stops_in_secs.unwrap();
        assert!((1100..=1140).contains(&stops), "{stops}");
        assert_eq!((a.status, a.stop_refused), (Status::Idle, None));
        assert_eq!(
            (b.status, b.stop_refused),
            (Status::Held, Some("A job holds this lane"))
        );
        let h = b.holder.as_ref().unwrap();
        assert_eq!((h.ticket, h.requester.as_deref()), (Some(t), Some("wB472")));
        assert_eq!(snap.events.len(), 2);
        assert_eq!(snap.events[0].lane, Some('D'));
        assert!(snap.events[1].text.starts_with("started lane A"));
        // The script's ticket file wins over the reported lane.
        std::fs::write(gate.join(".rdb-lock-b/ticket"), "77\n").unwrap();
        s.lanes.tick(&s, 20.0);
        assert_eq!(
            s.lanes.snapshot().lanes[1].holder.as_ref().unwrap().ticket,
            Some(77)
        );
    }

    #[test]
    fn e10_stop_is_refused_while_held_or_foreign_and_otherwise_uses_the_idle_stop() {
        let (s, fake) = setup("stop");
        fake.ports.lock().unwrap().insert(13308, Port::Lane);
        std::fs::create_dir(fake.gate.join(".rdb-lock")).unwrap();
        let note = |part: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !s.lanes.snapshot().note.is_some_and(|n| n.contains(part)) {
                assert!(Instant::now() < deadline, "no note with {part}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        s.lanes.stop(0);
        note("A job holds this lane");
        assert!(!fake.gate.join(".rdb-used-A").exists());
        std::fs::remove_dir(fake.gate.join(".rdb-lock")).unwrap();
        fake.ports.lock().unwrap().insert(13308, Port::Other);
        s.lanes.stop(0);
        note("does not answer as MySQL");
        assert!(fake.calls.lock().unwrap().is_empty());
        fake.ports.lock().unwrap().insert(13308, Port::Lane);
        s.lanes.stop(0);
        assert_eq!(settle(&s, &fake, 1), ["stop-idle idle=true"]);
    }

    #[test]
    fn e10_start_refuses_a_foreign_server_a_running_lane_and_a_lane_without_script() {
        let (s, fake) = setup("start");
        // The setup is read on the start's own thread, so what is wrong with it comes as a toast.
        s.lanes.start(2, 0.0).unwrap();
        assert_eq!(settle(&s, &fake, 1), ["toast Lane C did not start"]);
        fake.calls.lock().unwrap().clear();
        fake.ports.lock().unwrap().insert(13308, Port::Lane);
        s.lanes.start(0, 0.0).unwrap();
        assert!(settle(&s, &fake, 0).is_empty());
        fake.ports.lock().unwrap().insert(13309, Port::Other);
        s.lanes.start(1, 0.0).unwrap();
        assert_eq!(settle(&s, &fake, 1), ["toast Lane B did not start"]);
        // Without mysqladmin the script cannot stop a lane.
        let text = SETUP.replace("TEAM_RDB_MYSQLADMIN", "#");
        std::fs::write(fake.gate.join("team-setup.env"), text).unwrap();
        s.lanes.stop(0);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !s
            .lanes
            .snapshot()
            .note
            .is_some_and(|n| n.contains("TEAM_RDB_MYSQLADMIN"))
        {
            assert!(Instant::now() < deadline, "no note about mysqladmin");
            std::thread::sleep(Duration::from_millis(5));
        }
        s.lanes.tick(&s, 100.0);
        assert!(s.lanes.snapshot().lanes.is_empty(), "no job, no page");
        s.lanes.viewed(100.0);
        s.lanes.tick(&s, 100.0);
        let lane = s.lanes.snapshot().lanes[0].clone();
        assert_eq!(lane.stop_refused, Some("TEAM_RDB_MYSQLADMIN is not set"));
    }

    #[test]
    fn the_probe_accepts_only_a_greeting_of_the_lane_version() {
        use std::io::Write;
        for (version, wanted) in [("9.7.1", Port::Lane), ("8.4.0", Port::Other)] {
            let l = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = l.local_addr().unwrap().port();
            let t = std::thread::spawn(move || {
                let (mut c, _) = l.accept().unwrap();
                let mut g = vec![20, 0, 0, 0, 10];
                g.extend_from_slice(version.as_bytes());
                g.push(0);
                c.write_all(&g).unwrap();
            });
            assert_eq!(probe(port, "9.7"), wanted, "{version}");
            t.join().unwrap();
        }
    }

    /// The real wrapper against a stand-in script in a temp folder: no lane is touched.
    #[test]
    fn e10_the_starter_runs_under_the_lane_lock_and_then_starts_the_watcher() {
        if crate::scripts::git_bash().is_none() {
            return;
        }
        let d = scratch("wrapper");
        let _scratch_d = crate::mirror::Scratch(d.clone());
        let script = d.join("lanes-idle.sh");
        std::fs::write(
            &script,
            "d=$(dirname \"$0\")\n\
             echo \"$* lock=$(cat \"$d/.rdb-lock/cmd\") pid=$(grep -c . \"$d/.rdb-lock/pid\")\" >> \"$d/calls\"\n\
             [ \"$2\" != 1 ]\n",
        )
        .unwrap();
        let lock = d.join(".rdb-lock");
        assert_eq!(start_with(&script, &lock, 0), Ok(0));
        assert!(!lock.exists());
        assert_eq!(
            read_trimmed(&d.join("calls")),
            "start 0 lock=testdeck start pid=1\nwatch lock=testdeck start pid=1"
        );
        // A failed start: no watcher, lock removed.
        assert_eq!(start_with(&script, &lock, 1), Ok(1));
        assert!(!lock.exists());
        // A held lane: nothing runs and the holder's lock stays.
        std::fs::create_dir(&lock).unwrap();
        assert_eq!(start_with(&script, &lock, 0), Ok(LOCK_BUSY));
        assert!(lock.exists());
        assert_eq!(read_trimmed(&d.join("calls")).lines().count(), 3);
    }
}
