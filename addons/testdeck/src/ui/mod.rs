//! The Testdeck pages. Each frame copies what it draws out of the core in one short lock (`Snapshot`) and draws from
//! the copy. A frame is asked for on a state change, once a second while a job runs or waits or a lane starts, and every
//! five seconds (the lane poll) while an idle Overview or DB lanes page shows. An idle Cleanup page wakes for its
//! next scan.
mod ai;
mod cleanup;
mod disk;
mod lanes;
mod lists;
mod orphans;
mod overview;
mod rail;
mod settings;
mod theme;

use crate::config::Config;
use crate::history::History;
use crate::progress::JobProgress;
use crate::scheduler::{Kind, Ticket};
use crate::state::{CacheStats, Done, JobLoad, Leftover, LoadPoint, Shared};
use egui::RichText;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// The page indexes, in `crate::PAGES` order.
const OVERVIEW_PAGE: usize = 0;
const LANES_PAGE: usize = 1;
const CLEANUP_PAGE: usize = 2;
const SETTINGS_PAGE: usize = 3;
/// How often an idle live page redraws: the rate of the lane poll.
const IDLE_REPAINT: Duration = Duration::from_secs(5);

pub(crate) struct RunRow {
    pub ticket: Ticket,
    pub kind: Kind,
    pub requester: String,
    pub command: String,
    /// What the work is called: the client's label, else the first test path of the command.
    pub label: String,
    pub workers: u32,
    pub elapsed: f64,
    /// From the job object; None until the first sample.
    pub load: Option<JobLoad>,
    /// Average duration of this work in history.
    pub expected_secs: Option<f64>,
    pub stalled: bool,
    /// What the client reported: "lane-wait", "lane-start", "run".
    pub phase: Option<String>,
    pub lane: Option<String>,
}

pub(crate) struct QueueRow {
    pub ticket: Ticket,
    pub kind: Kind,
    pub requester: String,
    pub command: String,
    pub label: String,
    pub rdb: bool,
    pub waited: f64,
    /// Why it has not started, in plain words.
    pub why: String,
}

pub(crate) struct Snapshot {
    /// The broker clock, and the same instant as unix seconds.
    pub now: f64,
    pub now_unix: f64,
    pub running: Vec<RunRow>,
    pub queue: Vec<QueueRow>,
    /// Suite progress of the running jest jobs.
    pub progress: HashMap<Ticket, JobProgress>,
    pub leftovers: Vec<Leftover>,
    pub paused: bool,
    /// Manual toggle or auto-detected.
    pub user_mode: bool,
    pub user_manual: bool,
    pub idle_secs: Option<u64>,
    pub foreign_busy: u32,
    pub cores_usable: u32,
    pub cores_owner: u32,
    /// Cores the whole PC keeps busy (10 s average).
    pub cpu_busy: f32,
    pub ram_free_gb: f32,
    pub ram_total_gb: f32,
    /// The other programs by group, agents first.
    pub others: Vec<crate::others::Group>,
    pub points: Vec<LoadPoint>,
    pub ribbon: Vec<Done>,
    pub guard_log: Vec<(u32, String)>,
    pub cache: CacheStats,
    pub lanes: crate::lanes::Snapshot,
    pub config: Config,
    /// Local minutes of the day of the last request a script sent.
    pub script_seen: Option<u32>,
    /// The last automatic `jt-*` cleanup: (local minutes, folders, bytes).
    pub jt_cleaned: Option<(u32, usize, u64)>,
    /// The gate waiting for Allow / Later, with its requester.
    pub gate_asking: Option<(Ticket, String)>,
}

/// What the pages need: the core and the history.
pub(crate) struct Hub {
    pub shared: Shared,
    pub history: Arc<History>,
}

fn label_of(req: &crate::scheduler::Request) -> String {
    let label = crate::history::label_of(req.label.as_deref(), &req.command, req.suites);
    strip_gate_script(&label).to_string()
}

impl Hub {
    pub fn snapshot(&self) -> Snapshot {
        let shared = &self.shared;
        let now = shared.now();
        let gate_asking = shared.gate_asking();
        let lanes = shared.lanes.snapshot();
        let c = shared.lock();
        let running = c
            .sched
            .running
            .iter()
            .map(|r| RunRow {
                ticket: r.ticket,
                kind: r.req.kind,
                requester: r.req.requester.clone(),
                command: r.req.command.clone(),
                label: label_of(&r.req),
                workers: r.workers,
                elapsed: (now - r.granted_at).max(0.0),
                load: c.load.per_ticket.get(&r.ticket).copied(),
                expected_secs: c.expected_secs(&r.req),
                stalled: r.stalled,
                phase: r.phase.clone(),
                lane: r.lane.clone(),
            })
            .collect();
        let queue = c
            .sched
            .queue
            .iter()
            .map(|q| QueueRow {
                ticket: q.ticket,
                kind: q.req.kind,
                requester: q.req.requester.clone(),
                command: q.req.command.clone(),
                label: label_of(&q.req),
                rdb: crate::history::is_rdb(q.req.rdb, &q.req.command),
                waited: (now - q.enqueued_at).max(0.0),
                why: q.why.clone(),
            })
            .collect();
        let capacity = c.capacity(now);
        Snapshot {
            now,
            now_unix: shared.to_unix(now),
            running,
            queue,
            progress: c.progress.clone(),
            leftovers: c.leftovers().cloned().collect(),
            paused: c.sched.paused,
            user_mode: c.user_mode(),
            user_manual: c.user_mode_manual,
            idle_secs: c.idle_secs,
            foreign_busy: c.foreign_busy,
            cores_usable: capacity.cores_usable,
            cores_owner: capacity.cores_owner,
            cpu_busy: c.load.cpu_avg / 100.0 * c.cores as f32,
            ram_free_gb: c.load.ram_free_gb,
            ram_total_gb: c.load.ram_total_gb,
            others: c.load.others.clone(),
            points: c.load.history.iter().copied().collect(),
            ribbon: c.ribbon.iter().cloned().collect(),
            guard_log: c.guard_log.iter().cloned().collect(),
            cache: c.cache_stats,
            lanes,
            config: c.config.clone(),
            script_seen: c.script_seen,
            jt_cleaned: c.jt_cleaned,
            gate_asking,
        }
    }
}

pub struct TestdeckApp {
    hub: Arc<Hub>,
    /// A page change the page itself asked for (the Overview opens DB lanes), for the host to follow.
    go_to: Option<usize>,
    overview: overview::State,
    settings: settings::State,
    orphans: orphans::State,
    disk: disk::State,
    lanes: lanes::State,
}

impl TestdeckApp {
    pub fn new(shared: Shared, history: Arc<History>) -> Self {
        Self {
            hub: Arc::new(Hub { shared, history }),
            go_to: None,
            overview: overview::State::default(),
            settings: settings::State::default(),
            orphans: orphans::State::default(),
            disk: disk::State::default(),
            lanes: lanes::State::default(),
        }
    }

    /// The page index the page asked to move to since the last call.
    pub fn take_page(&mut self) -> Option<usize> {
        self.go_to.take()
    }

    /// Page `page` (an index into `crate::PAGES`), under the broker's error when there is one.
    pub fn show(&mut self, ui: &mut egui::Ui, page: usize, broker_error: Option<&str>) {
        let hub = Arc::clone(&self.hub);
        let shared = &hub.shared;
        *shared.ui_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ui.ctx().clone());
        let live = page == OVERVIEW_PAGE || page == LANES_PAGE;
        if live {
            shared.lanes.viewed(shared.now());
        }
        // A click changes state this frame's copy does not have yet (Ignore, Stop): draw once more.
        if ui.input(|i| i.pointer.any_released()) {
            ui.ctx().request_repaint();
        }
        if page != SETTINGS_PAGE {
            settings::leave(&mut self.settings, shared);
        }
        let snap = hub.snapshot();
        let starting = |l: &crate::lanes::Lane| l.status == crate::lanes::Status::Starting;
        if !snap.running.is_empty()
            || !snap.queue.is_empty()
            || (live && snap.lanes.lanes.iter().any(starting))
        {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        } else if live {
            ui.ctx().request_repaint_after(IDLE_REPAINT);
        }

        if let Some(e) = broker_error {
            ui.label(RichText::new(e).color(theme::RED));
        }
        match page {
            OVERVIEW_PAGE => {
                if overview::show(ui, &mut self.overview, &snap, shared) {
                    self.go_to = Some(LANES_PAGE);
                    ui.ctx().request_repaint();
                }
            }
            LANES_PAGE => lanes::show(ui, &mut self.lanes, &snap, shared),
            CLEANUP_PAGE => {
                if cleanup::show(
                    ui,
                    &mut self.orphans,
                    &mut self.disk,
                    &snap,
                    shared,
                    &hub.history,
                ) {
                    self.go_to = Some(SETTINGS_PAGE);
                    ui.ctx().request_repaint();
                }
            }
            _ => settings::show(ui, &mut self.settings, &snap, shared),
        }
    }
}

/// The host drops the page state when it shows something else (`suspend`): an edit in it is saved first.
impl Drop for TestdeckApp {
    fn drop(&mut self) {
        settings::leave(&mut self.settings, &self.hub.shared);
    }
}

/// A page's name and what it is for.
fn page_header(ui: &mut egui::Ui, title: &str, about: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        ui.heading(title);
        ui.label(RichText::new(about).color(theme::TEXT2));
    });
    ui.add_space(8.0);
}

/// The next frame of a page that scans in the background: in a second while a scan runs, else when the next one is
/// due.
fn wake_for_scan(ui: &egui::Ui, busy: bool, last: Option<std::time::Instant>, every: Duration) {
    let second = Duration::from_secs(1);
    let wait = match last {
        Some(t) if !busy => every.saturating_sub(t.elapsed()).max(second),
        _ => second,
    };
    ui.ctx().request_repaint_after(wait);
}

/// "15:41" from local minutes after midnight.
fn hhmm(minutes: u32) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Applies the Toolboks look (fonts, text sizes, spacing, colours) the first time the add-on draws. The add-on runs in
/// its own process, so the host's own set-up does not reach it.
pub fn style_once(ctx: &egui::Context) {
    let id = egui::Id::NULL.with("toolboks-style-applied");
    if !ctx.data(|data| data.get_temp::<bool>(id)).unwrap_or(false) {
        toolboks_shared::ui::apply_style(ctx);
        ctx.data_mut(|data| data.insert_temp(id, true));
    }
}

/// Why Testdeck is not running, in place of the pages.
pub fn error_card(ui: &mut egui::Ui, text: &str) {
    theme::card().show(ui, |ui| {
        theme::title(ui, "Testdeck is not running");
        ui.label(RichText::new(text).color(theme::RED));
    });
}

/// "45s", "3m 05s", "1h 05m".
pub(crate) fn fmt_dur(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, (s % 3600) / 60),
    }
}

/// A running clock as the pages show it: "0:05", "12:00", "1:12:40".
pub(crate) fn clock(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s % 3600 / 60, s % 60),
    }
}

/// The command without its gate script prefix: `bash /c/Users/x/.claude/gate/jt.sh --rdb a.test.ts` shows as
/// `--rdb a.test.ts`, so cards that all start the same way tell apart. Other text comes back as it is.
pub(crate) fn strip_gate_script(text: &str) -> &str {
    for script in ["jt.sh ", "heavy.sh "] {
        let Some(i) = text.find(script) else { continue };
        let (before, after) = (&text[..i], text[i + script.len()..].trim_start());
        // The script path, behind at most `timeout 120 bash <path>`: a longer lead-in means jt.sh is only mentioned.
        let path_end = before.is_empty()
            || before.ends_with(['/', '\\'])
            || before.trim_end().ends_with("bash");
        if path_end && before.split_whitespace().count() <= 4 && !after.is_empty() {
            return after;
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{
        clock, strip_gate_script, TestdeckApp, CLEANUP_PAGE, LANES_PAGE, OVERVIEW_PAGE,
        SETTINGS_PAGE,
    };
    use crate::lanes::{Lane, Status};
    use crate::scheduler::{Kind, Queued, Request, Running};
    use crate::state::{AppState, Deps, Done, JobLoad, Leftover, Outcome, Shared};
    use std::sync::Arc;
    use std::time::Duration;

    fn request(kind: Kind, requester: &str, command: &str) -> Request {
        serde_json::from_value(serde_json::json!({
            "kind": kind, "cwd": "", "command": command, "requester": requester, "priority": 0
        }))
        .unwrap()
    }

    /// An app on an empty broker with no history file.
    fn app() -> (TestdeckApp, Shared) {
        app_with(Deps::fake())
    }

    fn app_with(deps: Deps) -> (TestdeckApp, Shared) {
        let config = crate::config::Config {
            mirror_dir: crate::mirror::scratch_dir("ui"),
            ..Default::default()
        };
        let shared = AppState::new(config, None, deps);
        let history = crate::history::History::open(std::path::Path::new(":memory:")).unwrap();
        (TestdeckApp::new(shared.clone(), Arc::new(history)), shared)
    }

    fn lane(name: &'static str, status: Status) -> Lane {
        Lane {
            name,
            mysql_port: 3308,
            redis_port: 6380,
            status,
            holder: None,
            mysqld: Some(crate::lanes::Server {
                pid: 1,
                cores: Some(0.4),
                ram_mb: 780.0,
                up_secs: 4360,
            }),
            cpu_history: vec![0.1, 0.4],
            used_unix: None,
            stops_in_secs: Some(660),
            starting_secs: None,
            started_for: None,
            usual_start_secs: None,
            failure: None,
            log: None,
            can_start: false,
            stop_refused: Some("A job holds this lane"),
        }
    }

    /// One running job with its sample, one waiting job, a leftover, a finished job and one lane with an event.
    fn busy(shared: &Shared) {
        shared.lanes.set_snapshot(crate::lanes::Snapshot {
            lanes: vec![lane("A", Status::Idle)],
            events: vec![crate::lanes::Event {
                time: "15:21".into(),
                lane: Some('A'),
                text: "lane A started".into(),
            }],
            ..Default::default()
        });
        let mut c = shared.lock();
        c.sched.running.push(Running {
            ticket: 873,
            req: request(Kind::Jest, "wB471", "jt.sh meta/"),
            workers: 8,
            granted_at: 0.0,
            last_heartbeat: 0.0,
            below_normal: false,
            stalled: false,
            cpu_mask: 0,
            used_cores: None,
            ram_gb: 0.0,
            phase: None,
            lane: None,
            run_since: None,
        });
        c.load.per_ticket.insert(
            873,
            JobLoad {
                cpu: 6.2,
                ram_mb: 3174.0,
                ..Default::default()
            },
        );
        c.sched.queue.push(Queued {
            ticket: 882,
            req: request(Kind::Build, "wB470", "npx next build"),
            seq: 1,
            enqueued_at: 0.0,
            last_poll: 0.0,
            why: "Needs 3.0 GB free above the reserve; 2.8 GB is free.".into(),
        });
        c.load.others = vec![
            crate::others::Group {
                name: "Claude".into(),
                cores: 1.5,
                ram_gb: 2.5,
            },
            crate::others::Group {
                name: "msedge".into(),
                cores: 0.7,
                ram_gb: 3.5,
            },
            crate::others::Group {
                name: "Everything else".into(),
                cores: 0.3,
                ram_gb: 1.2,
            },
        ];
        c.ended.push(Leftover {
            ticket: 849,
            requester: "wB466".into(),
            command: "jt.sh a".into(),
            win_pid: None,
            ended_at: 0.0,
            reason: crate::scheduler::EndReason::Released,
            listed: true,
            ignored: false,
            processes: 3,
            ram_mb: 1434.0,
            client_alive: false,
        });
        c.push_done(Done {
            start: 0.0,
            end: 0.0,
            requester: "wB466".into(),
            label: "real-db/x".into(),
            outcome: Outcome::Failed,
        });
        c.cache_stats.hits = 14;
        c.cache_stats.joined = 6;
        c.cache_stats.misses = 20;
    }

    /// Draws `page` headless until egui's own first-frame passes are over: every text drawn, and the delay of the
    /// next frame the page asked for.
    fn draw(
        app: &mut TestdeckApp,
        ctx: &egui::Context,
        page: usize,
        width: f32,
    ) -> (String, Duration) {
        fn texts(shape: &egui::Shape, width: f32, out: &mut String) {
            match shape {
                egui::Shape::Text(t) => {
                    let right = t.pos.x + t.galley.rect.right();
                    assert!(
                        right <= width + 1.0,
                        "{:?} runs past {width}: {right}",
                        t.galley.text()
                    );
                    out.push_str(t.galley.text());
                    out.push('\n');
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| texts(s, width, out)),
                _ => {}
            }
        }
        let mut last = None;
        for frame in 0..8 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 6000.0),
                )),
                time: Some(f64::from(frame) * 10.0),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| app.show(ui, page, None));
            // No renderer here: the font textures are dropped on purpose.
            output.textures_delta.clear();
            last = Some(output);
        }
        let output = last.unwrap();
        let mut all = String::new();
        for clipped in &output.shapes {
            texts(&clipped.shape, width, &mut all);
        }
        let delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        (all, delay)
    }

    #[track_caller]
    fn has(drawn: &str, words: &[&str]) {
        for w in words {
            assert!(drawn.contains(w), "{w:?} is not drawn:\n{drawn}");
        }
    }

    #[test]
    fn the_four_pages_are_the_sidebar() {
        assert_eq!(
            crate::PAGES,
            ["Overview", "DB lanes", "Cleanup", "Settings"]
        );
    }

    /// A scratch temp folder with one jest cache and one young run folder, and a scratch `.claude` with one script:
    /// the two pages never read the real ones in a test.
    fn scratch(app: &mut TestdeckApp, tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("td-ui-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for folder in ["temp/jest_cache", &format!("temp/jt-4000000000-{now}")] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
            std::fs::write(dir.join(folder).join("f"), [0u8; 2048]).unwrap();
        }
        std::fs::create_dir_all(dir.join("claude/gate")).unwrap();
        std::fs::write(dir.join("claude/gate/jt.sh"), "x").unwrap();
        std::fs::write(dir.join("claude/gate/testdeck-client.sh"), "x").unwrap();
        app.disk.temp = Some(dir.join("temp"));
        app.settings.ai.dirs = Some(crate::scripts::Dirs {
            gate: dir.join("claude/gate"),
            claude: dir.join("claude"),
        });
        dir
    }

    /// Draws until `ready`: the background reads of a page have arrived.
    fn draw_when(
        app: &mut TestdeckApp,
        page: usize,
        width: f32,
        ready: fn(&TestdeckApp) -> bool,
    ) -> (String, Duration) {
        let ctx = egui::Context::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let drawn = draw(app, &ctx, page, width);
            if ready(app) {
                return draw(app, &ctx, page, width);
            }
            assert!(std::time::Instant::now() < deadline, "the read never ended");
            std::thread::yield_now();
            drop(drawn);
        }
    }

    #[test]
    fn the_cleanup_page_lists_leftovers_orphans_and_jest_folders() {
        let (mut app, shared) = app();
        let dir = scratch(&mut app, "cleanup");
        let _scratch_dir = crate::mirror::Scratch(dir.clone());
        busy(&shared);
        app.orphans.seed(vec![crate::orphans::Orphan {
            pid: 41288,
            name: "node.exe".into(),
            start_unix: 0,
            age_secs: 8045,
            cmd: "jest-worker/processChild.js".into(),
            ram_mb: 420.0,
            worktree: "wB461".into(),
        }]);
        assert!(!shared.lock().config.kill_leftovers, "off by default");
        for width in [1200.0, 420.0] {
            let drawn = draw_when(&mut app, CLEANUP_PAGE, width, |a| a.disk.ready()).0;
            has(
                &drawn,
                &[
                    "Cleanup",
                    "Leftovers",
                    "End leftovers 30 s after their job ends",
                    "849",
                    "wB466",
                    "ended",
                    "3 processes",
                    "1.4 GB",
                    "Kill",
                    "Ignore",
                    "Orphans",
                    "Scanned 15:41",
                    "Scan now",
                    "41288",
                    "node.exe",
                    "420 MB",
                    "2:14:05",
                    "wB461",
                    "Jest folders",
                    "of the 20 GB limit",
                    "Refresh",
                    "Clean up",
                    "jest caches 2 KB",
                    "jt-* run folders 2 KB",
                    "jest_cache",
                    "jt-* (newer than 1 day)",
                    "Kept: other scripts read result.json",
                    "Automatic: jt-* folders older than 1 day are removed every 30 min.",
                    "Off: keep jest caches under 10 GB, oldest unused first.",
                    "Change in Settings",
                ],
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_idle_cleanup_page_wakes_for_its_next_scan_and_not_every_frame() {
        let (mut app, _) = app();
        let dir = scratch(&mut app, "wake");
        let _scratch_dir = crate::mirror::Scratch(dir.clone());
        app.orphans.seed(Vec::new());
        let delay = draw_when(&mut app, CLEANUP_PAGE, 1000.0, |a| a.disk.ready()).1;
        assert!(
            delay > Duration::from_secs(1) && delay <= Duration::from_secs(30),
            "{delay:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_settings_page_has_the_designs_cards_and_the_script_check() {
        let (mut app, shared) = app();
        let dir = scratch(&mut app, "settings");
        let _scratch_dir = crate::mirror::Scratch(dir.clone());
        busy(&shared);
        shared.lock().script_seen = Some(15 * 60 + 42);
        // The suite lists read known-red.txt beside config.toml.
        shared.lock().config_path = Some(dir.join("config.toml"));
        for width in [1400.0, 420.0] {
            let drawn = draw_when(&mut app, SETTINGS_PAGE, width, |a| a.settings.ai.ready()).0;
            has(
                &drawn,
                &[
                    "Changes apply at once and are saved to config.toml.",
                    "Test load",
                    "Preset",
                    "Cores kept for you",
                    "Start new jobs below CPU",
                    "RAM reserve",
                    "Workers per jest run, at most",
                    "Using the PC",
                    "Detect PC use",
                    "Input counts for",
                    "In user mode keep free",
                    "Gates",
                    "Gate waits for the whole PC",
                    "Gate goes first",
                    "Ask before a gate in user mode",
                    "Gates only at night",
                    "Guards",
                    "Stop the newest job below",
                    "Mark stalled after",
                    "Release a silent job after",
                    "End leftovers automatically",
                    "Cache",
                    "Reuse results of identical runs",
                    "14 answered, 6 joined a twin. Hit rate 50 %.",
                    "Keep a result for",
                    "Disk",
                    "Warn when jest folders pass",
                    "Remove jt-* folders older than 1 day",
                    "Keep jest caches under",
                    "Broker",
                    "Port",
                    "Suite lists",
                    "AI setup",
                    "Check again",
                    "gate/jt.sh",
                    "Present",
                    "gate/heavy.sh",
                    "Missing",
                    "Older than the broker",
                    "Sends no job label.",
                    "hooks/test-queue-wrap.js",
                    "Last request from a script",
                    "15:42",
                    "Copy CLAUDE.md lines",
                    "Gate folder",
                ],
            );
            for gone in ["Install", "Roll back", "slot"] {
                assert!(!drawn.contains(gone), "{gone:?} is drawn:\n{drawn}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A button column that is too narrow widens its card once per row, so a long queue pushed the machine rail out
    /// of the window. Every text, the rail's included, stays inside the window at every width.
    #[test]
    fn a_long_queue_keeps_the_machine_rail_inside_the_window() {
        let (mut app, shared) = app();
        busy(&shared);
        {
            let mut c = shared.lock();
            for ticket in 900..904 {
                c.sched.queue.push(Queued {
                    ticket,
                    req: request(Kind::Jest, "wB470", "jt.sh --rdb real-db/cart"),
                    seq: ticket,
                    enqueued_at: 0.0,
                    last_poll: 0.0,
                    why: "Waits behind 1 job(s) ahead in the queue.".into(),
                });
            }
        }
        for width in (400..=1600).step_by(20) {
            let (drawn, _) = draw(
                &mut app,
                &egui::Context::default(),
                OVERVIEW_PAGE,
                width as f32,
            );
            has(&drawn, &["of 30 cores", "Down"]);
        }
    }

    #[test]
    fn the_overview_shows_cores_ram_wait_reasons_and_leftovers_wide_and_narrow() {
        let (mut app, shared) = app();
        busy(&shared);
        let ctx = egui::Context::default();
        for width in [1200.0, 420.0] {
            let (drawn, _) = draw(&mut app, &ctx, OVERVIEW_PAGE, width);
            has(
                &drawn,
                &[
                    "Overview",
                    "I am using the PC",
                    "Pause queue",
                    "1 finished in 30 min",
                    "wB466 real-db/x failed",
                    "Running",
                    "wB471",
                    "6.2",
                    "cores",
                    "3.1",
                    "GB",
                    "Waiting",
                    "1, top starts first",
                    "Needs 3.0 GB free above the reserve; 2.8 GB is free.",
                    "Cancel",
                    "Up\nDown",
                    "Leftovers: wB466, ticket 849",
                    "3 processes still run and hold 1.4 GB.",
                    "Kill",
                    "Ignore",
                    "CPU",
                    "Kept for you",
                    "RAM",
                    "Other programs",
                    "Claude",
                    "1.5",
                    "2.5",
                    "msedge",
                    "0.7",
                    "3.5",
                    "Everything else",
                    "0.3",
                    "1.2",
                    "DB lanes",
                    "Open page",
                    "Up, idle",
                    "0.4",
                    "14 runs from cache, 6 joined a twin, hit rate 50 %",
                    "15:21 lane A started",
                ],
            );
        }
    }

    #[test]
    fn a_job_without_a_sample_shows_no_figure() {
        let (mut app, shared) = app();
        busy(&shared);
        shared.lock().load.per_ticket.clear();
        let ctx = egui::Context::default();
        let drawn = draw(&mut app, &ctx, OVERVIEW_PAGE, 1200.0).0;
        has(&drawn, &["-\ncores"]);
    }

    #[test]
    fn the_lanes_page_shows_each_lanes_figures_and_events() {
        let (mut app, shared) = app();
        busy(&shared);
        let ctx = egui::Context::default();
        for width in [1000.0, 420.0] {
            has(
                &draw(&mut app, &ctx, LANES_PAGE, width).0,
                &[
                    "1 up",
                    "0 jobs waiting for a lane",
                    "Start a lane early when a real-DB job is queued",
                    "Lane A",
                    "Up, idle",
                    "mysql :3308",
                    "In 11 min if no job takes it",
                    "1:12:40",
                    "0.4 cores",
                    "780 MB",
                    "mysqld CPU, last 30 min",
                    "Stop",
                    "A job holds this lane",
                    "Recent lane events",
                    "lane A started",
                ],
            );
        }
    }

    #[test]
    fn a_page_redraws_once_a_second_only_while_a_job_runs_or_waits() {
        let (mut app, shared) = app();
        let ctx = egui::Context::default();
        assert_eq!(
            draw(&mut app, &ctx, OVERVIEW_PAGE, 1000.0).1,
            Duration::from_secs(5)
        );
        // A state change asks for a frame at once.
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        ctx.set_request_repaint_callback(move |info| {
            if info.delay.is_zero() {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        shared.set_paused(true);
        assert!(asked.load(std::sync::atomic::Ordering::SeqCst) > 0);
        busy(&shared);
        let delay = draw(&mut app, &ctx, OVERVIEW_PAGE, 1000.0).1;
        // egui takes the expected frame time off the delay.
        assert!(
            delay > Duration::from_millis(900) && delay <= Duration::from_secs(1),
            "{delay:?}"
        );
    }

    #[test]
    fn the_clock_reads_as_the_pages_show_it() {
        assert_eq!(clock(5.0), "0:05");
        assert_eq!(clock(720.0), "12:00");
        assert_eq!(clock(4360.0), "1:12:40");
    }

    #[test]
    fn the_gate_script_prefix_is_cut_and_other_text_is_kept() {
        for (full, shown) in [
            (
                "bash /c/Users/x/.claude/gate/jt.sh --rdb real-db/a.test.ts",
                "--rdb real-db/a.test.ts",
            ),
            ("timeout 120 bash ~/.claude/gate/jt.sh meta/", "meta/"),
            ("bash heavy.sh npx next build", "npx next build"),
            (r"C:\Users\x\.claude\gate\jt.sh  a b", "a b"),
            // Only mentioned, or nothing after it: unchanged.
            (
                "grep -rn foo bar jt.sh README.md",
                "grep -rn foo bar jt.sh README.md",
            ),
            ("bash /c/x/gate/jt.sh ", "bash /c/x/gate/jt.sh "),
            ("npx jest src/a.test.ts", "npx jest src/a.test.ts"),
        ] {
            assert_eq!(strip_gate_script(full), shown, "{full}");
        }
    }

    /// One frame of `page` with `events`: every text drawn and the middle of it.
    fn frame(
        app: &mut TestdeckApp,
        ctx: &egui::Context,
        page: usize,
        events: Vec<egui::Event>,
    ) -> Vec<(String, egui::Pos2)> {
        fn texts(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(t) => {
                    let middle = t.pos + t.galley.rect.center().to_vec2();
                    out.push((t.galley.text().to_string(), middle));
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| texts(s, out)),
                _ => {}
            }
        }
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 6000.0),
            )),
            events,
            // Short enough between press and release to be a click, long enough between two clicks not to be a double one.
            time: Some(ctx.input(|i| i.time) + 0.1),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| app.show(ui, page, None));
        output.textures_delta.clear();
        let mut out = Vec::new();
        output.shapes.iter().for_each(|c| texts(&c.shape, &mut out));
        out
    }

    /// Clicks the first place that shows exactly `text`, with the pointer events a mouse sends.
    #[track_caller]
    fn click(app: &mut TestdeckApp, ctx: &egui::Context, page: usize, text: &str) {
        frame(app, ctx, page, Vec::new());
        let drawn = frame(app, ctx, page, Vec::new());
        let found = drawn.iter().find(|(t, _)| t == text);
        let pos = found
            .unwrap_or_else(|| panic!("{text:?} is not drawn: {drawn:?}"))
            .1;
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(app, ctx, page, vec![egui::Event::PointerMoved(pos)]);
        frame(app, ctx, page, vec![button(true)]);
        frame(app, ctx, page, vec![button(false)]);
        frame(app, ctx, page, Vec::new());
    }

    /// Jobs that keep one process until ended, and a record of what the buttons asked for.
    #[derive(Default)]
    struct Jobs(std::sync::Mutex<Vec<String>>);

    impl crate::state::ProcCtl for Jobs {
        fn is_alive(&self, _win_pid: u32) -> bool {
            false
        }
        fn usage(&self, _t: u64) -> Option<crate::state::Usage> {
            Some(crate::state::Usage {
                cpu_secs: 0.0,
                ram_bytes: 1 << 20,
                processes: 1,
                native: true,
            })
        }
        fn limit(&self, t: u64, _affinity: u64, _below_normal: bool) -> bool {
            self.0.lock().unwrap().push(format!("unlimit {t}"));
            true
        }
        fn end_job(&self, t: u64) {
            self.0.lock().unwrap().push(format!("end {t}"));
        }
    }

    #[test]
    fn the_cleanup_buttons_do_what_they_say() {
        let jobs = Arc::new(Jobs::default());
        let (mut app, shared) = app_with(Deps {
            proc_ctl: jobs.clone(),
            ..Deps::fake()
        });
        let dir = scratch(&mut app, "click");
        let _scratch_dir = crate::mirror::Scratch(dir.clone());
        app.orphans.seed(Vec::new());
        for ticket in [11, 12] {
            shared.lock().ended.push(Leftover {
                ticket,
                requester: "me".into(),
                command: "jest".into(),
                win_pid: None,
                // Long past the grace, so a Kill's own sweep keeps it listed.
                ended_at: -1000.0,
                reason: crate::scheduler::EndReason::Released,
                listed: true,
                ignored: false,
                processes: 1,
                ram_mb: 1.0,
                client_alive: false,
            });
        }
        let listed = || -> Vec<u64> { shared.lock().leftovers().map(|e| e.ticket).collect() };
        draw_when(&mut app, CLEANUP_PAGE, 1200.0, |a| a.disk.ready());
        let ctx = egui::Context::default();

        click(&mut app, &ctx, CLEANUP_PAGE, "Kill");
        assert_eq!(listed(), [12]);
        assert_eq!(*jobs.0.lock().unwrap(), ["end 11"]);
        click(&mut app, &ctx, CLEANUP_PAGE, "Ignore");
        assert!(listed().is_empty());
        assert_eq!(*jobs.0.lock().unwrap(), ["end 11", "unlimit 12"]);

        assert!(!shared.lock().config.kill_leftovers);
        let auto = "End leftovers 30 s after their job ends";
        click(&mut app, &ctx, CLEANUP_PAGE, auto);
        assert!(shared.lock().config.kill_leftovers);

        let cache = dir.join("temp/jest_cache");
        click(&mut app, &ctx, CLEANUP_PAGE, "Clean up 2 KB");
        assert!(cache.exists(), "nothing is deleted before Confirm");
        click(&mut app, &ctx, CLEANUP_PAGE, "Confirm");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while cache.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "Confirm did not delete"
            );
            std::thread::yield_now();
        }
        let left = std::fs::read_dir(dir.join("temp")).unwrap().count();
        assert_eq!(left, 1, "the young run folder stays");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_typed_flaky_suite_is_saved_when_the_box_or_the_page_is_left() {
        let (mut app, shared) = app();
        let dir = scratch(&mut app, "flaky");
        let _scratch_dir = crate::mirror::Scratch(dir.clone());
        let saved = dir.join("config.toml");
        {
            let mut c = shared.lock();
            c.config.flaky_suites = vec!["alpha".into()];
            c.config_path = Some(saved.clone());
        }
        let ctx = egui::Context::default();
        let flaky = || shared.lock().config.flaky_suites.join(",");
        let type_x = |app: &mut TestdeckApp| {
            let before = flaky();
            click(app, &ctx, SETTINGS_PAGE, &before);
            let _ = std::fs::remove_file(&saved);
            frame(
                app,
                &ctx,
                SETTINGS_PAGE,
                vec![egui::Event::Text("x".into())],
            );
            frame(app, &ctx, SETTINGS_PAGE, Vec::new());
            assert_eq!(flaky(), before, "not applied while typing");
            assert!(!saved.exists(), "not saved while typing");
        };
        let assert_saved = |count: usize| {
            assert_eq!(flaky().matches('x').count(), count, "{}", flaky());
            let on_disk = crate::config::Config::load(&saved).unwrap();
            assert_eq!(on_disk.flaky_suites.join(","), flaky());
        };

        type_x(&mut app);
        click(&mut app, &ctx, SETTINGS_PAGE, "Suite lists");
        assert_saved(1);

        type_x(&mut app);
        frame(&mut app, &ctx, OVERVIEW_PAGE, Vec::new());
        assert_saved(2);

        type_x(&mut app);
        drop(app);
        assert_saved(3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
